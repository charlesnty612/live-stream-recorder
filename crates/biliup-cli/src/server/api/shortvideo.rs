//! 抖音作品备份：解析单条视频/图集/音频，下载到本地。
//!
//! P0 只做单条作品、本人或已授权内容；不做主页批量、喜欢/收藏、去水印宣传。
//! 任务存内存 + JSON 快照，避免引入新的 SQLite 迁移。

use crate::server::api::access::Caller;
use axum::Json;
use axum::extract::{Path, Query};
use axum::http::{HeaderMap, StatusCode};
use biliup::downloader::shortvideo::{
    DouyinShortVideo, MediaKind, ParsedDetail, ParsedView, QualityChoice, author_dir,
    download_asset, extension_from, safe_component,
};
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, Semaphore};

// ---- 终态任务/历史淘汰与列表分页 ----
/// 终态任务最长保留 7 天；历史最长保留 30 天。超过条数上限时按更新时间淘汰最旧的终态项。
const TASK_RETENTION_SECS: i64 = 7 * 24 * 3600;
const HISTORY_RETENTION_SECS: i64 = 30 * 24 * 3600;
const MAX_TASKS: usize = 500;
const MAX_HISTORY: usize = 2000;
const DEFAULT_PAGE_SIZE: usize = 50;
const MAX_PAGE_SIZE: usize = 200;

// ---- cookie.json 防护 ----
const MAX_COOKIE_BYTES: usize = 16 * 1024;
const COOKIE_MAX_AGE_SECS: i64 = 30 * 24 * 3600;
/// 允许写入抖音 cookie 的字段名；解析时逐项校验，拒绝未知字段。
const COOKIE_FIELD_WHITELIST: &[&str] = &[
    "ttwid",
    "uifid",
    "sessionid",
    "sessionid_ss",
    "sid_tt",
    "sid_guard",
    "uid_tt",
    "uid_tt_ss",
    "odin_tt",
    "passport_csrf_token",
    "passport_csrf_token_default",
    "msToken",
    "s_v_web_id",
    "tt_scid",
    "store-country-code",
    "store-country-code-src",
    "d_ticket",
    "downloadSim",
    "time_zone",
    "device_web_cpu_core",
    "device_web_memory_size",
    "fp",
    "ttwid_ss",
];

// ---- bridge 回调 token ----
const BRIDGE_TOKEN_TTL: Duration = Duration::from_secs(120);
const BRIDGE_TOKEN_CAPACITY: usize = 64;
const BRIDGE_SWEEP_INTERVAL: Duration = Duration::from_secs(15);
const BRIDGE_TOKEN_HEADER: &str = "x-bridge-token";
const BRIDGE_SESSION_HEADER: &str = "x-bridge-session";

static SERVICE: OnceLock<Arc<ShortVideoService>> = OnceLock::new();

fn service() -> &'static Arc<ShortVideoService> {
    SERVICE.get_or_init(|| Arc::new(ShortVideoService::new()))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskItem {
    pub seq: usize,
    pub kind: String,
    pub label: String,
    pub file_path: Option<String>,
    pub status: String,
    pub bytes: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: u64,
    pub aweme_id: String,
    pub kind: String,
    pub title: String,
    pub author: String,
    pub quality: String,
    pub parts: Vec<String>,
    pub status: String,
    pub total: usize,
    pub done: usize,
    pub bytes: u64,
    pub error: Option<String>,
    #[serde(default)]
    pub batch_id: Option<u64>,
    #[serde(default)]
    pub batch_title: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub items: Vec<TaskItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    aweme_id: String,
    kind: String,
    quality: String,
    title: String,
    author: String,
    file_path: String,
    downloaded_at: i64,
}

/// 持久化健康状态，供前端观察降级/失败，不再静默吞错。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistState {
    /// 最近一次持久化是否成功。
    pub ok: bool,
    /// 连续失败次数（成功时清零）。
    pub failures: u32,
    /// 最近一次失败摘要（不含任何敏感数据）。
    pub last_error: Option<String>,
    pub last_error_at: Option<i64>,
}

impl Default for PersistState {
    fn default() -> Self {
        Self {
            ok: true,
            failures: 0,
            last_error: None,
            last_error_at: None,
        }
    }
}

/// BUG-49: 每次 run_task 的执行控制。cancel 置 cancelled，retry 置 superseded
/// 并换新的 RunControl；旧 run_task 在检查点感知 superseded 后退出，
/// 避免「取消后立即重试」时两个 run_task 并发写同一文件。
#[derive(Default)]
struct RunControl {
    cancelled: AtomicBool,
    superseded: AtomicBool,
}
impl RunControl {
    fn is_stopped(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed) || self.superseded.load(Ordering::Relaxed)
    }
}

struct CookieStore(tokio::sync::Mutex<String>);

pub struct ShortVideoService {
    client: reqwest::Client,
    douyin: DouyinShortVideo,
    data_dir: PathBuf,
    tasks: Mutex<HashMap<u64, Task>>,
    cancels: Mutex<HashMap<u64, Arc<RunControl>>>,
    history: Mutex<HashMap<String, HistoryEntry>>,
    next_id: AtomicU64,
    next_batch_id: AtomicU64,
    semaphore: Arc<Semaphore>,
    cookie: CookieStore,
    cookie_once: tokio::sync::OnceCell<()>,
    /// 最近一次持久化结果，前端可观察降级/失败。
    persist_state: Mutex<PersistState>,
}

const MAX_SHORTVIDEO_REDIRECTS: usize = 5;

fn shortvideo_redirect_allowed(hops: usize, url: &reqwest::Url) -> Result<(), &'static str> {
    if hops > MAX_SHORTVIDEO_REDIRECTS {
        return Err("短视频请求重定向次数过多");
    }
    let allowed_host = url.host_str().is_some_and(|host| {
        let h = host.to_ascii_lowercase();
        biliup::downloader::shortvideo::download::host_allowed(&h)
            || h == "iesdouyin.com"
            || h.ends_with(".iesdouyin.com")
    });
    if url.scheme() != "https" || !allowed_host {
        Err("短视频请求重定向到了非白名单目标")
    } else {
        Ok(())
    }
}

fn build_shortvideo_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
             (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36",
        )
        .timeout(Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::custom(
            |attempt| match shortvideo_redirect_allowed(attempt.previous().len(), attempt.url()) {
                Ok(()) => attempt.follow(),
                Err(msg) => attempt.error(msg),
            },
        ))
        .build()
        .unwrap_or_else(|error| {
            tracing::error!(%error, "短视频客户端构建失败，降级为禁止重定向客户端");
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("fallback no-redirect reqwest client")
        })
}

impl ShortVideoService {
    fn new() -> Self {
        let data_dir = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join("data")
            .join("shortvideo");
        Self::with_data_dir(data_dir)
    }

