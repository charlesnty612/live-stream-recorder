use crate::server::core::downloader::cover_downloader;
use crate::server::errors::{AppError, AppResult};
use error_stack::ResultExt;
use reqwest::header::USER_AGENT;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::{error, info, instrument};
use url::Url;

/// 封面图片最大 10MiB：异常/恶意的 CDN 响应不能把内存与磁盘吃满。
const MAX_COVER_BYTES: usize = 10 * 1024 * 1024;
/// 封面请求带浏览器 UA：部分 CDN 对没有 UA 的客户端直接返回 403。
/// 原先在 download_cover_with 里构造了 HeaderMap 却从未传给请求，形同虚设。
const COVER_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64)";

/// 支持的图片格式
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Jpg,
    Png,
    Webp,
}

impl ImageFormat {
    /// 从 URL 路径中检测图片格式
    fn detect(url_path: &str) -> Option<Self> {
        // 转小写后匹配，更健壮
        let path = url_path.to_ascii_lowercase();

        [
            (".jpg", Self::Jpg),
            (".jpeg", Self::Jpg),
            (".png", Self::Png),
            (".webp", Self::Webp),
        ]
        .into_iter()
        .find(|(ext, _)| path.contains(ext))
        .map(|(_, fmt)| fmt)
    }

    const fn as_ext(self) -> &'static str {
        match self {
            Self::Jpg => "jpg",
            Self::Png => "png",
            Self::Webp => "webp",
        }
    }

    const fn needs_conversion(self) -> bool {
        matches!(self, Self::Webp)
    }
}

/// 封面下载器
/// 下载封面图片
#[instrument(fields(url = %url))]
async fn download(
    url: &str,
    filename: &str,
    base_dir: PathBuf,
    client: reqwest::Client,
) -> AppResult<PathBuf> {
    // 解析并验证 URL
    let parsed =
        Url::parse(url).change_context_lazy(|| AppError::Custom(String::from("无效的 URL")))?;
    // 只接受 http(s)：禁止 file:// 等 scheme 借封面通道读本地文件。
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(AppError::Custom(format!("封面 URL 必须使用 http(s): {url}")).into());
    }

    let format = ImageFormat::detect(parsed.path())
        .ok_or_else(|| AppError::Custom(format!("不支持的图片格式: {url}")))?;

    // 构建保存目录
    let save_dir = base_dir;
    fs::create_dir_all(&save_dir)
        .change_context_lazy(|| AppError::Custom(String::from("创建目录失败")))?;

    let file_path = save_dir.join(format!("{filename}.{}", format.as_ext()));

    // 下载或使用缓存
    if !file_path.exists() {
        fetch_and_save(url, &file_path, client).await?;
    }

    // webp 转 jpg 是 CPU/IO 密集的同步操作，移到 blocking 线程池，
    // 不能卡住 async runtime（监控循环和上传回调都跑在同一个 runtime 上）。
    if format.needs_conversion() {
        let src = file_path.clone();
        let dir = save_dir.clone();
        let name = filename.to_string();
        return tokio::task::spawn_blocking(move || convert_to_jpg(&src, &dir, &name))
            .await
            .change_context_lazy(|| AppError::Custom(String::from("封面转码任务失败")))?;
    }

    Ok(file_path)
}

/// 封面下载的单次请求超时：与 `live_image.rs` 的 `FETCH_TIMEOUT` 同量级。
/// 封面用的是无全局超时的共享客户端（FLV 是长连接，不能给整个 client 设超时），
/// 不加请求级超时、CDN 挂住时 detached 任务会永久泄漏。
pub const COVER_FETCH_TIMEOUT: Duration = Duration::from_secs(15);

/// 下载并保存文件
async fn fetch_and_save(url: &str, path: &Path, client: reqwest::Client) -> AppResult<()> {
    fetch_and_save_with_timeout(url, path, client, COVER_FETCH_TIMEOUT).await
}

/// 与 [`fetch_and_save`] 相同，超时可指定（测试用短超时验证挂死的请求会被掐断）。
async fn fetch_and_save_with_timeout(
    url: &str,
    path: &Path,
    client: reqwest::Client,
    timeout: Duration,
) -> AppResult<()> {
    let mut response = client
        .get(url)
        .header(USER_AGENT, COVER_USER_AGENT)
        .timeout(timeout)
        .send()
        .await
        .change_context_lazy(|| AppError::Custom(String::from("网络请求失败")))?
        .error_for_status()
        .change_context_lazy(|| AppError::Custom(String::from("服务器返回错误状态")))?;

    // 边读边计数：先 bytes() 再判长度只能限盘、限不住内存，超大响应仍会先把内存吃满。
    let mut bytes = Vec::new();
    loop {
        let chunk = response
            .chunk()
            .await
            .change_context_lazy(|| AppError::Custom(String::from("读取响应数据失败")))?;
        let Some(chunk) = chunk else { break };
        if bytes.len().saturating_add(chunk.len()) > MAX_COVER_BYTES {
            return Err(AppError::Custom(format!(
                "封面体积超过 {MAX_COVER_BYTES} 字节上限，已中止读取"
            ))
            .into());
        }
        bytes.extend_from_slice(&chunk);
    }

    // 同步写盘移到 blocking 线程池，别让大文件阻塞 async worker。
    let write_path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        fs::write(&write_path, &bytes)
            .change_context_lazy(|| AppError::Custom(String::from("写入文件失败")))
    })
    .await
    .change_context_lazy(|| AppError::Custom(String::from("写盘任务失败")))??;
    Ok(())
}

