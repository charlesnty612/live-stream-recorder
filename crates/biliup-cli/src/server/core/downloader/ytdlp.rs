use crate::server::common::util::{FileValidator, redact_process_debug};
use crate::server::core::downloader::{
    DownloadConfig as RuntimeDownloadConfig, DownloadStatus, SegmentEvent, SegmentInfo,
};
use crate::server::errors::{AppError, AppResult};
use crate::tools;
use error_stack::{ResultExt, bail};
use std::{
    ffi::OsString,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{fs, io::AsyncReadExt, sync::RwLock, time::timeout};
use tracing::{info, warn};

#[derive(Clone, Debug)]
pub enum Backend {
    YtDlp,
    YtArchive,
}

#[derive(Clone, Debug)]
pub struct DownloadConfig {
    // URLs
    pub webpage_url: String,
    pub download_url: Option<String>,

    // 输出命名
    pub filename: String,
    pub suffix: String,
    pub working_dir: PathBuf,

    // 模式
    pub backend: Backend,
    pub is_live: bool,

    // 封面下载
    pub use_live_cover: bool,
    pub cover_url: Option<String>,

    // 认证与网络
    pub cookies_file: Option<PathBuf>,
    pub proxy: Option<String>,

    // yt-dlp 参数
    pub prefer_vcodec: Option<String>,
    pub prefer_acodec: Option<String>,
    pub max_filesize: Option<String>,
    pub max_height: Option<u32>,
    pub download_archive: Option<PathBuf>,
    pub two_stream_merge: bool,

    // ytarchive 参数
    pub yta_threads: u8,

    // 可执行文件名
    pub ytdlp_bin: String,
    pub ytarchive_bin: String,

    // 附加自定义参数
    pub extra_ytdlp_args: Vec<String>,
    pub extra_yta_args: Vec<String>,
}

impl Default for DownloadConfig {
    fn default() -> Self {
        Self {
            webpage_url: String::new(),
            download_url: None,
            filename: "output".into(),
            suffix: "mp4".into(),
            working_dir: PathBuf::from("."),
            backend: Backend::YtDlp,
            is_live: false,
            use_live_cover: false,
            cover_url: None,
            cookies_file: None,
            proxy: None,
            prefer_vcodec: None,
            prefer_acodec: None,
            max_filesize: None,
            max_height: None,
            download_archive: Some(PathBuf::from("archive.txt")),
            two_stream_merge: true,
            yta_threads: 3,
            ytdlp_bin: "yt-dlp".into(),
            ytarchive_bin: "ytarchive".into(),
            extra_ytdlp_args: vec![],
            extra_yta_args: vec![],
        }
    }
}

pub struct YouTubeDownloader {
    cfg: DownloadConfig,
    stopped: Arc<AtomicBool>,
    /// BUG-07：活跃子进程句柄，stop() 借此 kill，避免 cmd.output().await 期间无法中断。
    process_handle: Arc<RwLock<Option<tokio::process::Child>>>,
}

impl YouTubeDownloader {
    pub fn new(cfg: DownloadConfig) -> Self {
        Self {
            cfg,
            stopped: Arc::new(AtomicBool::new(false)),
            process_handle: Arc::new(RwLock::new(None)),
        }
    }

    pub async fn download<'a>(
        &self,
        mut callback: Box<dyn FnMut(SegmentEvent) + Send + Sync + 'a>,
        runtime_cfg: RuntimeDownloadConfig,
    ) -> AppResult<DownloadStatus> {
        self.stopped.store(false, Ordering::Relaxed);
        let mut cfg = self.cfg.clone();
        cfg.suffix = runtime_cfg.suffix;
        cfg.filename = runtime_cfg.recorder.generate_filename_in(
            &runtime_cfg.output_dir,
            &["mp4", "flv", "ts", "mkv", "webm"],
        );
        cfg.working_dir = runtime_cfg.output_dir;

        let downloader = Self {
            cfg,
            stopped: self.stopped.clone(),
            process_handle: self.process_handle.clone(),
        };
        let paths = downloader.run().await?;
        if downloader.stopped.load(Ordering::Relaxed) {
            return Ok(DownloadStatus::StreamEnded);
        }
        for (index, path) in paths.into_iter().enumerate() {
            callback(SegmentEvent::Segment(SegmentInfo::new(
                path, None, None, index,
            )));
        }
        Ok(DownloadStatus::StreamEnded)
    }

    async fn run(&self) -> AppResult<Vec<PathBuf>> {
        let cover_handle = self
            .cfg
            .use_live_cover
            .then(|| self.spawn_cover_download())
            .flatten();
        let paths = match self.cfg.backend {
            Backend::YtArchive => self.run_ytarchive().await?,
            Backend::YtDlp => self.run_ytdlp().await?,
        };
        if let Some(handle) = cover_handle {
            match timeout(Duration::from_secs(20), handle).await {
                Ok(Ok(Ok(()))) => info!("封面已下载"),
                other => warn!(?other, "封面下载未完成"),
            }
        }
        Ok(paths)
    }

    pub async fn stop(&self) -> AppResult<()> {
        self.stopped.store(true, Ordering::Relaxed);
        // BUG-07：置标志不够——cmd.output().await 会一直等子进程，必须主动 kill。
        let mut handle = self.process_handle.write().await;
        if let Some(child) = handle.as_mut() {
            match child.try_wait().change_context(AppError::Unknown)? {
                Some(_) => return Ok(()),
                None => {
                    child.kill().await.change_context(AppError::Unknown)?;
                }
            }
        }
        Ok(())
    }

    /// spawn 子进程并等待其退出，期间由 stop() 通过 process_handle kill。
    /// stdout/stderr 交给独立 task 收集，避免管道写满阻塞子进程（等价原 cmd.output()）。
    async fn spawn_and_wait(
        &self,
        mut cmd: tokio::process::Command,
    ) -> AppResult<std::process::Output> {
        cmd.kill_on_drop(true);
        let mut child = cmd.spawn().change_context(AppError::Unknown)?;
        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let out_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            if let Some(ref mut s) = stdout {
                let _ = s.read_to_end(&mut buf).await;
            }
            buf
        });
        let err_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            if let Some(ref mut s) = stderr {
                let _ = s.read_to_end(&mut buf).await;
            }
            buf
        });
        *self.process_handle.write().await = Some(child);
        // 轮询 try_wait：每次短暂持锁即释放，给 stop() 拿锁 kill 的窗口。
        let status = loop {
            let mut h = self.process_handle.write().await;
            let Some(c) = h.as_mut() else {
                break None;
            };
            let r = c.try_wait().change_context(AppError::Unknown)?;
            match r {
                Some(s) => {
                    h.take();
                    break Some(s);
                }
                None => {
                    drop(h);
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        };
        let Some(status) = status else {
            bail!(AppError::Custom("Process handle not found".to_string()));
        };
        Ok(std::process::Output {
            status,
            stdout: out_task.await.unwrap_or_default(),
            stderr: err_task.await.unwrap_or_default(),
        })
    }

    /// yt-dlp 的 `--format` 取值。
    ///
    /// 分离音视频（`bestvideo+bestaudio`）是首选，但不少可正常访问的直播间只提供单条
    /// 复合流：FLV/TS 直链，或 `x-flv` 这类 `vcodec`/`acodec` 均为空的格式。此时只写
    /// `bestvideo+bestaudio`，yt-dlp 会直接报 `Requested format is not available`，
    /// 整场录制被判成失败。用 yt-dlp 的 `/` 回退语法补一个 `best`，首选不可用时回退到
    /// 单流，两类直播间都能录；分离音视频可用时行为完全不变。
    fn format_selector(&self) -> String {
        if !self.cfg.two_stream_merge {
            return "best".to_string();
        }
        let mut s = String::from("bestvideo");
        if let Some(v) = &self.cfg.prefer_vcodec {
            s.push_str(&format!("[vcodec~='^({})']", v));
        }
        if !self.cfg.is_live
            && let Some(f) = &self.cfg.max_filesize
        {
            s.push_str(&format!("[filesize<{}]", f));
        }
        if let Some(h) = self.cfg.max_height {
            s.push_str(&format!("[height<={}]", h));
        }
        s.push_str("+bestaudio");
        if let Some(a) = &self.cfg.prefer_acodec {
            s.push_str(&format!("[acodec~='^({})']", a));
        }
        s.push_str("/best");
        s
    }

    /// 真正追加到 yt-dlp 命令行的参数列表。
    ///
    /// 单独抽出来是为了让测试断言**实际传给 yt-dlp 的**`--format` 值，而不是只测内部
    /// 字符串函数：换掉 `format_selector` 却没接到命令行，参数级断言会直接变红。
    fn build_args(&self, format_str: &str, manifest: &str) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec![
            OsString::from("-o"),
            OsString::from(format!("{}.%(ext)s", self.cfg.filename.replace('%', "%%"))),
            OsString::from("--paths"),
            OsString::from(format!("home:{}", self.cfg.working_dir.display())),
            OsString::from("--format"),
            OsString::from(format_str),
        ];
        // 路径一律按 OsString 原样传：`Path::to_string_lossy` 会把非 Unicode 字节换成
        // U+FFFD，命令行内容随之改变，等于让「抽出参数构造」这件纯重构顺手改坏了
        // cookie / archive 的路径语义。这里保留 Command::arg 的原生 OsStr 语义。
        if let Some(cookie) = &self.cfg.cookies_file {
            args.push(OsString::from("--cookies"));
            args.push(cookie.as_os_str().to_os_string());
        }
        if let Some(proxy) = &self.cfg.proxy {
            args.push(OsString::from("--proxy"));
            args.push(OsString::from(proxy));
        }
        if let Some(archive) = &self.cfg.download_archive {
            // 直播也传 --download-archive：yt-dlp 在直播下载完成后同样会写入 archive，
            // 避免直播结束后同一视频被当作回放重复下载（对齐 youtube.py:312, 331-334）
            args.push(OsString::from("--download-archive"));
            args.push(archive.as_os_str().to_os_string());
        }
        for a in &self.cfg.extra_ytdlp_args {
            args.push(OsString::from(a));
        }
        args.push(OsString::from("--print-to-file"));
        args.push(OsString::from("after_move:%(filepath)j"));
        args.push(OsString::from(manifest.replace('%', "%%")));
        let url = self
            .cfg
            .download_url
            .as_ref()
            .unwrap_or(&self.cfg.webpage_url);
        // BUG-08：位置 URL 前插入 -- 终止选项解析，防止以 - 开头的 URL 被当选项注入。
        args.push(OsString::from("--"));
        args.push(OsString::from(url));
        args
    }

    async fn run_ytdlp(&self) -> AppResult<Vec<PathBuf>> {
        fs::create_dir_all(&self.cfg.working_dir)
            .await
            .change_context(AppError::Unknown)?;
        // Download and merge in the output directory. Only after_move reports
        // completed media; partial files and sidecars are never discovered by scanning.
        let manifest = tempfile::NamedTempFile::new()
            .change_context(AppError::Unknown)?
            .into_temp_path();
        // 构造格式串
        let format_str = self.format_selector();

        let mut cmd = tools::command(&self.cfg.ytdlp_bin);
        for arg in self.build_args(&format_str, &manifest.to_string_lossy()) {
            cmd.arg(arg);
        }

        cmd.kill_on_drop(true);

        if self.stopped.load(Ordering::Relaxed) {
            return Ok(Vec::new());
        }

        info!("运行: {}", redact_process_debug(&cmd));
        // BUG-07：用 spawn_and_wait 替代 cmd.output().await，stop() 可主动 kill 子进程。
        let output = self
            .spawn_and_wait(cmd)
            .await
            .change_context(AppError::Custom(format!(
                "运行 {} 失败，请确认已安装并在 PATH 中",
                &self.cfg.ytdlp_bin
            )))?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let combined = format!("{}\n{}", stdout, stderr);

        // yt-dlp 用退出码 101 表示“已达到 --max-downloads 上限，主动停止”。
        // 这不是失败：该下的文件已经下载完并合并好了，只是不再继续下一个。
        // 若当成失败，会漏掉已写入 archive 的完成产物，下一轮又被 archive 跳过。
        let max_downloads_abort = output.status.code() == Some(101);

        if !output.status.success() && !max_downloads_abort {
            if combined.contains("ffmpeg is not installed")
                || combined.contains("ffmpeg not found")
                || combined.contains("ffprobe not found")
            {
                bail!(AppError::Custom(String::from(
                    "ffmpeg 未安装或不可用，无法合并音视频"
                )));
            } else if combined.contains("Requested format is not available") {
                bail!(AppError::Custom(String::from(
                    "无法获取到流，请检查 vcodec/acodec/height/filesize 等筛选设置"
                )));
            } else {
                bail!(AppError::Custom(format!("yt-dlp 执行失败:\n{}", combined)));
            }
        }

        if max_downloads_abort {
            info!("yt-dlp 已达 --max-downloads 上限（exit 101），接收已完成的下载产物");
        }

        let reported = fs::read_to_string(&manifest)
            .await
            .change_context(AppError::Unknown)?;
        let paths = completed_paths(&reported)?;
        if paths.is_empty() {
            info!("yt-dlp 未报告完成的视频（可能命中 archive），跳过上传");
        }
        Ok(paths)
    }

    fn build_ytarchive_args(&self, base: &std::path::Path, suffix: &str) -> Vec<OsString> {
        let mut args = vec![
            OsString::from("--threads"),
            OsString::from(self.cfg.yta_threads.to_string()),
            // ytarchive appends its own extension; --output is a basename.
            OsString::from("--output"),
            OsString::from(base.to_string_lossy().replace('%', "%%")),
            OsString::from("--add-metadata"),
        ];
        if suffix == "mkv" {
            args.push(OsString::from("--mkv"));
        }
        if let Some(cookie) = &self.cfg.cookies_file {
            args.push(OsString::from("--cookies"));
            args.push(cookie.as_os_str().to_os_string());
        }
        if let Some(proxy) = &self.cfg.proxy {
            args.push(OsString::from("--proxy"));
            args.push(OsString::from(proxy));
        }
        args.extend(self.cfg.extra_yta_args.iter().map(OsString::from));
        args.push(OsString::from("--"));
        args.push(OsString::from(&self.cfg.webpage_url));
        args.push(OsString::from("best"));
        args
    }

    async fn run_ytarchive(&self) -> AppResult<Vec<PathBuf>> {
        fs::create_dir_all(&self.cfg.working_dir)
            .await
            .change_context(AppError::Unknown)?;
        let working_dir =
            std::fs::canonicalize(&self.cfg.working_dir).change_context(AppError::Unknown)?;
        let suffix = if self
            .cfg
            .suffix
            .trim_start_matches('.')
            .eq_ignore_ascii_case("mkv")
        {
            "mkv"
        } else {
            "mp4"
        };
        let base = working_dir.join(&self.cfg.filename);
        let output_path = working_dir.join(format!("{}.{}", self.cfg.filename, suffix));
        if output_path.exists() {
            bail!(AppError::Custom(format!(
                "ytarchive 输出已存在，拒绝覆盖: {}",
                output_path.display()
            )));
        }
        let mut cmd = tools::command(&self.cfg.ytarchive_bin);
        for arg in self.build_ytarchive_args(&base, suffix) {
            cmd.arg(arg);
        }
        cmd.kill_on_drop(true);
        if self.stopped.load(Ordering::Relaxed) {
            return Ok(Vec::new());
        }
        info!("运行: {}", redact_process_debug(&cmd));
        // BUG-07：同上，stop() 可主动 kill ytarchive 子进程。
        let output = self
            .spawn_and_wait(cmd)
            .await
            .change_context(AppError::Unknown)?;
        if !output.status.success() {
            bail!(AppError::Custom(format!(
                "ytarchive 执行失败: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        FileValidator::validate_completed_video(&output_path)?;
        Ok(vec![output_path])
    }

    fn spawn_cover_download(&self) -> Option<tokio::task::JoinHandle<AppResult<()>>> {
        let url = self.cfg.cover_url.clone()?;

        let filename = self.cfg.filename.clone();
        let working_dir = self.cfg.working_dir.clone();

        let handle = tokio::spawn(async move {
            fs::create_dir_all(&working_dir).await.ok();

            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .build()
                .change_context(AppError::Unknown)?;

            let resp = client
                .get(&url)
                .send()
                .await
                .change_context(AppError::Unknown)?;
            if !resp.status().is_success() {
                bail!(AppError::Custom(format!(
                    "封面请求失败: HTTP {}",
                    resp.status()
                )));
            }

            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("image/jpeg")
                .to_string();

            let ext = if content_type.contains("png") {
                "png"
            } else if content_type.contains("webp") {
                "webp"
            } else {
                "jpg"
            };

            let bytes = resp.bytes().await.change_context(AppError::Unknown)?;
            let out = working_dir.join(format!("{}.{}", filename, ext));
            fs::write(&out, &bytes)
                .await
                .change_context(AppError::Custom(format!("写入封面失败: {}", out.display())))?;
            Ok(())
        });

        Some(handle)
    }
}

// JSON lines preserve Unicode, spaces and embedded newlines in paths.
fn completed_paths(reported: &str) -> AppResult<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for line in reported.lines().filter(|line| !line.trim().is_empty()) {
        let path: PathBuf = serde_json::from_str(line).change_context(AppError::Unknown)?;
        FileValidator::validate_completed_video(&path)?;
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// BUG-07：stop() 必须主动 kill 子进程，否则 cmd.output().await 会一直等，
    /// 暂停/删除房间卡满 30 秒且子进程继续拉流写盘。
    #[tokio::test]
    async fn stop_kills_long_running_ytdlp_child() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join(if cfg!(windows) {
            "yt-dlp.cmd"
        } else {
            "yt-dlp"
        });
        #[cfg(windows)]
        let source = "@echo off\r\nping -n 30 127.0.0.1 >nul\r\nexit /b 0\r\n".to_string();
        #[cfg(not(windows))]
        let source = "#!/bin/sh\nsleep 30\nexit 0\n".to_string();
        fs::write(&script, source).await.unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .await
                .unwrap();
        }
        let downloader = Arc::new(YouTubeDownloader::new(DownloadConfig {
            ytdlp_bin: script.to_string_lossy().into_owned(),
            webpage_url: "https://example.invalid/video".into(),
            working_dir: dir.path().join("output"),
            ..Default::default()
        }));
        let d = downloader.clone();
        let run = tokio::spawn(async move { d.run_ytdlp().await });
        // 等子进程 spawn 并登记句柄。
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        tokio::time::timeout(std::time::Duration::from_secs(2), downloader.stop())
            .await
            .expect("stop() 不应被阻塞")
            .expect("stop ok");
        // 子进程被 kill 后 run_ytdlp 必须退出（不再等满 30 秒）。
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), run)
            .await
            .expect("run_ytdlp 应在 stop 后退出");
    }

    #[tokio::test]
    async fn download_exit_never_deletes_leftover_media() {
        for exit_code in [1, 0] {
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join(if cfg!(windows) {
                "yt-dlp.cmd"
            } else {
                "yt-dlp"
            });
            #[cfg(windows)]
            let source = format!(
                "@echo off\r\n:next\r\nif \"%~1\"==\"\" goto done\r\nset \"arg=%~1\"\r\nif \"%arg:~0,5%\"==\"temp:\" exit /b 2\r\nif \"%arg:~0,5%\"==\"home:\" set \"output=%arg:~5%\"\r\nshift\r\ngoto next\r\n:done\r\necho partial>\"%output%\\unfinished.mp4.part\"\r\nexit /b {exit_code}\r\n",
            );
            #[cfg(not(windows))]
            let source = format!(
                "#!/bin/sh\nfor arg do\n case \"$arg\" in\n temp:*) exit 2;;\n home:*) output=${{arg#home:}};;\n esac\ndone\nprintf partial > \"$output/unfinished.mp4.part\"\nexit {exit_code}\n",
            );
            fs::write(&script, source).await.unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                    .await
                    .unwrap();
            }
            let downloader = YouTubeDownloader::new(DownloadConfig {
                ytdlp_bin: script.to_string_lossy().into_owned(),
                webpage_url: "https://example.invalid/video".into(),
                working_dir: dir.path().join("output"),
                download_archive: None,
                ..Default::default()
            });
            let result = downloader.run_ytdlp().await;
            assert_eq!(result.is_err(), exit_code != 0);
            assert!(
                dir.path().join("output/unfinished.mp4.part").is_file(),
                "exit {exit_code} removed unfinished media"
            );
        }
    }

    /// 复合流直播间（单条 FLV/TS 直链）必须能录：格式串要带回退，否则 yt-dlp 直接
    /// 报 `Requested format is not available`，整场录制判失败。
    ///
    /// 断言的是 `build_args` 里真正会追加到 yt-dlp 命令行的 `--format` 实参，
    /// 不是内部函数返回值——换掉 format_selector 却没接到命令行，这条会红。
    #[test]
    fn composite_stream_format_falls_back_to_single_stream() {
        for (is_live, prefer_vcodec, max_height) in [
            (true, None, None),
            (true, Some("avc1".to_string()), Some(1080u32)),
            (false, None, None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let downloader = YouTubeDownloader::new(DownloadConfig {
                ytdlp_bin: "yt-dlp".into(),
                webpage_url: "http://127.0.0.1:8080/sample.flv".into(),
                working_dir: dir.path().join("output"),
                download_archive: None,
                is_live,
                prefer_vcodec: prefer_vcodec.clone(),
                max_height,
                ..Default::default()
            });
            let args = downloader.build_args(&downloader.format_selector(), "manifest.txt");
            let captured = args
                .iter()
                .position(|a| a.to_str() == Some("--format"))
                .and_then(|i| args.get(i + 1))
                .map(|a| a.to_string_lossy().into_owned())
                .unwrap_or_default();
            assert!(
                !captured.is_empty(),
                "命令行里没有 --format 实参（is_live={is_live}）"
            );
            assert!(
                captured.ends_with("/best"),
                "格式串缺少 /best 回退，复合流会录失败: {captured}"
            );
            assert!(
                captured.starts_with("bestvideo"),
                "首选分离音视频被破坏: {captured}"
            );
            if let Some(v) = &prefer_vcodec {
                assert!(
                    captured.contains(&format!("[vcodec~='^({v})']")),
                    "首选 vcodec 筛选丢失: {captured}"
                );
            }
            if let Some(h) = max_height {
                assert!(
                    captured.contains(&format!("[height<={h}]")),
                    "首选 height 筛选丢失: {captured}"
                );
            }
        }
    }

    /// cookie / archive 这类路径参数必须保持 Command::arg 的原生 OsStr 语义。
    ///
    /// 抽出参数构造是纯重构，不能顺手改坏路径：`Path::to_string_lossy` 会把非 Unicode
    /// 字节换成 U+FFFD，命令行内容随之改变，而这类路径在真实机器上确实存在。
    /// 夹具故意取一条无法用 `String` 表示的路径——否则这条测试测不出退化。
    #[test]
    fn path_arguments_keep_native_os_string_semantics() {
        #[cfg(windows)]
        let (cookies, archive) = {
            use std::os::windows::ffi::OsStringExt;
            // 0xD800 是未配对代理项：合法 UTF-16 码元，但不是合法 Unicode 标量，
            // 因此 `to_str()` 必然返回 None。
            let c = OsString::from_wide(&[0x63, 0x3A, 0x5C, 0xD8_00, 0x2E, 0x74, 0x78, 0x74]);
            let a = OsString::from_wide(&[0x61, 0xD8_00, 0x62]);
            (PathBuf::from(c), PathBuf::from(a))
        };
        #[cfg(unix)]
        let (cookies, archive) = {
            use std::os::unix::ffi::OsStringExt;
            let c = OsString::from_vec(vec![b'/', b'a', 0xFF, b'b']);
            let a = OsString::from_vec(vec![b'/', 0xC3, b'(']);
            (PathBuf::from(c), PathBuf::from(a))
        };
        assert!(
            cookies.to_str().is_none() && archive.to_str().is_none(),
            "夹具必须是真实非 Unicode 路径，否则测不出 to_string_lossy 退化"
        );

        let downloader = YouTubeDownloader::new(DownloadConfig {
            ytdlp_bin: "yt-dlp".into(),
            webpage_url: "http://127.0.0.1:8080/sample.flv".into(),
            cookies_file: Some(cookies.clone()),
            download_archive: Some(archive.clone()),
            ..Default::default()
        });
        let args = downloader.build_args(&downloader.format_selector(), "manifest.txt");
        let value_of = |flag: &str| -> Option<OsString> {
            args.iter()
                .position(|a| a.to_str() == Some(flag))
                .and_then(|i| args.get(i + 1))
                .cloned()
        };
        assert_eq!(
            value_of("--cookies").as_deref(),
            Some(cookies.as_os_str()),
            "cookie 路径被改写，非 Unicode 路径会传给 yt-dlp 一个不存在的文件"
        );
        assert_eq!(
            value_of("--download-archive").as_deref(),
            Some(archive.as_os_str()),
            "archive 路径被改写，非 Unicode 路径会写到一个不存在的位置"
        );
    }

    /// 关掉分离音视频时仍只用 `best`，不额外拼回退段。
    #[tokio::test]
    async fn single_stream_mode_keeps_plain_best() {
        let dir = tempfile::tempdir().unwrap();
        let downloader = YouTubeDownloader::new(DownloadConfig {
            ytdlp_bin: "yt-dlp".into(),
            webpage_url: "http://127.0.0.1:8080/sample.flv".into(),
            working_dir: dir.path().into(),
            download_archive: None,
            two_stream_merge: false,
            ..Default::default()
        });
        assert_eq!(downloader.format_selector(), "best");
    }

    #[tokio::test]
    async fn only_reported_outputs_are_published_regardless_of_configured_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let actual = dir.path().join("video with spaces.webm");
        let stale = dir.path().join("video with spaces.mp4");
        fs::write(&actual, b"webm").await.unwrap();
        fs::write(&stale, b"old mp4").await.unwrap();
        fs::write(dir.path().join("video with spaces.info.json"), b"{}")
            .await
            .unwrap();
        let report = serde_json::to_string(&actual).unwrap();
        assert_eq!(
            completed_paths(&format!("{report}\n{report}\n")).unwrap(),
            [actual]
        );
        assert!(
            completed_paths("").unwrap().is_empty(),
            "archive hits must not reuse old files"
        );
    }

    #[tokio::test]
    async fn missing_partial_and_non_media_reports_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "missing.mp4",
            "video.mp4.part",
            "video.info.json",
            "empty.mp4",
        ] {
            let path = dir.path().join(name);
            if name != "missing.mp4" {
                fs::write(
                    &path,
                    if name == "empty.mp4" {
                        b"".as_slice()
                    } else {
                        b"fixture"
                    },
                )
                .await
                .unwrap();
            }
            assert!(completed_paths(&serde_json::to_string(&path).unwrap()).is_err());
        }
    }

    #[test]
    fn ytdlp_and_ytarchive_insert_end_of_options_before_url() {
        let downloader = YouTubeDownloader::new(DownloadConfig {
            ytdlp_bin: "yt-dlp".into(),
            webpage_url: "--exec=evil".into(),
            ..Default::default()
        });
        let ytdlp_args = downloader.build_args("best", "manifest.txt");
        let ytdlp_sep = ytdlp_args
            .iter()
            .position(|a| a.to_str() == Some("--"))
            .unwrap();
        assert_eq!(ytdlp_args[ytdlp_sep + 1].to_str(), Some("--exec=evil"));

        let yta_args = downloader.build_ytarchive_args(std::path::Path::new("out"), "mp4");
        let yta_sep = yta_args
            .iter()
            .position(|a| a.to_str() == Some("--"))
            .unwrap();
        assert_eq!(yta_args[yta_sep + 1].to_str(), Some("--exec=evil"));
        assert_eq!(yta_args[yta_sep + 2].to_str(), Some("best"));
    }
}