    /// 用指定数据目录构造服务，便于测试隔离；生产走 Self::new。
    fn with_data_dir(data_dir: PathBuf) -> Self {
        if let Err(error) = std::fs::create_dir_all(&data_dir) {
            tracing::warn!(%error, "短视频数据目录创建失败");
        }
        // BUG-05：逐跳校验重定向目标，仅放行 https + 抖音/字节白名单域名，防止 302 跳往内网/元数据。
        let client = build_shortvideo_client();

        // 读取 cookie 时做长度/字段白名单/过期校验，任一失败即视为无 cookie。
        let cookie = load_valid_cookie(&data_dir);

        // BUG-25: 快照写的是 Vec<Task> 数组，旧版本写的是 HashMap<u64, Task> Map。
        // 两种格式都接受；解析失败打 warn 而不是静默吞掉（否则每次重启任务全丢）。
        let mut tasks: HashMap<u64, Task> =
            match std::fs::read_to_string(data_dir.join("tasks.json")) {
                Ok(text) => match serde_json::from_str::<Vec<Task>>(&text) {
                    Ok(list) => list.into_iter().map(|task| (task.id, task)).collect(),
                    Err(_) => match serde_json::from_str::<HashMap<u64, Task>>(&text) {
                        Ok(map) => map,
                        Err(error) => {
                            tracing::warn!(%error, "短视频 tasks.json 解析失败，按空任务列表启动");
                            HashMap::new()
                        }
                    },
                },
                Err(_) => HashMap::new(),
            };
        // 启动对账——running/pending 转为可重试 failed，避免重复执行且不永久转圈。
        let recovered = reconcile_interrupted_tasks(&mut tasks, now_secs());
        if recovered > 0 {
            let list: Vec<&Task> = tasks.values().collect();
            match serde_json::to_string_pretty(&list) {
                Ok(text) => {
                    if let Err(error) = write_atomic(&data_dir.join("tasks.json"), text.as_bytes())
                    {
                        tracing::warn!(%error, "短视频启动对账写盘失败");
                    }
                }
                Err(error) => tracing::warn!(%error, "短视频启动对账序列化失败"),
            }
            tracing::info!(
                count = recovered,
                "短视频启动对账：中断任务已转为可重试失败"
            );
        }

        let history: HashMap<String, HistoryEntry> =
            std::fs::read_to_string(data_dir.join("history.json"))
                .ok()
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_default();

        let next_id = tasks.keys().copied().max().unwrap_or(0) + 1;
        // next_batch_id 随快照持久化；旧快照取历史最大批次+1。
        let next_batch_id = load_next_batch_id(&data_dir, &tasks);
        Self {
            client: client.clone(),
            douyin: DouyinShortVideo::new(client),
            data_dir,
            tasks: Mutex::new(tasks),
            cancels: Mutex::new(HashMap::new()),
            history: Mutex::new(history),
            next_id: AtomicU64::new(next_id),
            next_batch_id: AtomicU64::new(next_batch_id),
            semaphore: Arc::new(Semaphore::new(2)),
            cookie: CookieStore(tokio::sync::Mutex::new(cookie)),
            cookie_once: tokio::sync::OnceCell::new(),
            persist_state: Mutex::new(PersistState::default()),
        }
    }

    async fn ensure_cookie(&self) {
        self.cookie_once
            .get_or_init(|| async {
                let cookie = self.cookie.0.lock().await.clone();
                if !cookie.is_empty() {
                    self.douyin.set_cookie(Some(cookie)).await;
                }
            })
            .await;
    }

    /// 持久化任务快照，返回 Result；写失败统一记录到 persist_state，前端可观察。
    async fn persist_tasks(&self) -> Result<(), String> {
        // BUG-49: 先拿写盘锁，持锁期间完成「快照序列化 + 写入」，杜绝
        // 旧快照在 B 写入后又被 A 写回（先释内存锁再取写盘锁的 TOCTOU）。
        let disk_guard = DISK_WRITE_LOCK.lock().await;
        let text = {
            let mut tasks = self.tasks.lock().await;
            // 终态任务按保留期/条数淘汰，活动任务（pending/running）永不淘汰。
            let evicted = evict_terminal_tasks(&mut tasks, now_secs());
            if evicted > 0 {
                tracing::info!(evicted, "终态任务已按保留策略淘汰");
            }
            let list: Vec<&Task> = tasks.values().collect();
            serde_json::to_string_pretty(&list)
        };
        let text = text.map_err(|error| error.to_string())?;
        let path = self.data_dir.join("tasks.json");
        let bytes = text.into_bytes();
        let result =
            tokio::task::spawn_blocking(move || write_atomic_blocking(&path, &bytes, false))
                .await
                .map_err(|error| error.to_string())?
                .map_err(|error| error.to_string());
        drop(disk_guard);
        self.record_persist(&result).await;
        result
    }

    /// 持久化历史快照，返回 Result；写失败统一记录。
    async fn persist_history(&self) -> Result<(), String> {
        let text = {
            let mut history = self.history.lock().await;
            // 历史按保留期/条数淘汰。
            let evicted = evict_history(&mut history, now_secs());
            if evicted > 0 {
                tracing::info!(evicted, "历史记录已按保留策略淘汰");
            }
            serde_json::to_string_pretty(&*history)
        };
        let text = text.map_err(|error| error.to_string())?;
        let result =
            write_atomic_async(&self.data_dir.join("history.json"), text.as_bytes(), false)
                .await
                .map_err(|error| error.to_string());
        self.record_persist(&result).await;
        result
    }

    /// 持久化批次号快照，与任务快照同目录。
    async fn persist_batch_id(&self, value: u64) -> Result<(), String> {
        let text = format!("{{\"next_batch_id\":{value}}}");
        let result = write_atomic_async(&self.data_dir.join("meta.json"), text.as_bytes(), false)
            .await
            .map_err(|error| error.to_string());
        self.record_persist(&result).await;
        result
    }

    /// 统一记录持久化结果；错误摘要只含 io 描述，不含任何用户数据。
    async fn record_persist(&self, result: &Result<(), String>) {
        let mut state = self.persist_state.lock().await;
        match result {
            Ok(()) => {
                state.ok = true;
                state.failures = 0;
            }
            Err(error) => {
                state.ok = false;
                state.failures = state.failures.saturating_add(1);
                state.last_error = Some(error.clone());
                state.last_error_at = Some(now_secs());
                tracing::warn!(error = %error, "短视频持久化失败，任务仍保留在内存，可重试");
            }
        }
    }

    async fn task_snapshot(&self, id: u64) -> Option<Task> {
        self.tasks.lock().await.get(&id).cloned()
    }

    async fn update_item(
        &self,
        task_id: u64,
        seq: usize,
        status: &str,
        bytes: u64,
        error: Option<String>,
    ) {
        let mut tasks = self.tasks.lock().await;
        if let Some(task) = tasks.get_mut(&task_id) {
            if let Some(item) = task.items.iter_mut().find(|item| item.seq == seq) {
                item.status = status.to_string();
                if bytes > 0 {
                    item.bytes = bytes;
                }
                item.error = error;
            }
            task.updated_at = now_secs();
        }
    }

    async fn finish_item(&self, task_id: u64, seq: usize, path: String, bytes: u64) {
        let mut tasks = self.tasks.lock().await;
        if let Some(task) = tasks.get_mut(&task_id) {
            if let Some(item) = task.items.iter_mut().find(|item| item.seq == seq) {
                item.status = "done".to_string();
                item.file_path = Some(path);
                item.bytes = bytes;
                item.error = None;
            }
            task.done += 1;
            task.bytes = task.bytes.saturating_add(bytes);
            task.updated_at = now_secs();
        }
    }