/// 将图片转换为 JPG 格式
fn convert_to_jpg(src: &Path, dir: &Path, filename: &str) -> AppResult<PathBuf> {
    let jpg_path = dir.join(format!("{filename}.jpg"));

    image::open(src)
        .change_context_lazy(|| AppError::Custom(String::from("打开图片失败")))?
        .to_rgb8()
        .save(&jpg_path)
        .change_context_lazy(|| AppError::Custom(String::from("保存 JPG 失败")))?;

    // 删除原文件，忽略错误
    let _ = fs::remove_file(src);

    Ok(jpg_path)
}

pub async fn download_cover_with(
    url: &str,
    enabled: bool,
    fmtname: &str,
    client: reqwest::Client,
) -> Option<PathBuf> {
    // 使用 guard clause 提前返回
    if !enabled {
        return None;
    }

    // UA 在 fetch_and_save_with_timeout 的请求上设置；这里不再构造
    // 一个从未被使用的 HeaderMap。

    // 创建下载器
    match cover_downloader::download(url, fmtname, PathBuf::from("data/cover"), client).await {
        Ok(path) => {
            let display_path = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            info!("封面下载成功，路径：{}", display_path.display());
            Some(path)
        }
        Err(e) => {
            error!("封面下载失败: {e:#}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// BUG-55：非 http(s) 的封面 URL 必须在任何 IO 之前被拒绝，
    /// 不能让 file:// 之类借封面通道读本地文件。
    #[tokio::test]
    async fn a_non_http_cover_url_is_rejected_before_any_io() {
        let dir = tempfile::tempdir().unwrap();
        let result = download(
            "file:///etc/passwd.jpg",
            "cover",
            dir.path().to_path_buf(),
            reqwest::Client::new(),
        )
        .await;
        assert!(result.is_err(), "非 http(s) 封面 URL 必须被拒绝");
        assert!(
            std::fs::read_dir(dir.path()).unwrap().next().is_none(),
            "被拒绝的 URL 不应创建任何文件"
        );
    }

    /// BUG-55：封面请求必须携带浏览器 UA（原先在 download_cover_with 里
    /// 构造的 HeaderMap 从未传给请求），且超过 10MiB 的响应体要被拒绝、不落盘。
    #[tokio::test]
    async fn a_cover_request_carries_a_user_agent_and_oversized_body_is_rejected() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_ua = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
        let ua = std::sync::Arc::clone(&seen_ua);
        let app = axum::Router::new().route(
            "/cover.jpg",
            axum::routing::get(move |headers: axum::http::HeaderMap| {
                let ua = std::sync::Arc::clone(&ua);
                async move {
                    *ua.lock().unwrap() = headers
                        .get("user-agent")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    "x".repeat(MAX_COVER_BYTES + 1)
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cover.jpg");
        let result = fetch_and_save_with_timeout(
            &format!("http://{addr}/cover.jpg"),
            &path,
            reqwest::Client::new(),
            Duration::from_secs(10),
        )
        .await;
        server.abort();
        assert_eq!(
            seen_ua.lock().unwrap().as_deref(),
            Some(COVER_USER_AGENT),
            "封面请求必须携带浏览器 UA"
        );
        assert!(result.is_err(), "超过 10MiB 的封面必须被拒绝");
        assert!(!path.exists(), "超限封面不应落盘");
    }

    /// 只接受连接、永远不回响应头的服务器：没有请求级超时，`fetch_and_save`
    /// 会永久挂住并泄漏 detached 任务；有超时则在指定时间内报错返回。
    #[tokio::test]
    async fn a_hung_cover_request_is_cut_off_by_the_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = listener.accept().await;
            std::future::pending::<()>().await;
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cover.jpg");
        let started = std::time::Instant::now();
        let result = fetch_and_save_with_timeout(
            &format!("http://{addr}/cover.jpg"),
            &path,
            reqwest::Client::new(),
            Duration::from_millis(200),
        )
        .await;
        assert!(result.is_err(), "挂死的封面请求应在超时后报错返回");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "超时掐断应在 10 秒内完成，实际 {:?}",
            started.elapsed()
        );
        assert!(!path.exists(), "超时后不应留下半个封面文件");
    }
}