    /// BUG-49: 控制句柄由 spawn 方创建并显式传入，不能在这里从 map 里取——
    /// 否则「取消后立即重试」时旧 run_task 尚未执行到此处，会取到 retry 新插入的
    /// 控制句柄而不退出，与新任务并发写同一文件。
    async fn run_task(self: Arc<Self>, task_id: u64, cancel: Arc<RunControl>) {
        let Some(task) = self.task_snapshot(task_id).await else {
            return;
        };
        {
            let mut tasks = self.tasks.lock().await;
            if let Some(task) = tasks.get_mut(&task_id) {
                task.status = "running".to_string();
                task.error = None;
                task.updated_at = now_secs();
            }
        }
        if let Err(error) = self.persist_tasks().await {
            tracing::error!(error = %error, "running 状态落盘失败");
        }

        let _permit = match self.semaphore.acquire().await {
            Ok(permit) => permit,
            Err(_) => return,
        };
        if cancel.is_stopped() {
            if let Err(error) = self.finish_cancelled(task_id).await {
                tracing::error!(error = %error, "取消终态落盘失败");
            }
            return;
        }

        let detail = match self.douyin.fetch_detail(&task.aweme_id).await {
            Ok(detail) => detail,
            Err(error) => {
                if let Err(error) = self.fail_task(task_id, error).await {
                    tracing::error!(error = %error, "失败终态落盘失败");
                }
                return;
            }
        };
        let quality = select_quality(&detail, &task.quality);
        let cookie = self.douyin.browser_cookie().await;
        let cookie = (!cookie.is_empty()).then_some(cookie.as_str());
        let dir = author_dir(&self.data_dir, &detail.view.author, &detail.view.sec_uid);
        // 文件名附加 task_id 唯一后缀，避免并发任务写同名文件互相覆盖。
        let base = format!("{}_{}", file_base(&detail.view), task_id);
        let mut downloaded = Vec::new();

        for item in task.items.clone() {
            if cancel.is_stopped() {
                if let Err(error) = self.finish_cancelled(task_id).await {
                    tracing::error!(error = %error, "取消终态落盘失败");
                }
                return;
            }
            self.update_item(task_id, item.seq, "running", 0, None)
                .await;
            let result = match item.kind.as_str() {
                "video" => {
                    if let Some(choice) = quality {
                        let ext = extension_from(&choice.url, None, "mp4");
                        let path = dir.join(format!(
                            "{}_{}.{}",
                            base,
                            safe_component(&choice.view.label, 20),
                            ext
                        ));
                        download_asset(
                            &self.client,
                            &choice.url,
                            &path,
                            "https://www.douyin.com/",
                            cookie,
                        )
                        .await
                        .map(|bytes| (path, bytes))
                    } else {
                        Err("没有可用的视频画质".to_string())
                    }
                }
                "audio" => {
                    if let Some(audio) = &detail.audio {
                        let ext = extension_from(&audio.url, None, "m4a");
                        let path = dir.join(format!("{}_audio.{}", base, ext));
                        download_asset(
                            &self.client,
                            &audio.url,
                            &path,
                            "https://www.douyin.com/",
                            cookie,
                        )
                        .await
                        .map(|bytes| (path, bytes))
                    } else {
                        Err("作品没有原声".to_string())
                    }
                }
                "image" => {
                    let index = item.seq.saturating_sub(1);
                    if let Some(image) = detail.images.get(index) {
                        let ext = extension_from(&image.url, None, "jpg");
                        let path = dir.join(format!("{}_images", base)).join(format!(
                            "{:02}.{}",
                            index + 1,
                            ext
                        ));
                        download_asset(
                            &self.client,
                            &image.url,
                            &path,
                            "https://www.douyin.com/",
                            cookie,
                        )
                        .await
                        .map(|bytes| (path, bytes))
                    } else {
                        Err("图集条目不存在".to_string())
                    }
                }
                _ => Err("未知的下载类型".to_string()),
            };

            match result {
                Ok((path, bytes)) => {
                    let path_text = path.to_string_lossy().to_string();
                    self.finish_item(task_id, item.seq, path_text.clone(), bytes)
                        .await;
                    downloaded.push((item.kind.clone(), path_text));
                    if let Err(error) = self.persist_tasks().await {
                        tracing::error!(error = %error, "进度落盘失败");
                    }
                }
                Err(error) => {
                    self.update_item(task_id, item.seq, "failed", 0, Some(error.clone()))
                        .await;
                    if let Err(error) = self.fail_task(task_id, error).await {
                        tracing::error!(error = %error, "失败终态落盘失败");
                    }
                    return;
                }
            }
        }

        {
            let mut tasks = self.tasks.lock().await;
            if let Some(task) = tasks.get_mut(&task_id) {
                task.status = "done".to_string();
                task.updated_at = now_secs();
            }
        }
        {
            let mut history = self.history.lock().await;
            for (kind, path) in downloaded {
                let key = format!("{}:{}:{}", task.aweme_id, kind, task.quality);
                history.insert(
                    key,
                    HistoryEntry {
                        aweme_id: task.aweme_id.clone(),
                        kind,
                        quality: task.quality.clone(),
                        title: task.title.clone(),
                        author: task.author.clone(),
                        file_path: path,
                        downloaded_at: now_secs(),
                    },
                );
            }
        }
        if let Err(error) = self.persist_tasks().await {
            tracing::error!(error = %error, "完成终态落盘失败");
        }
        if let Err(error) = self.persist_history().await {
            tracing::error!(error = %error, "历史落盘失败");
        }
    }

    /// runner 内部的取消终态落盘。item 与 task 状态保持一致；写失败向上返回并记录。
    async fn finish_cancelled(&self, task_id: u64) -> Result<(), String> {
        {
            let mut tasks = self.tasks.lock().await;
            if let Some(task) = tasks.get_mut(&task_id) {
                task.status = "cancelled".to_string();
                task.updated_at = now_secs();
                for item in &mut task.items {
                    if item.status == "pending" || item.status == "running" {
                        item.status = "cancelled".to_string();
                    }
                }
            }
        }
        self.persist_tasks().await
    }

    /// runner 内部的失败终态落盘。item 与 task 状态保持一致；写失败向上返回并记录。
    async fn fail_task(&self, task_id: u64, error: String) -> Result<(), String> {
        {
            let mut tasks = self.tasks.lock().await;
            if let Some(task) = tasks.get_mut(&task_id) {
                task.status = "failed".to_string();
                task.error = Some(error.clone());
                task.updated_at = now_secs();
                for item in &mut task.items {
                    if item.status == "pending" || item.status == "running" {
                        item.status = "failed".to_string();
                        item.error = Some(error.clone());
                    }
                }
            }
        }
        self.persist_tasks().await
    }
}

/// 串行化所有落盘写入：并发 persist 不能抢同一个临时文件或 rename 到一半。
static DISK_WRITE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 唯一临时文件名（与目标同目录，保证 rename 原子）：进程 id + 单调计数。
fn unique_tmp_path(path: &std::path::Path) -> std::path::PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    path.with_file_name(format!(".{name}.{}.{seq}.tmp", std::process::id()))
}

/// 阻塞写：唯一临时名 → 私有文件以 0600 创建（Unix）→ 写满 → sync_all → 原子改名。
fn write_atomic_blocking(
    path: &std::path::Path,
    bytes: &[u8],
    private: bool,
) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = unique_tmp_path(path);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    #[cfg(windows)]
    if private {
        // Windows 没有 chmod 语义，落盘后仍用 ACL 收紧。
        set_private_file_permissions(&tmp)?;
    }
    #[cfg(not(any(unix, windows)))]
    let _ = private;
    if let Err(error) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error);
    }
    Ok(())
}

/// 异步写：拿串行化锁后交给阻塞线程池，避免在 async 运行时里做同步 IO。
async fn write_atomic_async(
    path: &std::path::Path,
    bytes: &[u8],
    private: bool,
) -> std::io::Result<()> {
    let _guard = DISK_WRITE_LOCK.lock().await;
    let path = path.to_path_buf();
    let bytes = bytes.to_vec();
    tokio::task::spawn_blocking(move || write_atomic_blocking(&path, &bytes, private))
        .await
        .map_err(|error| std::io::Error::other(format!("落盘任务失败: {error}")))?
}

/// 启动对账时的同步写：此时还没有并发写者，无需锁。
fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    write_atomic_blocking(path, bytes, false)
}

/// 写入敏感文件——以私有权限创建临时文件，sync_all 后原子改名。
async fn write_atomic_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    write_atomic_async(path, bytes, true).await
}

/// 入队在途幂等键 = aweme_id + 规范化 quality + 排序去重的 parts。
fn inflight_key(aweme_id: &str, quality: &str, parts: &[String]) -> String {
    let mut normalized_parts = parts.to_vec();
    normalized_parts.sort();
    normalized_parts.dedup();
    format!(
        "{}|{}|{}",
        aweme_id.trim(),
        quality.trim().to_ascii_lowercase(),
        normalized_parts.join(",")
    )
}

fn is_terminal_status(status: &str) -> bool {
    matches!(status, "done" | "failed" | "cancelled")
}

/// 淘汰过期的终态任务与超出条数上限的最旧终态任务，返回淘汰数量。
fn evict_terminal_tasks(tasks: &mut HashMap<u64, Task>, now: i64) -> usize {
    let mut victims: Vec<u64> = tasks
        .values()
        .filter(|task| {
            is_terminal_status(&task.status)
                && now.saturating_sub(task.updated_at) > TASK_RETENTION_SECS
        })
        .map(|task| task.id)
        .collect();
    let remaining = tasks.len().saturating_sub(victims.len());
    if remaining > MAX_TASKS {
        let mut terminal: Vec<(u64, i64)> = tasks
            .values()
            .filter(|task| is_terminal_status(&task.status) && !victims.contains(&task.id))
            .map(|task| (task.id, task.updated_at))
            .collect();
        // 最旧优先淘汰，保证排序稳定。
        terminal.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        for (id, _) in terminal.into_iter().take(remaining - MAX_TASKS) {
            victims.push(id);
        }
    }
    for id in &victims {
        tasks.remove(id);
    }
    victims.len()
}

/// 淘汰过期历史与超出条数上限的最旧历史，返回淘汰数量。
fn evict_history(history: &mut HashMap<String, HistoryEntry>, now: i64) -> usize {
    let mut victims: Vec<String> = history
        .iter()
        .filter(|(_, entry)| now.saturating_sub(entry.downloaded_at) > HISTORY_RETENTION_SECS)
        .map(|(key, _)| key.clone())
        .collect();
    let remaining = history.len().saturating_sub(victims.len());
    if remaining > MAX_HISTORY {
        let mut oldest: Vec<(String, i64)> = history
            .iter()
            .filter(|(key, _)| !victims.contains(key))
            .map(|(key, entry)| (key.clone(), entry.downloaded_at))
            .collect();
        oldest.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        for (key, _) in oldest.into_iter().take(remaining - MAX_HISTORY) {
            victims.push(key);
        }
    }
    for key in &victims {
        history.remove(key);
    }
    victims.len()
}

/// 分页参数；page 从 0 起，page_size 有上限，防止一次性拉全量。
#[derive(Debug, Deserialize)]
pub struct Pagination {
    #[serde(default)]
    pub page: usize,
    #[serde(default = "default_page_size")]
    pub page_size: usize,
}

fn default_page_size() -> usize {
    DEFAULT_PAGE_SIZE
}

fn paginate<T>(mut list: Vec<T>, page: usize, page_size: usize) -> Vec<T> {
    let page_size = page_size.clamp(1, MAX_PAGE_SIZE);
    let start = page.saturating_mul(page_size).min(list.len());
    list.drain(..start);
    list.truncate(page_size);
    list
}

/// 校验并规范化 cookie：长度上限 + 字段白名单；错误信息不含 cookie 原文。
fn validate_cookie(cookie: &str) -> Result<String, String> {
    if cookie.len() > MAX_COOKIE_BYTES {
        return Err(format!("Cookie 超过 {MAX_COOKIE_BYTES} 字节上限"));
    }
    let mut kept: Vec<String> = Vec::new();
    for pair in cookie.split(';') {
        let pair = pair.trim();
        if pair.is_empty() {
            continue;
        }
        let Some((key, value)) = pair.split_once('=') else {
            return Err("Cookie 字段格式非法（缺少 =）".to_string());
        };
        let key = key.trim();
        let value = value.trim();
        if !COOKIE_FIELD_WHITELIST.contains(&key) {
            return Err("Cookie 含非白名单字段".to_string());
        }
        if value.is_empty() {
            return Err("Cookie 字段值为空".to_string());
        }
        kept.push(format!("{key}={value}"));
    }
    if kept.is_empty() {
        return Err("Cookie 不含有效字段".to_string());
    }
    Ok(kept.join("; "))
}

#[derive(Serialize, Deserialize)]
struct CookiePayload {
    cookie: String,
    #[serde(default)]
    saved_at: i64,
}

/// 跨平台把敏感文件权限收紧到仅当前用户可读写。
fn set_private_file_permissions(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
    }
    #[cfg(windows)]
    {
        set_private_file_permissions_windows(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Ok(())
    }
}

#[cfg(windows)]
fn set_private_file_permissions_windows(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        EXPLICIT_ACCESS_W, SE_FILE_OBJECT, SET_ACCESS, SetEntriesInAclW, SetNamedSecurityInfoW,
        TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, GetTokenInformation, PROTECTED_DACL_SECURITY_INFORMATION,
        PSID, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut buf = [0u8; 512];
        let mut needed: u32 = 0;
        let ok = GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr() as *mut core::ffi::c_void,
            buf.len() as u32,
            &mut needed,
        );
        CloseHandle(token);
        if ok == 0 || needed as usize > buf.len() {
            return Err(std::io::Error::last_os_error());
        }
        let user: &TOKEN_USER = &*(buf.as_ptr() as *const TOKEN_USER);
        let sid: PSID = user.User.Sid;

        let mut trustee: TRUSTEE_W = core::mem::zeroed();
        trustee.TrusteeForm = TRUSTEE_IS_SID;
        trustee.TrusteeType = TRUSTEE_IS_USER;
        trustee.ptstrName = sid as windows_sys::core::PWSTR;

        let mut entry: EXPLICIT_ACCESS_W = core::mem::zeroed();
        // GENERIC_ALL = 0x10000000：仅当前用户完全控制，移除所有继承 ACE。
        entry.grfAccessPermissions = 0x10000000;
        entry.grfAccessMode = SET_ACCESS;
        entry.grfInheritance = 0;
        entry.Trustee = trustee;

        let mut new_acl: *mut ACL = std::ptr::null_mut();
        let rc = SetEntriesInAclW(1, &entry, std::ptr::null(), &mut new_acl);
        if rc != 0 || new_acl.is_null() {
            return Err(std::io::Error::from_raw_os_error(rc as i32));
        }

        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let set_rc = SetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            new_acl,
            std::ptr::null(),
        );
        LocalFree(new_acl as HLOCAL);
        if set_rc != 0 {
            return Err(std::io::Error::from_raw_os_error(set_rc as i32));
        }
        Ok(())
    }
}

/// 读取 cookie 时校验长度/白名单/过期；过期（含旧版无时间戳）视为需轮换。
fn load_valid_cookie(data_dir: &std::path::Path) -> String {
    let Ok(text) = std::fs::read_to_string(data_dir.join("cookie.json")) else {
        return String::new();
    };
    let Ok(payload) = serde_json::from_str::<CookiePayload>(&text) else {
        tracing::warn!("短视频 cookie.json 解析失败，已忽略");
        return String::new();
    };
    if payload.saved_at <= 0 || now_secs().saturating_sub(payload.saved_at) > COOKIE_MAX_AGE_SECS {
        tracing::warn!("短视频 cookie 已过期，需要重新设置");
        return String::new();
    }
    match validate_cookie(&payload.cookie) {
        Ok(cookie) => cookie,
        Err(error) => {
            tracing::warn!(error = %error, "短视频 cookie 校验失败，已忽略");
            String::new()
        }
    }
}

/// 启动对账——把上次进程遗留的 running/pending 转为可重试 failed。
/// 策略参考 clips::recover_submits：不自动重跑（避免重复执行），只标记为明确失败供用户重试。
/// item 与 task 状态保持一致，返回被对账的任务数。
fn reconcile_interrupted_tasks(tasks: &mut HashMap<u64, Task>, now: i64) -> usize {
    let mut recovered = 0usize;
    for task in tasks.values_mut() {
        if task.status == "running" || task.status == "pending" {
            task.status = "failed".to_string();
            task.error = Some("进程重启：任务未完成，可重试".to_string());
            task.updated_at = now;
            for item in &mut task.items {
                if item.status == "running" || item.status == "pending" {
                    item.status = "failed".to_string();
                    item.error = Some("进程重启中断".to_string());
                }
            }
            recovered += 1;
        }
    }
    recovered
}

/// 从 meta.json 读取 next_batch_id；旧快照没有时取历史最大批次+1。
fn load_next_batch_id(data_dir: &std::path::Path, tasks: &HashMap<u64, Task>) -> u64 {
    let stored = std::fs::read_to_string(data_dir.join("meta.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|json| json.get("next_batch_id").and_then(|value| value.as_u64()))
        .unwrap_or(1);
    let historical_max = tasks
        .values()
        .filter_map(|task| task.batch_id)
        .max()
        .map(|max| max.saturating_add(1))
        .unwrap_or(1);
    stored.max(historical_max)
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn file_base(view: &ParsedView) -> String {
    let date = DateTime::from_timestamp(view.create_time, 0)
        .map(|date| date.with_timezone(&Local).format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "unknown-date".to_string());
    format!(
        "{}_{}_{}",
        date,
        safe_component(&view.title, 80),
        view.aweme_id
    )
}

fn select_quality<'a>(detail: &'a ParsedDetail, requested: &str) -> Option<&'a QualityChoice> {
    if requested.is_empty() || requested == "highest" || requested == "original" {
        return detail.qualities.first();
    }
    detail
        .qualities
        .iter()
        .find(|choice| choice.view.label == requested || choice.view.gear == requested)
        .or_else(|| detail.qualities.first())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebviewItem {
    pub aweme_id: String,
    pub kind: String,
    pub title: String,
}

/// 桌面端注入的 WebView 桥：打开抖音主页/合集页，由真实浏览器环境通过风控后抓取作品链接。
#[async_trait::async_trait]
pub trait ShortVideoWebview: Send + Sync {
    async fn enumerate(&self, url: String) -> Result<Vec<WebviewItem>, String>;
}

static WEBVIEW_BRIDGE: OnceLock<Arc<dyn ShortVideoWebview>> = OnceLock::new();

/// 带创建时间的回调令牌条目；token 一次性消费。
struct BridgeTokenEntry {
    sender: tokio::sync::oneshot::Sender<String>,
    created_at: Instant,
    /// 注册时绑定的桌面会话；Some 时回调必须提供匹配会话。
    session: Option<String>,
}

/// 回调注册表 + 上次清扫时间，避免每次回调都全表扫描。
struct BridgeRegistry {
    entries: HashMap<String, BridgeTokenEntry>,
    last_sweep: Instant,
}

impl BridgeRegistry {
    fn empty() -> Self {
        Self {
            entries: HashMap::new(),
            last_sweep: Instant::now(),
        }
    }
}

static BRIDGE_CALLBACKS: OnceLock<StdMutex<BridgeRegistry>> = OnceLock::new();

fn bridge_registry() -> &'static StdMutex<BridgeRegistry> {
    BRIDGE_CALLBACKS.get_or_init(|| StdMutex::new(BridgeRegistry::empty()))
}

/// 惰性定期清扫过期令牌，保证内存不无限增长。
fn sweep_bridge_entries(registry: &mut BridgeRegistry, now: Instant) {
    if now.duration_since(registry.last_sweep) < BRIDGE_SWEEP_INTERVAL {
        return;
    }
    registry.last_sweep = now;
    registry
        .entries
        .retain(|_, entry| now.duration_since(entry.created_at) <= BRIDGE_TOKEN_TTL);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeRegisterError {
    /// 容量打满，拒绝新注册。
    CapacityFull,
}

/// 注册核心逻辑，registry/token/now 全部可注入，便于测试。
fn register_bridge_token_in(
    registry: &mut BridgeRegistry,
    session: Option<String>,
    now: Instant,
    token: String,
) -> Result<tokio::sync::oneshot::Receiver<String>, BridgeRegisterError> {
    sweep_bridge_entries(registry, now);
    if registry.entries.len() >= BRIDGE_TOKEN_CAPACITY {
        return Err(BridgeRegisterError::CapacityFull);
    }
    let (sender, receiver) = tokio::sync::oneshot::channel();
    registry.entries.insert(
        token,
        BridgeTokenEntry {
            sender,
            created_at: now,
            session,
        },
    );
    Ok(receiver)
}

fn random_bridge_token() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 绑定桌面会话注册；桌面端改造后用这个入口携带会话标识。
pub fn bridge_register_session(
    session: String,
) -> Result<(String, tokio::sync::oneshot::Receiver<String>), BridgeRegisterError> {
    let token = random_bridge_token();
    let mut registry = bridge_registry()
        .lock()
        .map_err(|_| BridgeRegisterError::CapacityFull)?;
    let receiver =
        register_bridge_token_in(&mut registry, Some(session), Instant::now(), token.clone())?;
    Ok((token, receiver))
}

/// 为一次 WebView 抓取注册回调令牌（兼容现有桌面端签名）。
/// 容量打满时返回空 token + 已断开的 receiver，日志只记容量事件不记 token。
pub fn bridge_register() -> (String, tokio::sync::oneshot::Receiver<String>) {
    let token = random_bridge_token();
    let mut registry = bridge_registry()
        .lock()
        .expect("bridge registry mutex poisoned");
    match register_bridge_token_in(&mut registry, None, Instant::now(), token.clone()) {
        Ok(receiver) => (token, receiver),
        Err(_) => {
            tracing::warn!("shortvideo bridge registry full; refusing token registration");
            let (_sender, receiver) = tokio::sync::oneshot::channel();
            (String::new(), receiver)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeConsumeOutcome {
    /// 一次性消费成功，交回数据发送端。
    Delivered,
    Invalid,
    Expired,
    SessionMismatch,
    /// 容量打满时拒绝未知 token，避免暴力枚举。
    RateLimited,
}

/// 消费核心逻辑，可注入 registry/时间，便于 TTL、重放、并发、容量测试。
fn consume_bridge_token_in(
    registry: &mut BridgeRegistry,
    token: &str,
    session: Option<&str>,
    data: String,
    now: Instant,
) -> BridgeConsumeOutcome {
    sweep_bridge_entries(registry, now);
    let is_full = registry.entries.len() >= BRIDGE_TOKEN_CAPACITY;
    let Some(entry) = registry.entries.get(token) else {
        return if is_full {
            BridgeConsumeOutcome::RateLimited
        } else {
            BridgeConsumeOutcome::Invalid
        };
    };
    if now.duration_since(entry.created_at) > BRIDGE_TOKEN_TTL {
        registry.entries.remove(token);
        return BridgeConsumeOutcome::Expired;
    }
    if let Some(expected) = &entry.session {
        if session != Some(expected.as_str()) {
            return BridgeConsumeOutcome::SessionMismatch;
        }
    }
    // 一次性消费：取出即删除，并发下只有一个请求能拿到 sender。
    let Some(entry) = registry.entries.remove(token) else {
        return BridgeConsumeOutcome::Invalid;
    };
    let _ = entry.sender.send(data);
    BridgeConsumeOutcome::Delivered
}

/// 识别 query 里是否夹带 token（旧传输方式，必须明确拒绝）。
fn query_has_token(raw: &str) -> bool {
    raw.split('&').any(|pair| {
        pair.split_once('=')
            .is_some_and(|(key, _)| key.eq_ignore_ascii_case("token"))
    })
}

#[derive(Debug, Deserialize)]
pub struct BridgeCallbackBody {
    pub data: String,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub session: Option<String>,
}

/// 新回调入口——token 只从 Header 或 POST body 读取，绝不接受 query。
pub async fn bridge_callback(
    headers: HeaderMap,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
    axum::Json(payload): axum::Json<BridgeCallbackBody>,
) -> StatusCode {
    if query_has_token(raw_query.as_deref().unwrap_or("")) {
        tracing::warn!("shortvideo bridge callback rejected: token in query string");
        return StatusCode::BAD_REQUEST;
    }
    let token = headers
        .get(BRIDGE_TOKEN_HEADER)
        .and_then(|value| value.to_str().ok())
        .or(payload.token.as_deref());
    let Some(token) = token else {
        return StatusCode::UNAUTHORIZED;
    };
    let session = headers
        .get(BRIDGE_SESSION_HEADER)
        .and_then(|value| value.to_str().ok())
        .or(payload.session.as_deref());
    let outcome = {
        let mut registry = bridge_registry()
            .lock()
            .expect("bridge registry mutex poisoned");
        consume_bridge_token_in(&mut registry, token, session, payload.data, Instant::now())
    };
    match outcome {
        BridgeConsumeOutcome::Delivered => StatusCode::OK,
        BridgeConsumeOutcome::Invalid => StatusCode::NOT_FOUND,
        BridgeConsumeOutcome::Expired => StatusCode::GONE,
        BridgeConsumeOutcome::SessionMismatch => StatusCode::FORBIDDEN,
        BridgeConsumeOutcome::RateLimited => StatusCode::TOO_MANY_REQUESTS,
    }
}

/// 旧 GET + query 回调入口明确拒绝，并提示改用 Header/POST。
pub async fn bridge_callback_legacy_query() -> StatusCode {
    tracing::warn!("shortvideo bridge callback rejected: GET query transport is disabled");
    StatusCode::BAD_REQUEST
}

/// 公开的本地回调路由；token 一次性、随机 128 位、带 TTL/容量上限。
pub fn bridge_router() -> axum::Router<()> {
    // `/v1/shortvideo/storage-status` 的处理函数需要 `Caller`，已移入 `router.rs`
    // 的受保护路由组；留在这里会落到鉴权层之外，必然 500。
    axum::Router::new().route(
        "/v1/shortvideo/bridge/callback",
        axum::routing::get(bridge_callback_legacy_query).post(bridge_callback),
    )
}

pub fn set_webview_bridge(bridge: Arc<dyn ShortVideoWebview>) {
    let _ = WEBVIEW_BRIDGE.set(bridge);
}

pub fn webview_available() -> bool {
    WEBVIEW_BRIDGE.get().is_some()
}

#[derive(Deserialize)]
pub struct EnumerateRequest {
    pub url: String,
}

#[derive(Serialize)]
pub struct EnumerateResponse {
    pub items: Vec<WebviewItem>,
    pub count: usize,
}

fn is_batch_source(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    if host != "douyin.com" && !host.ends_with(".douyin.com") {
        return false;
    }
    let segments: Vec<&str> = parsed
        .path_segments()
        .map(|segments| segments.filter(|segment| !segment.is_empty()).collect())
        .unwrap_or_default();
    matches!(
        segments.first().copied(),
        Some("user" | "collection" | "mix")
    )
}

pub async fn enumerate(
    _caller: Caller,
    Json(request): Json<EnumerateRequest>,
) -> Result<Json<EnumerateResponse>, (StatusCode, String)> {
    let url = request.url.trim().to_string();
    if !is_batch_source(&url) {
        return Err((
            StatusCode::BAD_REQUEST,
            "只支持抖音主页（/user/）或合集（/collection/、/mix/）链接".to_string(),
        ));
    }
    let Some(bridge) = WEBVIEW_BRIDGE.get() else {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            "当前部署不支持自动枚举，请粘贴作品链接".to_string(),
        ));
    };
    let mut items = bridge
        .enumerate(url)
        .await
        .map_err(|error| (StatusCode::BAD_GATEWAY, error))?;
    items.retain(|item| !item.aweme_id.is_empty());
    let count = items.len();
    Ok(Json(EnumerateResponse { items, count }))
}

#[derive(Deserialize)]
pub struct ParseRequest {
    pub text: Option<String>,
    pub url: Option<String>,
}

#[derive(Deserialize)]
pub struct DownloadRequest {
    pub aweme_id: String,
    pub quality: Option<String>,
    pub parts: Option<Vec<String>>,
}

#[derive(Serialize)]
pub struct DownloadResponse {
    pub task_id: u64,
}

#[derive(Serialize)]
pub struct CookieStatus {
    pub has_cookie: bool,
    pub has_ttwid: bool,
    pub has_uifid: bool,
    pub updated_at: Option<i64>,
}

pub async fn parse(
    _caller: Caller,
    Json(request): Json<ParseRequest>,
) -> Result<Json<ParsedView>, (StatusCode, String)> {
    let service = service();
    service.ensure_cookie().await;
    let input = request
        .url
        .or(request.text)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                "请粘贴抖音分享链接或文案".to_string(),
            )
        })?;
    let detail = service
        .douyin
        .parse_input(&input)
        .await
        .map_err(|error| (StatusCode::BAD_REQUEST, error))?;
    Ok(Json(detail.view))
}

async fn enqueue(
    service: &Arc<ShortVideoService>,
    detail: ParsedDetail,
    quality: String,
    parts: Vec<String>,
    batch_id: Option<u64>,
    batch_title: Option<String>,
) -> Result<u64, String> {
    let mut items = Vec::new();
    let mut seq = 0usize;
    if parts.iter().any(|part| part == "video") && detail.view.kind == MediaKind::Video {
        seq += 1;
        items.push(TaskItem {
            seq,
            kind: "video".to_string(),
            label: quality.clone(),
            file_path: None,
            status: "pending".to_string(),
            bytes: 0,
            error: None,
        });
    }
    if parts.iter().any(|part| part == "images") && detail.view.kind == MediaKind::Images {
        for index in 0..detail.images.len() {
            items.push(TaskItem {
                seq: index + 1,
                kind: "image".to_string(),
                label: format!("图片 {}", index + 1),
                file_path: None,
                status: "pending".to_string(),
                bytes: 0,
                error: None,
            });
        }
        // BUG-50: 把外部 seq 推进到图片占用的最大序号，避免后续 audio 的 seq=1
        // 覆盖图片 #1 的下载状态；图片索引用 item.seq - 1，仍保持从 1 连续。
        seq = seq.max(detail.images.len());
    }
    if parts.iter().any(|part| part == "audio") && detail.audio.is_some() {
        seq += 1;
        items.push(TaskItem {
            seq,
            kind: "audio".to_string(),
            label: "原声".to_string(),
            file_path: None,
            status: "pending".to_string(),
            bytes: 0,
            error: None,
        });
    }
    if items.is_empty() {
        return Err("没有可下载的内容".to_string());
    }
    let total = items.len();
    // 在途幂等键，aweme_id + 规范化 quality + 排序去重的 parts。
    let key = inflight_key(&detail.view.aweme_id, &quality, &parts);
    // 检查与插入必须在同一个锁内完成，否则并发双投会各自通过检查产生两个实例。
    let mut tasks = service.tasks.lock().await;
    if let Some((existing_id, _)) = tasks.iter().find(|(_, task)| {
        (task.status == "pending" || task.status == "running")
            && inflight_key(&task.aweme_id, &task.quality, &task.parts) == key
    }) {
        let existing = *existing_id;
        drop(tasks);
        tracing::info!(task_id = existing, "在途幂等命中，复用现有任务");
        return Ok(existing);
    }
    let id = service.next_id.fetch_add(1, Ordering::Relaxed);
    let task = Task {
        id,
        aweme_id: detail.view.aweme_id.clone(),
        kind: match detail.view.kind {
            MediaKind::Video => "video".to_string(),
            MediaKind::Images => "images".to_string(),
        },
        title: detail.view.title.clone(),
        author: detail.view.author.clone(),
        quality,
        parts,
        status: "pending".to_string(),
        total,
        done: 0,
        bytes: 0,
        error: None,
        batch_id,
        batch_title,
        created_at: now_secs(),
        updated_at: now_secs(),
        items,
    };
    tasks.insert(id, task);
    drop(tasks);
    let control = Arc::new(RunControl::default());
    service.cancels.lock().await.insert(id, control.clone());
    if let Err(error) = service.persist_tasks().await {
        tracing::error!(error = %error, "任务快照落盘失败");
    }
    let service_clone = service.clone();
    tokio::spawn(async move {
        service_clone.run_task(id, control).await;
    });
    Ok(id)
}

pub async fn download(
    _caller: Caller,
    Json(request): Json<DownloadRequest>,
) -> Result<Json<DownloadResponse>, (StatusCode, String)> {
    let service = service();
    service.ensure_cookie().await;
    if !biliup::downloader::shortvideo::douyin::is_aweme_id(&request.aweme_id) {
        return Err((StatusCode::BAD_REQUEST, "作品 ID 格式不正确".to_string()));
    }
    let detail = service
        .douyin
        .fetch_detail(&request.aweme_id)
        .await
        .map_err(|error| (StatusCode::BAD_REQUEST, error))?;
    let quality = select_quality(&detail, request.quality.as_deref().unwrap_or("highest"))
        .map(|choice| choice.view.label.clone())
        .unwrap_or_else(|| "highest".to_string());
    let parts: Vec<String> = request.parts.unwrap_or_else(|| {
        if detail.view.kind == MediaKind::Images {
            vec!["images".to_string()]
        } else {
            vec!["video".to_string()]
        }
    });
    let id = enqueue(service, detail, quality, parts, None, None)
        .await
        .map_err(|error| (StatusCode::BAD_REQUEST, error))?;
    Ok(Json(DownloadResponse { task_id: id }))
}

#[derive(Deserialize)]
pub struct BatchRequest {
    pub links: Vec<String>,
    pub quality: Option<String>,
    pub parts: Option<Vec<String>>,
}

#[derive(Serialize)]
pub struct BatchResponse {
    pub batch_id: u64,
    pub task_ids: Vec<u64>,
    pub errors: Vec<String>,
}

/// 多链接批量下载。主页/合集的自动枚举受抖音风控限制，这里接收用户粘贴的多条作品链接。
pub async fn batch(
    _caller: Caller,
    Json(request): Json<BatchRequest>,
) -> Result<Json<BatchResponse>, (StatusCode, String)> {
    let service = service();
    service.ensure_cookie().await;
    let links: Vec<String> = request
        .links
        .into_iter()
        .map(|link| link.trim().to_string())
        .filter(|link| !link.is_empty())
        .collect();
    if links.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "请提供至少一条链接".to_string()));
    }
    if links.len() > 20 {
        return Err((StatusCode::BAD_REQUEST, "一次最多 20 条链接".to_string()));
    }
    let batch_id = service.next_batch_id.fetch_add(1, Ordering::Relaxed);
    // 批次号随快照持久化，重启后不撞号。
    let persisted_batch = service.next_batch_id.load(Ordering::Relaxed);
    if let Err(error) = service.persist_batch_id(persisted_batch).await {
        tracing::error!(error = %error, "批次号快照落盘失败");
    }
    let batch_title = format!("批量下载 {} 条", links.len());
    let mut task_ids = Vec::new();
    let mut errors = Vec::new();
    for link in links {
        match service.douyin.parse_input(&link).await {
            Ok(detail) => {
                let quality =
                    select_quality(&detail, request.quality.as_deref().unwrap_or("highest"))
                        .map(|choice| choice.view.label.clone())
                        .unwrap_or_else(|| "highest".to_string());
                let parts = request.parts.clone().unwrap_or_else(|| {
                    if detail.view.kind == MediaKind::Images {
                        vec!["images".to_string()]
                    } else {
                        vec!["video".to_string()]
                    }
                });
                match enqueue(
                    service,
                    detail,
                    quality,
                    parts,
                    Some(batch_id),
                    Some(batch_title.clone()),
                )
                .await
                {
                    Ok(id) => task_ids.push(id),
                    Err(error) => errors.push(format!("{link}: {error}")),
                }
            }
            Err(error) => errors.push(format!("{link}: {error}")),
        }
    }
    if task_ids.is_empty() {
        return Err((StatusCode::BAD_REQUEST, errors.join("; ")));
    }
    Ok(Json(BatchResponse {
        batch_id,
        task_ids,
        errors,
    }))
}

/// 任务列表分页 + 稳定排序（updated_at 降序、id 降序作 tie-break）。
pub async fn list_tasks(_caller: Caller, Query(page): Query<Pagination>) -> Json<Vec<Task>> {
    let service = service();
    let tasks = service.tasks.lock().await;
    let mut list: Vec<Task> = tasks.values().cloned().collect();
    list.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    Json(paginate(list, page.page, page.page_size))
}

pub async fn get_task(
    _caller: Caller,
    Path(id): Path<u64>,
) -> Result<Json<Task>, (StatusCode, String)> {
    let service = service();
    service
        .task_snapshot(id)
        .await
        .map(Json)
        .ok_or_else(|| (StatusCode::NOT_FOUND, "任务不存在".to_string()))
}

pub async fn cancel_task(
    _caller: Caller,
    Path(id): Path<u64>,
) -> Result<Json<Task>, (StatusCode, String)> {
    let service = service();
    if let Some(control) = service.cancels.lock().await.get(&id).cloned() {
        control.cancelled.store(true, Ordering::Relaxed);
    }
    {
        let mut tasks = service.tasks.lock().await;
        if let Some(task) = tasks.get_mut(&id) {
            if task.status == "pending" || task.status == "running" {
                task.status = "cancelled".to_string();
                task.updated_at = now_secs();
            }
        }
    }
    if let Err(error) = service.persist_tasks().await {
        tracing::error!(error = %error, "任务快照落盘失败");
    }
    service
        .task_snapshot(id)
        .await
        .map(Json)
        .ok_or_else(|| (StatusCode::NOT_FOUND, "任务不存在".to_string()))
}

pub async fn retry_task(
    _caller: Caller,
    Path(id): Path<u64>,
) -> Result<Json<Task>, (StatusCode, String)> {
    let service = service();
    {
        let mut tasks = service.tasks.lock().await;
        let Some(task) = tasks.get_mut(&id) else {
            return Err((StatusCode::NOT_FOUND, "任务不存在".to_string()));
        };
        if task.status != "failed" && task.status != "cancelled" {
            return Err((
                StatusCode::CONFLICT,
                "只有失败或取消的任务可以重试".to_string(),
            ));
        }
        task.status = "pending".to_string();
        task.error = None;
        task.done = 0;
        task.bytes = 0;
        for item in &mut task.items {
            item.status = "pending".to_string();
            item.bytes = 0;
            item.error = None;
        }
        task.updated_at = now_secs();
    }
    // BUG-49: 不能复用旧 AtomicBool 复位——那会让尚未退出的旧 run_task 继续跑，
    // 与新 run_task 并发写同一文件。标记旧控制 superseded 并换新控制再重跑。
    if let Some(control) = service.cancels.lock().await.get(&id).cloned() {
        control.superseded.store(true, Ordering::Relaxed);
    }
    let control = Arc::new(RunControl::default());
    service.cancels.lock().await.insert(id, control.clone());
    if let Err(error) = service.persist_tasks().await {
        tracing::error!(error = %error, "任务快照落盘失败");
    }
    let service_clone = service.clone();
    tokio::spawn(async move {
        service_clone.run_task(id, control).await;
    });
    service
        .task_snapshot(id)
        .await
        .map(Json)
        .ok_or_else(|| (StatusCode::NOT_FOUND, "任务不存在".to_string()))
}

/// 历史列表分页 + 稳定排序（downloaded_at 降序，其余字段作 tie-break）。
pub async fn history(_caller: Caller, Query(page): Query<Pagination>) -> Json<Vec<HistoryEntry>> {
    let service = service();
    let history = service.history.lock().await;
    let mut list: Vec<HistoryEntry> = history.values().cloned().collect();
    list.sort_by(|a, b| {
        b.downloaded_at
            .cmp(&a.downloaded_at)
            .then_with(|| a.aweme_id.cmp(&b.aweme_id))
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.quality.cmp(&b.quality))
    });
    Json(paginate(list, page.page, page.page_size))
}

/// 前端可观察的持久化健康状态端点。
pub async fn storage_status(_caller: Caller) -> Json<PersistState> {
    let service = service();
    Json(service.persist_state.lock().await.clone())
}

pub async fn cookie_status(_caller: Caller) -> Json<CookieStatus> {
    let service = service();
    let cookie = service.cookie.0.lock().await.clone();
    let (has_ttwid, has_uifid) = if cookie.is_empty() {
        (false, false)
    } else {
        (
            cookie.contains("ttwid="),
            cookie.to_ascii_lowercase().contains("uifid"),
        )
    };
    Json(CookieStatus {
        has_cookie: !cookie.is_empty(),
        has_ttwid,
        has_uifid,
        updated_at: std::fs::metadata(service.data_dir.join("cookie.json"))
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs() as i64),
    })
}

#[derive(Deserialize)]
pub struct CookieRequest {
    pub cookie: String,
}

pub async fn set_cookie(
    _caller: Caller,
    Json(request): Json<CookieRequest>,
) -> Result<Json<CookieStatus>, (StatusCode, String)> {
    let service = service();
    // 长度上限 + 字段白名单；错误信息不含 cookie 原文。
    let cookie =
        validate_cookie(request.cookie.trim()).map_err(|error| (StatusCode::BAD_REQUEST, error))?;
    let payload = serde_json::json!({ "cookie": cookie, "saved_at": now_secs() });
    let cookie_path = service.data_dir.join("cookie.json");
    let payload_text = serde_json::to_string_pretty(&payload)
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    write_atomic_private(&cookie_path, payload_text.as_bytes())
        .await
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    // rename 后再次收紧（防止部分平台 rename 丢失 DACL）。
    if let Err(error) = set_private_file_permissions(&cookie_path) {
        tracing::warn!(error = %error, "收紧 cookie.json 权限失败");
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("收紧 cookie 文件权限失败: {error}"),
        ));
    }
    *service.cookie.0.lock().await = cookie.clone();
    service.douyin.set_cookie(Some(cookie)).await;
    Ok(cookie_status(_caller).await)
}

pub async fn clear_cookie(_caller: Caller) -> Result<Json<CookieStatus>, (StatusCode, String)> {
    let service = service();
    let _ = std::fs::remove_file(service.data_dir.join("cookie.json"));
    *service.cookie.0.lock().await = String::new();
    service.douyin.set_cookie(None).await;
    Ok(cookie_status(_caller).await)
}

#[cfg(test)]
mod bug12_storage_status_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    /// 该路由曾在 bridge_router() 里（鉴权层之外）却强制提取 Caller，导致 500。
    #[tokio::test]
    async fn storage_status_is_not_registered_on_the_unprotected_bridge_router() {
        let response = bridge_router()
            .oneshot(
                Request::builder()
                    .uri("/v1/shortvideo/storage-status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "storage-status 不应再挂在无鉴权的 bridge_router 上"
        );
    }
}
#[cfg(test)]
mod p2_atomic_write_tests {
    use super::*;

    #[test]
    fn temp_paths_are_unique_per_write() {
        let path = std::path::Path::new("data/tasks.json");
        let a = unique_tmp_path(path);
        let b = unique_tmp_path(path);
        assert_ne!(a, b, "并发写必须使用不同临时文件");
        assert_eq!(a.parent(), path.parent(), "临时文件必须与目标同目录");
    }

    #[tokio::test]
    async fn concurrent_writes_leave_only_the_target_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("tasks.json");
        let mut handles = Vec::new();
        for i in 0..32u32 {
            let target = target.clone();
            handles.push(tokio::spawn(async move {
                write_atomic_async(&target, format!("{{\"seq\":{i}}}").as_bytes(), false).await
            }));
        }
        for handle in handles {
            assert!(handle.await.unwrap().is_ok(), "并发落盘不应失败");
        }
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["tasks.json".to_string()], "不应残留 .tmp");
        let text = std::fs::read_to_string(&target).unwrap();
        assert!(text.starts_with("{\"seq\":"), "应保留某次完整写入");
    }
}
#[cfg(test)]
mod p1_02_persist_tests {
    use super::*;

    /// 构造一条 running 任务，两个 item：一个 pending、一个 running、一个 done（终态不变）。
    fn running_task() -> Task {
        serde_json::from_value(serde_json::json!({
            "id": 1, "aweme_id": "a1", "kind": "video", "title": "t",
            "author": "author", "quality": "best", "parts": [],
            "status": "running", "total": 3, "done": 1, "bytes": 0,
            "error": null, "created_at": 1, "updated_at": 1,
            "items": [
                {"seq":0,"kind":"video","label":"l0","file_path":null,"status":"done","bytes":1,"error":null},
                {"seq":1,"kind":"video","label":"l1","file_path":null,"status":"pending","bytes":0,"error":null},
                {"seq":2,"kind":"video","label":"l2","file_path":null,"status":"running","bytes":0,"error":null}
            ]
        })).unwrap()
    }

    #[tokio::test]
    async fn finish_cancelled_persists_task_and_items() {
        let dir = tempfile::tempdir().unwrap();
        let svc = ShortVideoService::with_data_dir(dir.path().to_path_buf());
        {
            let mut tasks = svc.tasks.lock().await;
            tasks.insert(1, running_task());
        }
        svc.finish_cancelled(1).await.unwrap();
        // 内存态：task 与 pending/running item 都转 cancelled，done item 不变
        let t = svc.tasks.lock().await.get(&1).cloned().unwrap();
        assert_eq!(t.status, "cancelled");
        assert_eq!(t.items[0].status, "done", "已完成的 item 不应被取消改写");
        assert_eq!(t.items[1].status, "cancelled");
        assert_eq!(t.items[2].status, "cancelled");
        // 落盘态：tasks.json 真正写入且状态一致
        let text = std::fs::read_to_string(dir.path().join("tasks.json")).unwrap();
        let persisted: Vec<Task> = serde_json::from_str(&text).unwrap();
        let pt = persisted.iter().find(|x| x.id == 1).unwrap();
        assert_eq!(pt.status, "cancelled");
        assert_eq!(pt.items[1].status, "cancelled");
    }

    #[tokio::test]
    async fn fail_task_persists_error_and_item_status() {
        let dir = tempfile::tempdir().unwrap();
        let svc = ShortVideoService::with_data_dir(dir.path().to_path_buf());
        {
            let mut tasks = svc.tasks.lock().await;
            tasks.insert(1, running_task());
        }
        svc.fail_task(1, "网络失败".into()).await.unwrap();
        let t = svc.tasks.lock().await.get(&1).cloned().unwrap();
        assert_eq!(t.status, "failed");
        assert_eq!(t.error.as_deref(), Some("网络失败"));
        assert_eq!(t.items[0].status, "done");
        assert_eq!(t.items[1].status, "failed");
        assert_eq!(t.items[1].error.as_deref(), Some("网络失败"));
        let text = std::fs::read_to_string(dir.path().join("tasks.json")).unwrap();
        let persisted: Vec<Task> = serde_json::from_str(&text).unwrap();
        let pt = persisted.iter().find(|x| x.id == 1).unwrap();
        assert_eq!(pt.status, "failed");
        assert_eq!(pt.error.as_deref(), Some("网络失败"));
    }

    /// BUG-25: 快照以 Vec<Task> 数组写盘，重启必须正确加载，不能静默丢光。
    #[tokio::test]
    async fn tasks_json_array_format_is_loaded_on_startup() {
        let dir = tempfile::tempdir().unwrap();
        let saved = vec![running_task()]; // id=1
        std::fs::write(
            dir.path().join("tasks.json"),
            serde_json::to_string_pretty(&saved).unwrap(),
        )
        .unwrap();
        let svc = ShortVideoService::with_data_dir(dir.path().to_path_buf());
        let loaded = svc.tasks.lock().await;
        assert_eq!(loaded.len(), 1, "数组格式快照必须被加载，不能丢任务");
        assert!(loaded.contains_key(&1));
        drop(loaded);
        assert_eq!(svc.next_id.load(Ordering::Relaxed), 2);
    }

    /// BUG-25: 旧版 Map 格式快照仍可读（向后兼容）。
    #[tokio::test]
    async fn tasks_json_map_format_is_still_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let mut map = std::collections::HashMap::new();
        map.insert(7u64, running_task());
        std::fs::write(
            dir.path().join("tasks.json"),
            serde_json::to_string_pretty(&map).unwrap(),
        )
        .unwrap();
        let svc = ShortVideoService::with_data_dir(dir.path().to_path_buf());
        assert!(svc.tasks.lock().await.contains_key(&7));
    }

    /// BUG-49: superseded 的旧控制让旧 run_task 退出，新控制不受影响。
    #[test]
    fn run_control_superseded_stops_old_task() {
        let old = Arc::new(RunControl::default());
        let captured = old.clone();
        old.superseded.store(true, Ordering::Relaxed);
        let fresh = Arc::new(RunControl::default());
        assert!(
            captured.is_stopped(),
            "旧 run_task 必须感知 superseded 退出"
        );
        assert!(!fresh.is_stopped(), "新 run_task 应继续");
    }

    #[test]
    fn shortvideo_redirect_policy_enforces_https_allowlist_and_hop_limit() {
        for allowed in [
            "https://www.iesdouyin.com/share/video/1",
            "https://www.douyin.com/video/1",
            "https://v11-weba.douyinvod.com/a.mp4",
        ] {
            let url = reqwest::Url::parse(allowed).unwrap();
            for hops in 1..=5 {
                assert!(
                    shortvideo_redirect_allowed(hops, &url).is_ok(),
                    "{allowed} 第 {hops} 跳应放行"
                );
            }
            assert!(
                shortvideo_redirect_allowed(6, &url).is_err(),
                "{allowed} 第 6 跳应被上限拦截"
            );
        }

        for blocked in [
            "http://www.douyin.com/video/1",
            "https://evil.example/x",
            "http://169.254.169.254/latest/meta-data",
            "https://127.0.0.1/a",
        ] {
            let url = reqwest::Url::parse(blocked).unwrap();
            assert!(
                shortvideo_redirect_allowed(1, &url).is_err(),
                "非白名单目标未被拦截: {blocked}"
            );
        }
    }

    #[tokio::test]
    async fn shortvideo_client_blocks_302_redirect_to_loopback() {
        use axum::{Router, response::Redirect, routing::get};
        use std::sync::atomic::AtomicUsize;

        let secret_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = secret_hits.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let redirect_target = format!("http://{addr}/secret");
        let app = Router::new()
            .route(
                "/hop",
                get(move || {
                    let target = redirect_target.clone();
                    async move { Redirect::temporary(&target) }
                }),
            )
            .route(
                "/secret",
                get(move || {
                    let hits = hits_clone.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        "secret"
                    }
                }),
            );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let result = build_shortvideo_client()
            .get(format!("http://{addr}/hop"))
            .send()
            .await;
        assert!(result.is_err(), "302 跳往回环地址必须被重定向策略拦截");
        assert_eq!(
            secret_hits.load(Ordering::SeqCst),
            0,
            "拦截后不得请求重定向目标 /secret"
        );
        server.abort();
    }
}
