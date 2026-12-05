//! 直播转播：把直播流用 FFmpeg 转推到其它平台的 RTMP 地址。
//!
//! 目标地址由对方平台的开播工具生成（视频号助手 / 抖音直播伴侣 / 快手直播伴侣），
//! 形如 `rtmp://host/app/streamkey`；本模块只做「拉流 → 转发」，不碰平台登录、
//! 不修改画面。转播内容仅限本人或已获得授权的内容。
//!
//! v2 的能力：
//! - 两种源模式：`follow_recording` 跟着录制作业走（沿用 v1 语义），`standalone`
//!   自己调平台插件解析直链，不依赖录制是否在跑。
//! - 一条任务多个推流地址：**每个目标一个 FFmpeg 进程**，各自拉源、各自重连。
//! - 两种视频处理：`copy` 直传，`transcode` 转 H.264 + AAC（分辨率 / 码率 / 帧率可配）。
//! - 两种音频处理：`inherit` 沿用源音轨，`silent` 用 anullsrc 补静音（音频必须重编码）。
//! - 实时统计：解析 `-progress pipe:1` 得到已推时长、累计字节、码率、丢帧、倍速。
//! - 失败退避：1s → 2s → 4s → 8s → 16s → 30s 封顶；`copy` 模式秒退且日志命中
//!   「源流不兼容」关键字时自动降级成 `transcode + silent` 重试一次。
//!
//! 任务配置存 `data/relay/tasks.json`（旧格式的 `target` 字段会自动迁移成 `targets` 数组），
//! 运行状态只在内存里。日志按目标分文件存 `data/relay/{id}-{index}.log`，写入前脱敏。

use crate::server::common::download::LiveSource;
use crate::server::core::download_manager::DownloadManager;
use crate::server::core::live::live_request;
use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::server::infrastructure::context::{Worker, WorkerStatus};
use crate::server::infrastructure::repositories::get_all_streamer;
use crate::server::workbench::recorder::now_ms;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use biliup::downloader::live::LiveStatus;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path as FsPath, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{Mutex, Notify, mpsc};
use tokio::task::JoinHandle;
use tokio::time::{Duration, sleep, timeout};
use tracing::info;

/// 巡检间隔：录制状态与直链都是内存里的值，轮询本身不产生平台请求。
const TICK_INTERVAL: Duration = Duration::from_secs(3);
/// 日志文件超过这个大小就截断重写，避免无限增长。
const LOG_MAX_BYTES: u64 = 1024 * 1024;
/// 日志接口返回的尾部字节数上限。
const LOG_VIEW_BYTES: usize = 64 * 1024;
/// 判定失败原因时读取的日志尾部字节数。
const LOG_TAIL_BYTES: usize = 8 * 1024;
/// 杀掉进程后最多等多久回收，超时强制 abort，避免 gate 被僵死 FFmpeg 卡住。
const KILL_TIMEOUT: Duration = Duration::from_secs(5);
/// 单条任务最多几个启用目标，避免一条任务吃满进程数。
const MAX_TARGETS_PER_TASK: usize = 8;
/// 全局同时存活的 FFmpeg 进程上限。
const MAX_ACTIVE_PROCESSES: usize = 16;
/// 独立解析直链的缓存时长（平台接口有频控，离线结果也要缓存）。
const SOURCE_CACHE_MS: i64 = 15_000;
/// 进程存活超过这个时间算推流成功，退避计数清零。
const STABLE_UPTIME_MS: i64 = 10_000;
/// 进程启动后多久内退出还可能触发降级重试。
const FALLBACK_WINDOW_MS: i64 = 5_000;
/// 降级重试的时间窗：1 小时。
const FALLBACK_WINDOW_HOUR_MS: i64 = 60 * 60 * 1000;
/// 每个时间窗内最多降级 2 次，而不是“每个目标一生一次”。
const FALLBACK_PER_HOUR: usize = 2;
/// 命中这些关键字说明源流与 `copy` 不兼容（无音轨 / 编码不支持），需要降级重试。
const FALLBACK_MARKERS: [&str; 3] = [
    "does not contain any stream",
    "Could not find tag for codec",
    "Error while opening encoder",
];
/// 转码参数的合法区间，防止极端值撑爆 FFmpeg 参数或产生溢出。
const MIN_HEIGHT: u32 = 144;
const MAX_HEIGHT: u32 = 4320;
const MIN_BITRATE: u32 = 100;
const MAX_BITRATE: u32 = 50_000;
const MIN_FPS: u32 = 5;
const MAX_FPS: u32 = 120;

/// 一个目标的运行态键：`(任务 id, 目标序号)`。
type TargetKey = (i64, usize);

fn default_true() -> bool {
    true
}

fn default_height() -> u32 {
    1080
}

fn default_bitrate() -> u32 {
    4000
}

fn default_fps() -> u32 {
    30
}

// ---------------------------------------------------------------- 模型层

/// 源模式：直链从哪来。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SourceMode {
    /// 跟随录制作业：录制在跑就用录制那条直链。
    #[default]
    FollowRecording,
    /// 独立解析：转播自己找平台插件取直链，不依赖录制。
    Standalone,
}

/// 视频处理方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum VideoMode {
    /// 直传，不重编码。
    #[default]
    Copy,
    /// 转 H.264 + AAC。
    Transcode,
}

/// 音频处理方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AudioMode {
    /// 沿用源音轨。
    #[default]
    Inherit,
    /// 补一条静音轨（音频必须重编码）。
    Silent,
}

/// 转码参数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscodeOptions {
    #[serde(default = "default_height")]
    pub height: u32,
    #[serde(default = "default_bitrate")]
    pub bitrate_kbps: u32,
    #[serde(default = "default_fps")]
    pub fps: u32,
}

impl Default for TranscodeOptions {
    fn default() -> Self {
        Self {
            height: default_height(),
            bitrate_kbps: default_bitrate(),
            fps: default_fps(),
        }
    }
}

/// 一个推流目标。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayTarget {
    /// 完整的推流地址（含推流密钥），只存在服务端。
    #[serde(default)]
    pub url: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// 一条转播任务，原样持久化。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayTask {
    pub id: i64,
    #[serde(default)]
    pub name: String,
    /// 源直播间：必须是已添加的直播间。
    pub streamer_id: i64,
    /// 推流目标列表，至少一个。
    #[serde(default)]
    pub targets: Vec<RelayTarget>,
    #[serde(default)]
    pub source_mode: SourceMode,
    #[serde(default)]
    pub video_mode: VideoMode,
    #[serde(default)]
    pub audio_mode: AudioMode,
    #[serde(default)]
    pub transcode: TranscodeOptions,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub created_at: i64,
}

/// 实时统计，来自 `-progress pipe:1`。
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct RelayStats {
    /// 已推时长（毫秒）。
    pub uptime_ms: i64,
    /// 累计输出字节。
    pub bytes: u64,
    /// 实时码率（kbit/s）。
    pub kbps: f64,
    /// 丢帧数。
    pub drop_frames: u64,
    /// 处理倍速。
    pub speed: f64,
}

/// 单个目标的视图：只给脱敏地址。
#[derive(Debug, Serialize)]
pub struct RelayTargetView {
    pub index: usize,
    /// 脱敏后的推流地址。
    pub host: String,
    pub enabled: bool,
    /// disabled / waiting / relaying / retrying / error
    pub state: &'static str,
    pub message: Option<String>,
    pub since: Option<i64>,
    pub stats: RelayStats,
}

/// 返回给前端的任务视图。
#[derive(Debug, Serialize)]
pub struct RelayView {
    pub id: i64,
    pub name: String,
    pub streamer_id: i64,
    pub streamer_name: String,
    pub enabled: bool,
    pub source_mode: SourceMode,
    pub video_mode: VideoMode,
    pub audio_mode: AudioMode,
    pub transcode: TranscodeOptions,
    /// 聚合状态：disabled / waiting / relaying / retrying / error
    pub state: &'static str,
    pub message: Option<String>,
    pub since: Option<i64>,
    /// 旧字段保留：取第一个目标的脱敏地址。
    pub target_host: String,
    /// 任务级统计：各目标统计的汇总。
    pub stats: RelayStats,
    pub targets: Vec<RelayTargetView>,
    pub created_at: i64,
}

// ---------------------------------------------------------------- 持久化与迁移

/// 读取任务文件并把旧格式（单个 `target` 字符串）迁移成 `targets` 数组。
///
/// 返回值第二项表示是否发生过迁移：迁移过的文件会被立刻写回新格式。
fn load_tasks(text: &str) -> (Vec<RelayTask>, bool) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return (Vec::new(), false);
    };
    let Some(items) = value.as_array() else {
        return (Vec::new(), false);
    };
    let mut migrated = false;
    let tasks = items
        .iter()
        .filter_map(|item| {
            let (task, changed) = migrate_task(item);
            migrated |= changed;
            task
        })
        .collect();
    (tasks, migrated)
}

/// 单条任务的迁移：没有 `targets` 但有旧的 `target` 字段时补一个目标。
fn migrate_task(item: &serde_json::Value) -> (Option<RelayTask>, bool) {
    let Some(object) = item.as_object() else {
        return (None, false);
    };
    let has_targets = object
        .get("targets")
        .and_then(|value| value.as_array())
        .is_some_and(|items| !items.is_empty());
    if has_targets {
        return (serde_json::from_value(item.clone()).ok(), false);
    }
    let Some(url) = object
        .get("target")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|url| !url.is_empty())
    else {
        return (serde_json::from_value(item.clone()).ok(), false);
    };
    let mut migrated = object.clone();
    migrated.insert(
        "targets".to_string(),
        serde_json::json!([{ "url": url, "enabled": true }]),
    );
    (
        serde_json::from_value(serde_json::Value::Object(migrated)).ok(),
        true,
    )
}

/// 写任务文件（BUG-48: 唯一临时文件 + 0o600 + sync_all + 原子 rename）。
fn persist_tasks(dir: &FsPath, tasks: &[RelayTask]) -> std::io::Result<()> {
    use std::io::Write;
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = dir.join("tasks.json");
    let text = serde_json::to_string_pretty(tasks).unwrap_or_else(|_| "[]".into());
    // 唯一临时名避免并发/残留冲突；明文 RTMP 推流密钥以 0o600 落盘；
    // sync_all 确保断电不丢；rename 成功后才替换正式文件。
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = dir.join(format!(
        "tasks.json.{}.{}.{}.tmp",
        std::process::id(),
        stamp,
        seq
    ));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    let result = (|| -> std::io::Result<()> {
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, &path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

// ---------------------------------------------------------------- 运行层

/// 单个目标的运行状态（只在内存里）。
#[derive(Debug, Clone)]
struct Runtime {
    state: &'static str,
    message: Option<String>,
    since: Option<i64>,
    /// 下次允许重建进程的时间戳。
    retry_at: i64,
    /// 连续失败次数，用于退避。
    failures: u32,
    /// 是否已经用过「copy → transcode + silent」降级。
    fallback_used: bool,
    /// 最近降级发生的时间，按 1 小时窗口裁剪。
    fallback_times: VecDeque<i64>,
}

impl Default for Runtime {
    fn default() -> Self {
        Self {
            state: "disabled",
            message: None,
            since: None,
            retry_at: 0,
            failures: 0,
            fallback_used: false,
            fallback_times: VecDeque::new(),
        }
    }
}

/// 子进程退出时记录的结果。
#[derive(Debug, Clone, Copy)]
struct ExitInfo {
    success: bool,
}

/// 源解析结果。在 [`RelayService::sync_gate`] 之外算好，gate 内只做内存与进程操作，
/// 免得 `standalone` 的慢平台接口把 create/update/delete 一起堵住。
#[derive(Debug, Clone)]
enum SourceResolution {
    /// 任务停用。
    Disabled,
    /// 源直播间不存在。
    MissingRoom(String),
    /// 解析直链出错。
    Error(String),
    /// 未开播。
    Waiting,
    /// 拿到可用直链。
    Ready(LiveSource),
}

/// 一个目标的 FFmpeg 进程。
///
/// 子进程由退出监视任务持有并 `await` 它退出；这里只留一个 kill 通道，
/// 免得「谁拥有 Child」在几处代码里打架。
struct Slot {
    /// 通知退出监视任务杀掉子进程。
    kill_tx: mpsc::UnboundedSender<()>,
    source_url: String,
    target_url: String,
    started_at: i64,
    stderr_task: JoinHandle<()>,
    progress_task: JoinHandle<()>,
    /// 退出监视任务：等子进程结束并回收它。
    exit_task: Option<JoinHandle<()>>,
    /// 实时统计，解析 `-progress` 的任务写入。
    stats: Arc<Mutex<RelayStats>>,
    /// 子进程退出结果。
    exit: Arc<std::sync::Mutex<Option<ExitInfo>>>,
}

impl Slot {
    /// 子进程是否已经退出（退出监视任务会把结果写进来）。
    fn exited(&self) -> Option<ExitInfo> {
        *lock_unpoisoned(&self.exit)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        // 兜底：槽位被丢弃时（并发停任务撞上巡检）也要把子进程收掉，不能留下野进程。
        let _ = self.kill_tx.send(());
        self.stderr_task.abort();
        self.progress_task.abort();
    }
}

fn lock_unpoisoned<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

pub struct RelayService {
    /// 串行化「巡检 / 重启 / 改配置 / 删任务」这些会动进程的操作。
    /// 锁顺序固定：gate → tasks → slots → runtimes → sources。
    sync_gate: Mutex<()>,
    tasks: Mutex<Vec<RelayTask>>,
    runtimes: Mutex<HashMap<TargetKey, Runtime>>,
    slots: Mutex<HashMap<TargetKey, Slot>>,
    /// `standalone` 模式解析出来的直链缓存（任务 id → 取值时间、直链或离线）。
    sources: Mutex<HashMap<i64, (i64, Option<LiveSource>)>>,
    /// FFmpeg stderr 里抓到的目标端错误，转成运行状态里的提示。
    error_tx: mpsc::UnboundedSender<(TargetKey, String)>,
    error_rx: Mutex<mpsc::UnboundedReceiver<(TargetKey, String)>>,
    managers: Arc<DownloadManager>,
    dir: PathBuf,
    next_id: AtomicI64,
    /// 进程退出后立刻唤醒巡检，不必等满一个巡检周期。
    wakeup: Arc<Notify>,
}

impl RelayService {
    pub fn new(managers: Arc<DownloadManager>) -> Self {
        let dir = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join("data")
            .join("relay");
        let _ = std::fs::create_dir_all(&dir);
        let raw = std::fs::read_to_string(dir.join("tasks.json")).unwrap_or_default();
        let (tasks, migrated) = load_tasks(&raw);
        if migrated {
            // 旧格式只落一次新格式，之后读写都按新格式来。
            let _ = persist_tasks(&dir, &tasks);
        }
        let next_id = tasks.iter().map(|task| task.id).max().unwrap_or(0) + 1;
        let (error_tx, error_rx) = mpsc::unbounded_channel();
        Self {
            sync_gate: Mutex::new(()),
            tasks: Mutex::new(tasks),
            runtimes: Mutex::new(HashMap::new()),
            slots: Mutex::new(HashMap::new()),
            sources: Mutex::new(HashMap::new()),
            error_tx,
            error_rx: Mutex::new(error_rx),
            managers,
            dir,
            next_id: AtomicI64::new(next_id),
            wakeup: Arc::new(Notify::new()),
        }
    }

    /// 后台巡检：每 [`TICK_INTERVAL`] 对齐一次源状态与转播进程。
    pub fn spawn(self: &Arc<Self>) {
        let service = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                service.tick().await;
                let delay = service.next_wake_delay().await;
                tokio::select! {
                    _ = sleep(delay) => {}
                    _ = service.wakeup.notified() => {}
                }
            }
        });
    }

    /// 服务退出时把所有转播进程停掉。
    pub async fn shutdown(&self) {
        let _gate = self.sync_gate.lock().await;
        let removed: Vec<Slot> = {
            let mut slots = self.slots.lock().await;
            slots.drain().map(|(_, slot)| slot).collect()
        };
        for slot in removed {
            kill_slot(slot).await;
        }
    }

    /// 距离下一次需要动作还有多久：退避到期的时间点与巡检周期取小的那个。
    async fn next_wake_delay(&self) -> Duration {
        let now = now_ms();
        let runtimes = self.runtimes.lock().await;
        let soonest = runtimes
            .values()
            .filter(|runtime| runtime.retry_at > now)
            .map(|runtime| runtime.retry_at - now)
            .min();
        match soonest {
            Some(wait) => {
                Duration::from_millis((wait.max(50) as u64).min(TICK_INTERVAL.as_millis() as u64))
            }
            None => TICK_INTERVAL,
        }
    }

    async fn tick(&self) {
        self.drain_target_errors().await;
        let tasks = self.tasks.lock().await.clone();
        // 源解析在 gate 之外：standalone 的 check_stream 是网络请求，慢了不能堵住管理操作。
        let mut resolved: HashMap<i64, SourceResolution> = HashMap::new();
        for task in &tasks {
            resolved.insert(task.id, self.resolve_source(task).await);
        }
        // 同步各目标时全程持 gate：restart / update / delete 不会与巡检交叉操作同一批进程。
        let _gate = self.sync_gate.lock().await;
        // gate 内重读配置：解析期间若任务被删/改，不能用旧快照启动孤儿进程。
        let current = self.tasks.lock().await.clone();
        for task in &current {
            let resolution = resolved
                .remove(&task.id)
                .unwrap_or(SourceResolution::Waiting);
            self.sync_task(task, &resolution).await;
        }
    }

    /// 解析一条任务的源；网络请求只发生在这里，调用方必须没有持有 `sync_gate`。
    async fn resolve_source(&self, task: &RelayTask) -> SourceResolution {
        if !task.enabled {
            return SourceResolution::Disabled;
        }
        let Some(worker) = self.managers.get_room_by_id(task.streamer_id).await else {
            return SourceResolution::MissingRoom("源直播间不存在或已删除".into());
        };
        let source = match task.source_mode {
            SourceMode::FollowRecording => {
                // 只读内存状态，不算网络请求，留在 gate 外也无害。
                let status = worker.downloader_status.read().unwrap();
                match &*status {
                    WorkerStatus::Working(inner) => Some(inner.live_source()),
                    _ => None,
                }
            }
            SourceMode::Standalone => match self.resolve_standalone(task, &worker).await {
                Ok(source) => source,
                Err(message) => return SourceResolution::Error(mask_secrets(&message)),
            },
        };
        match source.filter(|source| !source.url.trim().is_empty()) {
            Some(source) => SourceResolution::Ready(source),
            None => SourceResolution::Waiting,
        }
    }

    /// 把 FFmpeg stderr 里抓到的目标端错误写进对应目标的运行状态。
    async fn drain_target_errors(&self) {
        let mut messages = Vec::new();
        {
            let mut receiver = self.error_rx.lock().await;
            while let Ok((key, message)) = receiver.try_recv() {
                messages.push((key, message));
            }
        }
        if messages.is_empty() {
            return;
        }
        let mut runtimes = self.runtimes.lock().await;
        for (key, message) in messages {
            let runtime = runtimes.entry(key).or_default();
            runtime.message = Some(mask_secrets(&message));
        }
    }

    /// 对齐一条任务：只做内存与进程操作，源已在 gate 之外解析好。
    async fn sync_task(&self, task: &RelayTask, resolution: &SourceResolution) {
        // 目标数减少后，多余的槽位与运行态要一并清掉，不能留下孤儿进程。
        self.prune_targets(task.id, task.targets.len()).await;
        let source = match resolution {
            SourceResolution::Disabled => {
                self.stop(task.id).await;
                self.set_task_states(task.id, task.targets.len(), "disabled", None)
                    .await;
                return;
            }
            SourceResolution::MissingRoom(message) | SourceResolution::Error(message) => {
                self.stop(task.id).await;
                self.set_task_states(task.id, task.targets.len(), "error", Some(message.clone()))
                    .await;
                return;
            }
            SourceResolution::Waiting => {
                self.stop(task.id).await;
                self.set_task_states(
                    task.id,
                    task.targets.len(),
                    "waiting",
                    Some("等待源直播间开播".into()),
                )
                .await;
                return;
            }
            SourceResolution::Ready(source) => source,
        };
        for (index, target) in task.targets.iter().enumerate() {
            if !target.enabled || target.url.trim().is_empty() {
                self.stop_target(task.id, index).await;
                self.set_state_with_message((task.id, index), "disabled", None, None)
                    .await;
                continue;
            }
            self.sync_target(task, index, target, source).await;
        }
    }

    /// 单个目标的进程状态机：沿用原来的「退出 / 换链 / 稳定」三段逻辑。
    async fn sync_target(
        &self,
        task: &RelayTask,
        index: usize,
        target: &RelayTarget,
        source: &LiveSource,
    ) {
        let key = (task.id, index);
        // 取出当前进程（不持锁 await，避免与其它路径互相等待）。
        let slot = {
            let mut slots = self.slots.lock().await;
            slots.remove(&key)
        };
        let Some(slot) = slot else {
            if self.in_backoff(key).await {
                return;
            }
            self.start_process(task, index, target, source).await;
            return;
        };
        if let Some(info) = slot.exited() {
            self.handle_exit(task, index, target, slot, source, &info)
                .await;
            return;
        }
        if slot.source_url != source.url || slot.target_url != target.url {
            // 平台换了直链，或目标地址被改：跟着换
            kill_slot(slot).await;
            self.start_process(task, index, target, source).await;
            return;
        }
        let started_at = slot.started_at;
        if now_ms() - started_at >= STABLE_UPTIME_MS {
            // 推流满 10 秒：算成功，退避计数清零，旧的失败提示也撤掉。
            let mut runtimes = self.runtimes.lock().await;
            if let Some(runtime) = runtimes.get_mut(&key) {
                runtime.failures = 0;
                runtime.message = None;
            }
        }
        {
            let mut slots = self.slots.lock().await;
            slots.insert(key, slot);
        }
        self.set_state(key, "relaying", Some(started_at)).await;
    }

    /// `standalone` 模式自己解析直链，结果缓存 15 秒；离线结果也缓存，避免每 3s 打平台 API。
    async fn resolve_standalone(
        &self,
        task: &RelayTask,
        worker: &Arc<Worker>,
    ) -> Result<Option<LiveSource>, String> {
        let now = now_ms();
        if let Some((at, cached)) = self.sources.lock().await.get(&task.id)
            && now - at < SOURCE_CACHE_MS
        {
            return Ok(cached.clone());
        }
        let room_url = worker.get_streamer().url.clone();
        let Some(plugin) = self.managers.plugin_for(&room_url).await else {
            return Err("找不到该直播间的平台插件".into());
        };
        match plugin.check_stream(live_request(worker.as_ref())).await {
            Ok(LiveStatus::Live { stream }) => {
                let source = LiveSource::from_stream(&stream);
                self.sources
                    .lock()
                    .await
                    .insert(task.id, (now, Some(source.clone())));
                Ok(Some(source))
            }
            Ok(LiveStatus::Offline) => {
                self.sources.lock().await.insert(task.id, (now, None));
                Ok(None)
            }
            Err(error) => Err(error.to_string()),
        }
    }

    /// 子进程退出后的处理：正常退出进等待态，异常退出按降级时间窗/退避重建。
    async fn handle_exit(
        &self,
        task: &RelayTask,
        index: usize,
        target: &RelayTarget,
        slot: Slot,
        source: &LiveSource,
        info: &ExitInfo,
    ) {
        let key = (task.id, index);
        let tail = tail_file(&self.log_path(task.id, index), LOG_TAIL_BYTES);
        let line = last_line(&tail);
        let uptime = now_ms() - slot.started_at;
        let now = now_ms();
        if info.success {
            // exit 0 = 源流结束/用户取消：不累加失败、不设退避、不空转重连。
            let mut runtimes = self.runtimes.lock().await;
            if let Some(runtime) = runtimes.get_mut(&key) {
                runtime.failures = 0;
                runtime.retry_at = 0;
            }
            drop(runtimes);
            kill_slot(slot).await;
            self.set_state_with_message(
                key,
                "waiting",
                Some("推流进程已正常结束，等待源直播恢复".into()),
                None,
            )
            .await;
            info!(id = task.id, index, "转播进程正常退出，不进入退避");
            return;
        }
        let fallback_used = {
            let mut runtimes = self.runtimes.lock().await;
            let runtime = runtimes.entry(key).or_default();
            prune_fallback_times(&mut runtime.fallback_times, now);
            let usable = task.video_mode == VideoMode::Copy
                && !runtime.fallback_used
                && uptime < FALLBACK_WINDOW_MS
                && is_fallback_marker(&tail)
                && fallback_allowed(&runtime.fallback_times, now);
            if usable {
                runtime.fallback_used = true;
                runtime.fallback_times.push_back(now);
                runtime.failures = 0;
                runtime.retry_at = 0;
            }
            usable
        };
        kill_slot(slot).await;
        if fallback_used {
            let count = {
                let runtimes = self.runtimes.lock().await;
                runtimes
                    .get(&key)
                    .map(|runtime| runtime.fallback_times.len())
                    .unwrap_or(1)
            };
            let message = format!(
                "源流与直传不兼容，已改用转码+静音重试（本小时 {count}/{FALLBACK_PER_HOUR} 次）：{line}"
            );
            self.set_state_with_message(key, "retrying", Some(mask_secrets(&message)), None)
                .await;
            self.start_process(task, index, target, source).await;
            return;
        }
        let delay = {
            let mut runtimes = self.runtimes.lock().await;
            let runtime = runtimes.entry(key).or_default();
            let (delay, next) = exit_backoff(runtime.failures, false);
            runtime.failures = next;
            runtime.retry_at = now + delay;
            delay
        };
        let message = if line.is_empty() {
            Some("转播进程已退出".to_string())
        } else {
            Some(format!("转播进程已退出：{line}"))
        };
        self.set_state_with_message(key, "retrying", message.map(|m| mask_secrets(&m)), None)
            .await;
        info!(
            id = task.id,
            index,
            delay_ms = delay,
            "转播进程退出，等待退避后重建"
        );
    }

    /// 起一个 FFmpeg 进程：单目标单输出。
    async fn start_process(
        &self,
        task: &RelayTask,
        index: usize,
        target: &RelayTarget,
        source: &LiveSource,
    ) {
        let key = (task.id, index);
        // 全局进程上限：先锁 slots 再锁 runtimes，保持 gate → tasks → slots → runtimes 的顺序。
        // 到上限只记 error，不动 failures / retry_at，下一轮巡检自然会再试。
        {
            let slots = self.slots.lock().await;
            if at_process_limit(slots.len()) {
                drop(slots);
                self.set_state_with_message(key, "error", Some(process_limit_message()), None)
                    .await;
                return;
            }
        }
        let (video_mode, audio_mode) = {
            let mut runtimes = self.runtimes.lock().await;
            let runtime = runtimes.entry(key).or_default();
            prune_fallback_times(&mut runtime.fallback_times, now_ms());
            // 上一小时窗口已经过去：允许重新尝试 copy，但仍受每小时两次上限约束。
            if runtime.fallback_times.is_empty() {
                runtime.fallback_used = false;
            }
            if runtime.fallback_used {
                (VideoMode::Transcode, AudioMode::Silent)
            } else {
                (task.video_mode, task.audio_mode)
            }
        };
        let log_path = self.log_path(task.id, index);
        let (log, mut written, mut pending) = match std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&log_path)
        {
            Ok(mut log) => {
                // spawn 时先轮转一次；截断失败也留着 pending，交给 stderr 任务下一行重试。
                let mut written = log.metadata().map(|meta| meta.len()).unwrap_or(0);
                let mut pending = false;
                rotate_log_if_needed(&mut log, &mut written, &mut pending);
                if let Err(error) = log.seek(SeekFrom::End(0)) {
                    self.set_state_with_message(
                        key,
                        "error",
                        Some(format!("定位转播日志失败：{error}")),
                        None,
                    )
                    .await;
                    return;
                }
                (log, written, pending)
            }
            Err(error) => {
                self.set_state_with_message(
                    key,
                    "error",
                    Some(format!("打开转播日志失败：{error}")),
                    None,
                )
                .await;
                return;
            }
        };
        let args = build_ffmpeg_args(source, video_mode, audio_mode, &task.transcode, target);
        let mut command = crate::tools::low_priority_ffmpeg_command();
        command
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                self.set_state_with_message(
                    key,
                    "error",
                    Some(format!("启动 FFmpeg 失败：{error}")),
                    None,
                )
                .await;
                return;
            }
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let started_at = now_ms();
        let stats = Arc::new(Mutex::new(RelayStats::default()));
        let exit = Arc::new(std::sync::Mutex::new(None::<ExitInfo>));

        let stderr_task = {
            let error_tx = self.error_tx.clone();
            tokio::spawn(async move {
                let Some(stderr) = stderr else { return };
                let mut lines = BufReader::new(stderr).lines();
                let mut log = log;
                while let Ok(Some(line)) = lines.next_line().await {
                    // 日志与上行消息都必须先脱敏，推流密钥不能落到磁盘或前端。
                    let masked = mask_secrets(&line);
                    // 累计字节；超限时截断重写，失败保留 pending 下一行继续试。
                    rotate_log_if_needed(&mut log, &mut written, &mut pending);
                    if writeln!(log, "{masked}").is_ok() {
                        written = written.saturating_add(masked.len() as u64 + 1);
                    }
                    let _ = log.flush();
                    if is_target_error_line(&masked) {
                        let message = truncate_chars(&masked, 200);
                        let _ = error_tx.send((key, message));
                    }
                }
            })
        };

        let progress_task = {
            let stats = Arc::clone(&stats);
            tokio::spawn(async move {
                let Some(stdout) = stdout else { return };
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let mut guard = stats.lock().await;
                    parse_progress_line(&line, &mut guard);
                }
            })
        };

        let (kill_tx, mut kill_rx) = mpsc::unbounded_channel::<()>();
        let exit_task = {
            let exit = Arc::clone(&exit);
            let stats = Arc::clone(&stats);
            let wakeup = Arc::clone(&self.wakeup);
            tokio::spawn(async move {
                let mut child = child;
                let status = tokio::select! {
                    status = child.wait() => status.ok(),
                    _ = kill_rx.recv() => {
                        let _ = child.start_kill();
                        child.wait().await.ok()
                    }
                };
                // wait 返回 Err 也必须写 ExitInfo，否则槽位永远判不出退出、卡在 relaying。
                let success = status.map(|status| status.success());
                *lock_unpoisoned(&exit) = Some(exit_info_from_wait(success));
                {
                    let mut guard = stats.lock().await;
                    *guard = RelayStats::default();
                }
                wakeup.notify_one();
            })
        };

        let slot = Slot {
            kill_tx,
            source_url: source.url.clone(),
            target_url: target.url.clone(),
            started_at,
            stderr_task,
            progress_task,
            exit_task: Some(exit_task),
            stats,
            exit,
        };
        {
            let mut slots = self.slots.lock().await;
            slots.insert(key, slot);
        }
        info!(
            id = task.id,
            index,
            host = %mask_target(&target.url),
            video = ?video_mode,
            audio = ?audio_mode,
            "开始转播"
        );
        self.set_state(key, "relaying", Some(started_at)).await;
    }

    async fn in_backoff(&self, key: TargetKey) -> bool {
        let runtimes = self.runtimes.lock().await;
        runtimes
            .get(&key)
            .is_some_and(|runtime| runtime.retry_at > now_ms())
    }

    async fn set_state(&self, key: TargetKey, state: &'static str, since: Option<i64>) {
        let mut runtimes = self.runtimes.lock().await;
        let runtime = runtimes.entry(key).or_default();
        runtime.state = state;
        runtime.since = since;
    }

    async fn set_state_with_message(
        &self,
        key: TargetKey,
        state: &'static str,
        message: Option<String>,
        since: Option<i64>,
    ) {
        let mut runtimes = self.runtimes.lock().await;
        let runtime = runtimes.entry(key).or_default();
        runtime.state = state;
        runtime.message = message.map(|text| mask_secrets(&text));
        runtime.since = since;
    }

    /// 给一条任务的所有目标写同一个状态（源不可用 / 任务停用）。
    async fn set_task_states(
        &self,
        id: i64,
        len: usize,
        state: &'static str,
        message: Option<String>,
    ) {
        let mut runtimes = self.runtimes.lock().await;
        for index in 0..len {
            let runtime = runtimes.entry((id, index)).or_default();
            runtime.state = state;
            runtime.message = message.as_ref().map(|text| mask_secrets(text));
            runtime.since = None;
        }
    }

    /// 停掉某个任务的所有目标进程。
    async fn stop(&self, id: i64) {
        let removed: Vec<Slot> = {
            let mut slots = self.slots.lock().await;
            let keys: Vec<TargetKey> = slots.keys().filter(|key| key.0 == id).copied().collect();
            keys.into_iter()
                .filter_map(|key| slots.remove(&key))
                .collect()
        };
        for slot in removed {
            kill_slot(slot).await;
        }
    }

    /// 停掉单个目标的进程。
    async fn stop_target(&self, id: i64, index: usize) {
        let slot = {
            let mut slots = self.slots.lock().await;
            slots.remove(&(id, index))
        };
        if let Some(slot) = slot {
            kill_slot(slot).await;
        }
    }

    /// 目标数减少后清掉越界的进程与运行态。
    async fn prune_targets(&self, id: i64, len: usize) {
        let removed: Vec<Slot> = {
            let mut slots = self.slots.lock().await;
            let keys: Vec<TargetKey> = slots
                .keys()
                .filter(|key| key.0 == id && key.1 >= len)
                .copied()
                .collect();
            keys.into_iter()
                .filter_map(|key| slots.remove(&key))
                .collect()
        };
        for slot in removed {
            kill_slot(slot).await;
        }
        let mut runtimes = self.runtimes.lock().await;
        runtimes.retain(|key, _| key.0 != id || key.1 < len);
    }

    /// 改配置 / 重启后撤掉降级标记与退避，让新参数立刻生效。
    async fn reset_fallback(&self, id: i64) {
        let mut runtimes = self.runtimes.lock().await;
        for (key, runtime) in runtimes.iter_mut() {
            if key.0 != id {
                continue;
            }
            runtime.fallback_used = false;
            runtime.fallback_times.clear();
            runtime.retry_at = 0;
            runtime.failures = 0;
        }
    }

    fn log_path(&self, id: i64, index: usize) -> PathBuf {
        self.dir.join(format!("{id}-{index}.log"))
    }

    /// 读取日志尾部；传 target 时只读该目标，越界返回空文本，否则按目标拼接。输出再次脱敏。
    async fn log_tail(&self, id: i64, target: Option<usize>, target_count: usize) -> String {
        let Some(indices) = log_target_indices(target, target_count) else {
            return String::new();
        };
        let per_file = (LOG_VIEW_BYTES / indices.len().max(1)).max(1024);
        let mut parts: Vec<String> = Vec::new();
        for index in indices {
            let text = tail_file(&self.log_path(id, index), per_file);
            if text.is_empty() {
                continue;
            }
            if target_count > 1 {
                parts.push(format!("=== 目标 {index} ===\n{text}"));
            } else {
                parts.push(text);
            }
        }
        if parts.is_empty() && target.is_none() {
            // 兼容第一轮单个日志文件的历史数据；指定目标时不回退，避免串到别的日志。
            let legacy = tail_file(&self.dir.join(format!("{id}.log")), LOG_VIEW_BYTES);
            if !legacy.is_empty() {
                parts.push(legacy);
            }
        }
        truncate_chars(&mask_secrets(&parts.join("\n")), LOG_VIEW_BYTES)
    }

    /// 立刻杀掉并重建某个任务的所有目标进程。
    pub async fn restart(&self, id: i64) -> Result<(), String> {
        let task = self
            .tasks
            .lock()
            .await
            .iter()
            .find(|task| task.id == id)
            .cloned()
            .ok_or("转播任务不存在")?;
        // 源解析放在 gate 之外，慢平台接口不阻塞其它管理请求。
        let resolution = self.resolve_source(&task).await;
        let _gate = self.sync_gate.lock().await;
        // gate 内确认任务还在：解析期间被删掉就别再启进程。
        let Some(task) = self
            .tasks
            .lock()
            .await
            .iter()
            .find(|item| item.id == id)
            .cloned()
        else {
            return Err("转播任务不存在".into());
        };
        self.stop(id).await;
        self.reset_fallback(id).await;
        self.sync_task(&task, &resolution).await;
        self.wakeup.notify_one();
        Ok(())
    }

    pub async fn list(&self) -> Vec<RelayTask> {
        self.tasks.lock().await.clone()
    }

    pub async fn exists(&self, id: i64) -> bool {
        self.tasks.lock().await.iter().any(|task| task.id == id)
    }

    pub async fn get(&self, id: i64) -> Option<RelayTask> {
        self.tasks
            .lock()
            .await
            .iter()
            .find(|task| task.id == id)
            .cloned()
    }

    /// 新建任务。
    pub async fn create(&self, spec: RelaySpec) -> Result<RelayTask, String> {
        validate_target_count(&spec.targets)?;
        let _gate = self.sync_gate.lock().await;
        let mut task = RelayTask {
            id: 0,
            name: spec.name,
            streamer_id: spec.streamer_id,
            targets: spec.targets,
            source_mode: spec.source_mode,
            video_mode: spec.video_mode,
            audio_mode: spec.audio_mode,
            transcode: spec.transcode,
            enabled: spec.enabled,
            created_at: 0,
        };
        if task.name.trim().is_empty() {
            task.name = "转播任务".into();
        }
        {
            let tasks = self.tasks.lock().await;
            let used: HashSet<String> = tasks
                .iter()
                .filter(|other| other.streamer_id == task.streamer_id)
                .flat_map(|other| other.targets.iter().map(|target| target.url.clone()))
                .collect();
            if let Some(duplicated) = task
                .targets
                .iter()
                .find(|target| used.contains(&target.url))
            {
                return Err(format!(
                    "这个直播间已经有相同推流地址的转播任务：{}",
                    mask_target(&duplicated.url)
                ));
            }
        }
        task.id = self.next_id.fetch_add(1, Ordering::Relaxed);
        task.created_at = now_ms();
        self.tasks.lock().await.push(task.clone());
        if let Err(error) = self.save().await {
            return Err(format!("保存转播任务失败：{error}"));
        }
        Ok(task)
    }

    /// 更新任务；推流相关字段变了就重启全部目标进程，让新配置生效。
    pub async fn update(&self, id: i64, spec: RelaySpec) -> Result<RelayTask, String> {
        validate_target_count(&spec.targets)?;
        let _gate = self.sync_gate.lock().await;
        // BUG-47/48: 先在锁内算出新任务与新的任务列表（含跨任务去重），
        // 磁盘原子落盘成功后再提交内存，避免落盘失败留下「内存已改、磁盘未改」的分叉。
        let (task, new_tasks, changed) = {
            let tasks = self.tasks.lock().await;
            let Some(current) = tasks.iter().find(|task| task.id == id) else {
                return Err("转播任务不存在".into());
            };
            let before = current.clone();
            let mut updated = before.clone();
            updated.name = if spec.name.trim().is_empty() {
                "转播任务".into()
            } else {
                spec.name.trim().to_string()
            };
            updated.streamer_id = spec.streamer_id;
            updated.targets = spec.targets;
            updated.source_mode = spec.source_mode;
            updated.video_mode = spec.video_mode;
            updated.audio_mode = spec.audio_mode;
            updated.transcode = spec.transcode;
            updated.enabled = spec.enabled;
            // BUG-47: 跨任务重复目标校验（排除自身），与 create 保持一致。
            let used: HashSet<String> = tasks
                .iter()
                .filter(|other| other.id != id && other.streamer_id == updated.streamer_id)
                .flat_map(|other| other.targets.iter().map(|target| target.url.clone()))
                .collect();
            if let Some(duplicated) = updated
                .targets
                .iter()
                .find(|target| used.contains(&target.url))
            {
                return Err(format!(
                    "这个直播间已经有相同推流地址的转播任务：{}",
                    mask_target(&duplicated.url)
                ));
            }
            let changed = before.targets != updated.targets
                || before.streamer_id != updated.streamer_id // BUG-47: 源主播变更也要重建
                || before.source_mode != updated.source_mode
                || before.video_mode != updated.video_mode
                || before.audio_mode != updated.audio_mode
                || before.transcode != updated.transcode;
            let mut new_tasks = tasks.clone();
            if let Some(slot) = new_tasks.iter_mut().find(|task| task.id == id) {
                *slot = updated.clone();
            }
            (updated, new_tasks, changed)
        };
        // BUG-48: 先原子落盘，成功后再提交到内存。
        if let Err(error) = persist_tasks(&self.dir, &new_tasks) {
            return Err(format!("保存转播任务失败：{error}"));
        }
        {
            let mut tasks = self.tasks.lock().await;
            if let Some(slot) = tasks.iter_mut().find(|task| task.id == id) {
                *slot = task.clone();
            }
        }
        if !task.enabled {
            self.stop(id).await;
            self.reset_fallback(id).await;
            self.set_task_states(id, task.targets.len(), "disabled", None)
                .await;
        } else if changed {
            // BUG-47: 源/配置变更时清掉旧直链缓存并唤醒巡检，避免继续推旧流。
            self.sources.lock().await.remove(&id);
            self.stop(id).await;
            self.reset_fallback(id).await;
            self.wakeup.notify_one();
        }
        Ok(task)
    }

    pub async fn delete(&self, id: i64) -> Result<(), String> {
        let _gate = self.sync_gate.lock().await;
        {
            let mut tasks = self.tasks.lock().await;
            if !tasks.iter().any(|task| task.id == id) {
                return Err("转播任务不存在".into());
            }
            tasks.retain(|task| task.id != id);
        }
        self.stop(id).await;
        {
            let mut runtimes = self.runtimes.lock().await;
            runtimes.retain(|key, _| key.0 != id);
        }
        {
            let mut sources = self.sources.lock().await;
            sources.remove(&id);
        }
        self.save()
            .await
            .map_err(|error| format!("保存转播任务失败：{error}"))
    }

    async fn save(&self) -> std::io::Result<()> {
        let tasks = self.tasks.lock().await.clone();
        persist_tasks(&self.dir, &tasks)
    }

    /// 任务视图列表。
    pub async fn views(&self, pool: &ConnectionPool) -> Vec<RelayView> {
        let tasks = self.tasks.lock().await.clone();
        let names: HashMap<i64, String> = get_all_streamer(pool)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|streamer| (streamer.id, streamer.remark))
            .collect();
        let snapshots = self.slot_snapshots().await;
        let runtimes = self.runtimes.lock().await.clone();
        tasks
            .into_iter()
            .map(|task| build_view(task, &names, &runtimes, &snapshots))
            .collect()
    }

    /// 单个任务的视图。
    pub async fn view(&self, id: i64, pool: &ConnectionPool) -> Option<RelayView> {
        self.views(pool)
            .await
            .into_iter()
            .find(|view| view.id == id)
    }

    /// 取每个目标的进程快照（启动时刻与统计），供视图拼装。
    async fn slot_snapshots(&self) -> HashMap<TargetKey, (i64, RelayStats)> {
        let mut handles: HashMap<TargetKey, (i64, Arc<Mutex<RelayStats>>)> = HashMap::new();
        {
            let slots = self.slots.lock().await;
            for (key, slot) in slots.iter() {
                handles.insert(*key, (slot.started_at, Arc::clone(&slot.stats)));
            }
        }
        let mut snapshots = HashMap::new();
        for (key, (started_at, stats)) in handles {
            let stats = *stats.lock().await;
            snapshots.insert(key, (started_at, stats));
        }
        snapshots
    }
}

/// 等退出监视任务回收；超时则 abort，返回是否发生超时。
async fn await_exit(handle: &mut JoinHandle<()>, limit: Duration) -> bool {
    if timeout(limit, &mut *handle).await.is_err() {
        handle.abort();
        let _ = handle.await;
        true
    } else {
        false
    }
}

/// 日志查询的目标序号；越界返回 `None`（调用方给空文本，不回退读全部）。
fn log_target_indices(target: Option<usize>, count: usize) -> Option<Vec<usize>> {
    match target {
        Some(index) if index >= count => None,
        Some(index) => Some(vec![index]),
        None => Some((0..count).collect()),
    }
}

/// `child.wait()` 的 Err 也映射成一次失败退出，不能让槽位卡在 relaying。
fn exit_info_from_wait(success: Option<bool>) -> ExitInfo {
    ExitInfo {
        success: success.unwrap_or(false),
    }
}

/// 杀掉进程并收掉相关任务；回收最多等 [`KILL_TIMEOUT`]，超时强制 abort。
async fn kill_slot(mut slot: Slot) {
    // 通知退出监视任务去杀子进程；它会 await 子进程结束，不会留下僵尸。
    let _ = slot.kill_tx.send(());
    slot.stderr_task.abort();
    slot.progress_task.abort();
    if let Some(mut exit_task) = slot.exit_task.take() {
        // Child 被 exit_task 持有，超时 abort 后随任务 drop；
        // Command::kill_on_drop(true) 保证 drop 时立刻 start_kill，不留下野进程。
        await_exit(&mut exit_task, KILL_TIMEOUT).await;
    }
}

/// 裁剪掉一小时窗口之外的降级记录。
fn prune_fallback_times(times: &mut VecDeque<i64>, now: i64) {
    while let Some(front) = times.front() {
        if now - *front >= FALLBACK_WINDOW_HOUR_MS {
            times.pop_front();
        } else {
            break;
        }
    }
}

/// 当前小时内是否还允许降级（最多两次）。
fn fallback_allowed(times: &VecDeque<i64>, now: i64) -> bool {
    let mut copy = times.clone();
    prune_fallback_times(&mut copy, now);
    copy.len() < FALLBACK_PER_HOUR
}

/// 正常退出不累加失败、不进入退避；异常退出才按连续失败数计算。
fn exit_backoff(failures: u32, success: bool) -> (i64, u32) {
    if success {
        (0, failures)
    } else {
        (backoff_delay_ms(failures), failures.saturating_add(1))
    }
}

/// 失败后的退避时长：1s → 2s → 4s → 8s → 16s → 30s 封顶。
fn backoff_delay_ms(failures: u32) -> i64 {
    let step = failures.min(5);
    (1i64 << step).min(30) * 1000
}

/// 日志里是否出现「源流与直传不兼容」的关键字。
fn is_fallback_marker(tail: &str) -> bool {
    FALLBACK_MARKERS.iter().any(|marker| tail.contains(marker))
}

/// stderr 行是否是目标端错误（大小写无关地含 rtmp / rtmps 地址且带 error / failed）。
fn is_target_error_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    if !lower.contains("rtmp://") && !lower.contains("rtmps://") {
        return false;
    }
    lower.contains("error") || lower.contains("failed")
}

/// 截断到指定字符数。
fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// 单任务目标数校验：超限返回给前端的 400 文案。
fn validate_target_count(targets: &[RelayTarget]) -> Result<(), String> {
    if targets.len() > MAX_TARGETS_PER_TASK {
        return Err(format!(
            "单条转播任务最多 {MAX_TARGETS_PER_TASK} 个推流目标，当前 {} 个",
            targets.len()
        ));
    }
    Ok(())
}

/// 全局存活进程是否已到上限。
fn at_process_limit(active: usize) -> bool {
    active >= MAX_ACTIVE_PROCESSES
}

/// 达到进程上限时给该目标的提示。
fn process_limit_message() -> String {
    format!("并发转播进程已达上限（{MAX_ACTIVE_PROCESSES}），稍后自动重试")
}

/// 运行期日志轮转：累计字节超过上限就截断重写（Windows 下删文件会因句柄占用失败）。
/// 截断失败时保留 `pending`，下一次调用继续尝试；不吞错、不放弃。
fn rotate_log_if_needed(log: &mut std::fs::File, written: &mut u64, pending: &mut bool) {
    if !*pending && *written < LOG_MAX_BYTES {
        return;
    }
    if log
        .set_len(0)
        .and_then(|()| log.seek(SeekFrom::Start(0)).map(|_| ()))
        .is_ok()
    {
        *written = 0;
        *pending = false;
    } else {
        // Windows 句柄占用会让截断失败：保持 pending，下一行再试。
        *pending = true;
    }
}

/// 聚合任务状态：任一目标在推就是 relaying，其次 error / retrying / waiting。
fn aggregate_state(states: &[&str]) -> &'static str {
    if states.contains(&"relaying") {
        "relaying"
    } else if states.contains(&"error") {
        "error"
    } else if states.contains(&"retrying") {
        "retrying"
    } else if states.contains(&"waiting") {
        "waiting"
    } else {
        "disabled"
    }
}

/// 汇总任务级统计：时长取 relaying 最大值，字节/码率/丢帧求和，
/// 倍速取 relaying 目标中的最小正值（没有正值时为 0）。
fn aggregate_task_stats(items: &[(&'static str, RelayStats)]) -> RelayStats {
    let mut total = RelayStats::default();
    let mut min_speed: Option<f64> = None;
    for (state, stats) in items {
        total.bytes = total.bytes.saturating_add(stats.bytes);
        total.kbps += stats.kbps;
        total.drop_frames = total.drop_frames.saturating_add(stats.drop_frames);
        if *state == "relaying" {
            total.uptime_ms = total.uptime_ms.max(stats.uptime_ms);
            if stats.speed > 0.0 {
                min_speed = Some(min_speed.map_or(stats.speed, |value| value.min(stats.speed)));
            }
        }
    }
    total.speed = min_speed.unwrap_or(0.0);
    total
}

/// 拼装任务视图：每个目标各取自己的运行态与统计，任务级字段按规则汇总。
fn build_view(
    task: RelayTask,
    names: &HashMap<i64, String>,
    runtimes: &HashMap<TargetKey, Runtime>,
    snapshots: &HashMap<TargetKey, (i64, RelayStats)>,
) -> RelayView {
    let targets: Vec<RelayTargetView> = task
        .targets
        .iter()
        .enumerate()
        .map(|(index, target)| {
            let key = (task.id, index);
            let runtime = runtimes.get(&key).cloned().unwrap_or_default();
            let (started_at, stats) = snapshots
                .get(&key)
                .copied()
                .unwrap_or((0, RelayStats::default()));
            if !target.enabled || !task.enabled {
                return RelayTargetView {
                    index,
                    host: mask_target(&target.url),
                    enabled: target.enabled,
                    state: "disabled",
                    message: None,
                    since: None,
                    stats: RelayStats::default(),
                };
            }
            RelayTargetView {
                index,
                host: mask_target(&target.url),
                enabled: true,
                state: if runtime.state.is_empty() {
                    "disabled"
                } else {
                    runtime.state
                },
                message: runtime.message.clone(),
                since: runtime.since.or(if started_at > 0 {
                    Some(started_at)
                } else {
                    None
                }),
                stats,
            }
        })
        .collect();
    let states: Vec<&str> = targets.iter().map(|target| target.state).collect();
    let state = aggregate_state(&states);
    let message = targets.iter().find_map(|target| {
        target
            .message
            .as_ref()
            .filter(|text| !text.is_empty())
            .cloned()
    });
    let since = targets
        .iter()
        .enumerate()
        .filter(|(_, target)| target.state == "relaying")
        .filter_map(|(index, _)| snapshots.get(&(task.id, index)).map(|(at, _)| *at))
        .min();
    let stats = aggregate_task_stats(
        &targets
            .iter()
            .map(|target| (target.state, target.stats))
            .collect::<Vec<_>>(),
    );
    let target_host = task
        .targets
        .first()
        .map(|target| mask_target(&target.url))
        .unwrap_or_default();
    RelayView {
        streamer_name: names
            .get(&task.streamer_id)
            .cloned()
            .unwrap_or_else(|| "（直播间不存在）".into()),
        id: task.id,
        name: task.name,
        streamer_id: task.streamer_id,
        enabled: task.enabled,
        source_mode: task.source_mode,
        video_mode: task.video_mode,
        audio_mode: task.audio_mode,
        transcode: task.transcode,
        state,
        message,
        since,
        target_host,
        stats,
        targets,
        created_at: task.created_at,
    }
}

// ---------------------------------------------------------------- FFmpeg 命令

/// 拼出 FFmpeg 参数：单目标单输出。
///
/// 输出选项只作用于紧随其后的那个输出，多输出时 `-c copy` / `-map` 不会带到第 2 路，
/// 所以每个目标必须单独起一个进程。
fn build_ffmpeg_args(
    source: &LiveSource,
    video_mode: VideoMode,
    audio_mode: AudioMode,
    transcode: &TranscodeOptions,
    target: &RelayTarget,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-nostdin".into(),
        "-loglevel".into(),
        "warning".into(),
        "-nostats".into(),
        "-progress".into(),
        "pipe:1".into(),
    ];
    if !source.headers.is_empty() {
        // 部分平台（抖音、虎牙）少了 Referer 会直接 403。
        // BUG-26: 头名/值含 CR/LF/NUL 时丢弃，防 -headers 参数注入。
        let mut pairs: Vec<String> = source
            .headers
            .iter()
            .filter(|(name, value)| {
                !name.chars().any(|c| matches!(c, '\r' | '\n' | '\0'))
                    && !value.chars().any(|c| matches!(c, '\r' | '\n' | '\0'))
            })
            .map(|(name, value)| format!("{name}: {value}"))
            .collect();
        pairs.sort();
        if !pairs.is_empty() {
            args.push("-headers".into());
            args.push(format!("{}\r\n", pairs.join("\r\n")));
        }
    }
    for part in [
        "-rw_timeout",
        "15000000",
        "-reconnect",
        "1",
        "-reconnect_streamed",
        "1",
        "-reconnect_delay_max",
        "5",
    ] {
        args.push(part.into());
    }
    args.push("-i".into());
    args.push(source.url.clone());

    match video_mode {
        VideoMode::Copy => match audio_mode {
            AudioMode::Inherit => {
                args.extend(["-map", "0:v:0?", "-map", "0:a:0?", "-c", "copy"].map(String::from));
            }
            AudioMode::Silent => {
                args.extend(
                    [
                        "-f",
                        "lavfi",
                        "-i",
                        "anullsrc=channel_layout=stereo:sample_rate=44100",
                        "-map",
                        "0:v:0",
                        "-map",
                        "1:a:0",
                        "-c:v",
                        "copy",
                        "-c:a",
                        "aac",
                        "-b:a",
                        "128k",
                        "-ar",
                        "44100",
                        "-ac",
                        "2",
                    ]
                    .map(String::from),
                );
            }
        },
        VideoMode::Transcode => {
            if audio_mode == AudioMode::Silent {
                args.extend(
                    [
                        "-f",
                        "lavfi",
                        "-i",
                        "anullsrc=channel_layout=stereo:sample_rate=44100",
                    ]
                    .map(String::from),
                );
            }
            args.extend(["-map", "0:v:0"].map(String::from));
            if audio_mode == AudioMode::Silent {
                args.extend(["-map", "1:a:0"].map(String::from));
            } else {
                args.extend(["-map", "0:a:0?"].map(String::from));
            }
            let height = transcode.height.clamp(MIN_HEIGHT, MAX_HEIGHT);
            let bitrate = transcode.bitrate_kbps.clamp(MIN_BITRATE, MAX_BITRATE);
            let fps = transcode.fps.clamp(MIN_FPS, MAX_FPS);
            args.extend(
                [
                    "-c:v",
                    "libx264",
                    "-preset",
                    "veryfast",
                    "-tune",
                    "zerolatency",
                    "-profile:v",
                    "main",
                    "-pix_fmt",
                    "yuv420p",
                ]
                .map(String::from),
            );
            args.push("-g".into());
            args.push(fps.saturating_mul(2).to_string());
            args.push("-r".into());
            args.push(fps.to_string());
            args.push("-vf".into());
            // 取配置高度与源高度的较小值：低分辨率源不被放大（放大只会变糊）。
            args.push(format!("scale=-2:min({height}\\,ih)"));
            args.push("-b:v".into());
            args.push(format!("{bitrate}k"));
            args.push("-maxrate".into());
            args.push(format!("{}k", bitrate.saturating_mul(6) / 5));
            args.push("-bufsize".into());
            args.push(format!("{}k", bitrate.saturating_mul(2)));
            args.extend(
                ["-c:a", "aac", "-b:a", "128k", "-ar", "44100", "-ac", "2"].map(String::from),
            );
        }
    }

    args.extend(["-f", "flv", "-flvflags", "no_duration_filesize"].map(String::from));
    args.push(target.url.clone());
    args
}

// ---------------------------------------------------------------- 统计解析

/// 解析一行 `-progress` 的 key=value。
fn parse_progress_line(line: &str, stats: &mut RelayStats) {
    let Some((key, value)) = line.split_once('=') else {
        return;
    };
    let key = key.trim();
    let value = value.trim();
    match key {
        "out_time_us" => {
            if let Ok(micros) = value.parse::<i64>() {
                stats.uptime_ms = micros / 1000;
            }
        }
        "out_time" => {
            if let Some(millis) = parse_out_time(value) {
                stats.uptime_ms = millis;
            }
        }
        "total_size" => {
            if let Ok(bytes) = value.parse::<u64>() {
                stats.bytes = bytes;
            }
        }
        "bitrate" => {
            if let Some(kbps) = parse_bitrate(value) {
                stats.kbps = kbps;
            }
        }
        "drop_frames" => {
            if let Ok(frames) = value.parse::<u64>() {
                stats.drop_frames = frames;
            }
        }
        "speed" => {
            if let Some(speed) = value.strip_suffix('x')
                && let Ok(speed) = speed.trim().parse::<f64>()
            {
                stats.speed = speed;
            }
        }
        _ => {}
    }
}

/// `HH:MM:SS.ffffff` 形式的已推时长。
fn parse_out_time(value: &str) -> Option<i64> {
    let mut parts = value.split(':');
    let hours: i64 = parts.next()?.trim().parse().ok()?;
    let minutes: i64 = parts.next()?.trim().parse().ok()?;
    let seconds: f64 = parts.next()?.trim().parse().ok()?;
    Some((hours * 3600 + minutes * 60) * 1000 + (seconds * 1000.0) as i64)
}

/// `311.7kbits/s` 这类码率换算成 kbit/s。
fn parse_bitrate(value: &str) -> Option<f64> {
    let value = value.trim();
    let rest = value.strip_suffix("bits/s")?.trim();
    let (number, scale) = match rest.chars().last() {
        Some('k') | Some('K') => (&rest[..rest.len() - 1], 1_000.0),
        Some('M') => (&rest[..rest.len() - 1], 1_000_000.0),
        Some('G') => (&rest[..rest.len() - 1], 1_000_000_000.0),
        _ => (rest, 1.0),
    };
    let number: f64 = number.trim().parse().ok()?;
    Some(number * scale / 1000.0)
}

// ---------------------------------------------------------------- 通用工具

fn is_rtmp_target(target: &str) -> bool {
    // BUG-26: 拒绝空白/控制字符（librtmp 选项注入面），并严校 host。
    if target.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let lower = target.to_ascii_lowercase();
    let rest = if let Some(r) = lower.strip_prefix("rtmp://") {
        r
    } else if let Some(r) = lower.strip_prefix("rtmps://") {
        r
    } else {
        return false;
    };
    // authority 到第一个 / 或 ? 为止；去 user:pass@ 认证段。
    let authority = rest.split(['/', '?']).next().unwrap_or("");
    let hostport = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    // 拆 host / port，IPv6 方括号单独处理，避免 [::1] 被误当普通 host 跳过校验。
    let host = if hostport.starts_with('[') {
        let Some(end) = hostport.find(']') else {
            return false;
        };
        &hostport[1..end]
    } else {
        hostport
            .rsplit_once(':')
            .map(|(h, _)| h)
            .unwrap_or(hostport)
    };
    if host.is_empty() {
        return false;
    }
    // 字面量 IP：拒绝私网/回环/链路本地/保留段（复用与音源同一份公网判定）。
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        if !crate::server::workbench::editor::public_http::public(ip) {
            return false;
        }
    }
    true
}

/// 常见的 RTMP app 名：单段路径命中这些就原样保留，不当密钥。
const COMMON_APP_NAMES: [&str; 5] = ["live", "live-bvc", "live2", "app", "stream"];

/// 单段路径是否像推流密钥。
fn looks_like_secret(segment: &str) -> bool {
    if segment.is_empty() {
        return false;
    }
    let lower = segment.to_ascii_lowercase();
    if COMMON_APP_NAMES.contains(&lower.as_str()) {
        return false;
    }
    let has_digit = segment.bytes().any(|byte| byte.is_ascii_digit());
    let has_upper = segment.bytes().any(|byte| byte.is_ascii_uppercase());
    let no_separator = !segment.contains('-') && !segment.contains('_');
    segment.contains('=')
        || segment.len() >= 20
        || (segment.len() >= 16 && has_digit)
        // 大写/数字混合且无分隔的紧凑串，是平台推流码的典型形态。
        || ((has_upper || has_digit) && no_separator)
}

/// 界面上展示的地址：拆 `scheme://host/path?query`，只保留 host 与 app，
/// 密钥段、query（常含 `key=`）一律隐藏。任何含 `SECRET` / `KEY` 的输入都不外泄。
fn mask_target(target: &str) -> String {
    let Some((scheme, rest)) = target.split_once("://") else {
        return target.to_string();
    };
    // BUG-26: 只在 authority（第一个 / 或 ? 之前）内剥 user:pass@ 认证段。
    // 不能在整串上切 @，否则 key/streamname 里的 @（如 ?key=ab@cd）会被误当认证段切走。
    let split_pos = rest.find(['/', '?']).unwrap_or(rest.len());
    let (auth_part, tail) = rest.split_at(split_pos);
    let host_part = auth_part
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(auth_part);
    let rebuilt = format!("{host_part}{tail}");
    let (path_part, query) = match rebuilt.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (rebuilt.as_str(), None),
    };
    let Some((host, path)) = path_part.split_once('/') else {
        // 只有 host：无 query 就原样，带 query 就把 query 藏掉。
        return if query.is_some() {
            format!("{scheme}://{path_part}?(已隐藏)")
        } else {
            format!("{scheme}://{path_part}")
        };
    };
    let segments: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    if segments.is_empty() {
        return if query.is_some() {
            format!("{scheme}://{host}/?(已隐藏)")
        } else {
            format!("{scheme}://{host}/")
        };
    }
    let app = if looks_like_secret(segments[0]) {
        "(已隐藏)".to_string()
    } else {
        segments[0].to_string()
    };
    if segments.len() >= 2 {
        // app/key 或更深路径：第二段起全是密钥，整段丢弃。
        return format!("{scheme}://{host}/{app}/(已隐藏)");
    }
    if query.is_some() {
        // `live?key=SECRET`、`live-bvc/?streamname=x&key=SECRET` 这类 B 站地址。
        return format!("{scheme}://{host}/{app}?(已隐藏)");
    }
    if looks_like_secret(segments[0]) {
        return format!("{scheme}://{host}/(已隐藏)");
    }
    format!("{scheme}://{host}/{app}")
}

/// URL 片段在哪结束。刻意不把 `: .` 当分隔符：端口冒号若被切断，
/// 后半段 `:1935/app/KEY` 会绕过脱敏直接落盘。逗号是分隔符（同行两个地址）。
/// 非 ASCII 字节算分隔符，避免把日志里的中文一起吞掉。
fn is_url_delimiter(byte: u8) -> bool {
    !byte.is_ascii()
        || byte.is_ascii_whitespace()
        || matches!(
            byte,
            b'\'' | b'"' | b'(' | b')' | b'[' | b']' | b'{' | b'}' | b'<' | b'>' | b','
        )
}

/// 把一行里每个 `rtmp://…` / `rtmps://…` 片段按 `mask_target` 规则隐藏密钥段。
fn mask_secrets(line: &str) -> String {
    let lower = line.to_ascii_lowercase();
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut cursor = 0usize;
    while cursor < line.len() {
        // 两个 scheme 分别找，取更靠前的一个（rtmps:// 不含 rtmp:// 子串）。
        let found = lower[cursor..]
            .find("rtmp://")
            .map(|pos| (cursor + pos, 7))
            .into_iter()
            .chain(
                lower[cursor..]
                    .find("rtmps://")
                    .map(|pos| (cursor + pos, 8)),
            )
            .min_by_key(|(pos, _)| *pos);
        let Some((start, _scheme_len)) = found else {
            break;
        };
        out.push_str(&line[cursor..start]);
        let mut end = start;
        while end < line.len() && !is_url_delimiter(bytes[end]) {
            end += 1;
        }
        // 分隔符都是单字节 ASCII，end 天然落在字符边界；仍兜一层防越界切片。
        while end < line.len() && !line.is_char_boundary(end) {
            end += 1;
        }
        out.push_str(&mask_target(&line[start..end]));
        cursor = end;
    }
    out.push_str(&line[cursor..]);
    out
}

/// 读文件尾部。
fn tail_file(path: &FsPath, max_bytes: usize) -> String {
    let Ok(bytes) = std::fs::read(path) else {
        return String::new();
    };
    let start = bytes.len().saturating_sub(max_bytes);
    let slice = &bytes[start..];
    let text = String::from_utf8_lossy(slice);
    // 从中间切出来的可能是半个多字节字符，用替代字符顶上。
    text.trim_start_matches('\u{FFFD}').to_string()
}

fn last_line(text: &str) -> String {
    text.lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_string()
}

// ---------------------------------------------------------------- HTTP 接口

/// 新建 / 更新用的参数。
#[derive(Debug, Clone)]
pub struct RelaySpec {
    pub name: String,
    pub streamer_id: i64,
    pub targets: Vec<RelayTarget>,
    pub source_mode: SourceMode,
    pub video_mode: VideoMode,
    pub audio_mode: AudioMode,
    pub transcode: TranscodeOptions,
    pub enabled: bool,
}

#[derive(Debug, Deserialize)]
pub struct RelayTargetInput {
    #[serde(default)]
    pub url: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 编辑时前端带回的原目标序号；空地址据此找到要保留的密钥。
    #[serde(default)]
    pub index: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct RelayInput {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub streamer_id: i64,
    #[serde(default)]
    pub targets: Vec<RelayTargetInput>,
    /// 兼容旧前端：只有一个推流地址时用它。
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub source_mode: SourceMode,
    #[serde(default)]
    pub video_mode: VideoMode,
    #[serde(default)]
    pub audio_mode: AudioMode,
    #[serde(default)]
    pub transcode: TranscodeOptions,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl RelayInput {
    /// 归一化成内部结构；`existing` 给了的时候，空地址表示保留原地址。
    fn to_spec(&self, existing: Option<&RelayTask>) -> Result<RelaySpec, String> {
        let targets = normalize_targets(&self.targets, &self.target, existing)?;
        Ok(RelaySpec {
            name: self.name.trim().to_string(),
            streamer_id: self.streamer_id,
            targets,
            source_mode: self.source_mode,
            video_mode: self.video_mode,
            audio_mode: self.audio_mode,
            transcode: self.transcode.clone(),
            enabled: self.enabled,
        })
    }
}

/// 目标列表归一化：校验协议、去重、补齐「空地址保留原值」。
fn normalize_targets(
    inputs: &[RelayTargetInput],
    legacy: &str,
    existing: Option<&RelayTask>,
) -> Result<Vec<RelayTarget>, String> {
    let mut candidates: Vec<(String, bool)> = Vec::new();
    if inputs.is_empty() {
        let legacy = legacy.trim();
        if !legacy.is_empty() {
            candidates.push((legacy.to_string(), true));
        }
    } else {
        for (position, input) in inputs.iter().enumerate() {
            let url = input.url.trim();
            if url.is_empty() {
                // 编辑时前端不回显密钥：空地址表示沿用原来的。
                // 先按前端带回的原序号定位，删掉中间行时不会取错地址；位置只作兜底。
                let kept = existing
                    .and_then(|task| {
                        input
                            .index
                            .and_then(|index| task.targets.get(index))
                            .or_else(|| task.targets.get(position))
                    })
                    .map(|target| target.url.clone())
                    .unwrap_or_default();
                if kept.trim().is_empty() {
                    return Err("推流地址不能为空".into());
                }
                candidates.push((kept, input.enabled));
            } else {
                candidates.push((url.to_string(), input.enabled));
            }
        }
    }
    let mut targets: Vec<RelayTarget> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (url, enabled) in candidates {
        if !is_rtmp_target(&url) {
            return Err("推流地址需以 rtmp:// 或 rtmps:// 开头".into());
        }
        if !seen.insert(url.clone()) {
            continue;
        }
        targets.push(RelayTarget { url, enabled });
    }
    if targets.is_empty() {
        return Err("至少要配置一个推流地址".into());
    }
    validate_target_count(&targets)?;
    Ok(targets)
}

#[derive(Debug, Deserialize)]
pub struct RelayLogQuery {
    /// 目标序号；不传时按目标拼接全部日志。
    #[serde(default)]
    pub target: Option<usize>,
}

fn bad_request(message: impl Into<String>) -> Response {
    (StatusCode::BAD_REQUEST, message.into()).into_response()
}

fn not_found(message: impl Into<String>) -> Response {
    (StatusCode::NOT_FOUND, message.into()).into_response()
}

/// `GET /v1/relay`
pub async fn list_relays(
    State(services): State<crate::server::infrastructure::service_register::ServiceRegister>,
) -> Response {
    Json(services.relay.views(&services.pool).await).into_response()
}

/// `POST /v1/relay`
pub async fn create_relay(
    State(services): State<crate::server::infrastructure::service_register::ServiceRegister>,
    Json(input): Json<RelayInput>,
) -> Response {
    if input.streamer_id <= 0 {
        return bad_request("请选择源直播间");
    }
    let spec = match input.to_spec(None) {
        Ok(spec) => spec,
        Err(message) => return bad_request(message),
    };
    let task = match services.relay.create(spec).await {
        Ok(task) => task,
        Err(message) => return bad_request(message),
    };
    match services.relay.view(task.id, &services.pool).await {
        Some(view) => Json(view).into_response(),
        None => not_found("转播任务不存在"),
    }
}

/// `PUT /v1/relay/{id}`
pub async fn update_relay(
    State(services): State<crate::server::infrastructure::service_register::ServiceRegister>,
    Path(id): Path<i64>,
    Json(input): Json<RelayInput>,
) -> Response {
    if input.streamer_id <= 0 {
        return bad_request("请选择源直播间");
    }
    let Some(existing) = services.relay.get(id).await else {
        return not_found("转播任务不存在");
    };
    let spec = match input.to_spec(Some(&existing)) {
        Ok(spec) => spec,
        Err(message) => return bad_request(message),
    };
    if let Err(message) = services.relay.update(id, spec).await {
        return bad_request(message);
    }
    match services.relay.view(id, &services.pool).await {
        Some(view) => Json(view).into_response(),
        None => not_found("转播任务不存在"),
    }
}

/// `DELETE /v1/relay/{id}`
pub async fn delete_relay(
    State(services): State<crate::server::infrastructure::service_register::ServiceRegister>,
    Path(id): Path<i64>,
) -> Response {
    if !services.relay.exists(id).await {
        return not_found("转播任务不存在");
    }
    if let Err(message) = services.relay.delete(id).await {
        return bad_request(message);
    }
    StatusCode::NO_CONTENT.into_response()
}

/// `GET /v1/relay/{id}/log?target=0`
pub async fn relay_log(
    State(services): State<crate::server::infrastructure::service_register::ServiceRegister>,
    Path(id): Path<i64>,
    Query(query): Query<RelayLogQuery>,
) -> Response {
    let Some(task) = services.relay.get(id).await else {
        return not_found("转播任务不存在");
    };
    let text = services
        .relay
        .log_tail(id, query.target, task.targets.len())
        .await;
    ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response()
}

/// `POST /v1/relay/{id}/restart`
pub async fn restart_relay(
    State(services): State<crate::server::infrastructure::service_register::ServiceRegister>,
    Path(id): Path<i64>,
) -> Response {
    if !services.relay.exists(id).await {
        return not_found("转播任务不存在");
    }
    if let Err(message) = services.relay.restart(id).await {
        return bad_request(message);
    }
    match services.relay.view(id, &services.pool).await {
        Some(view) => Json(view).into_response(),
        None => not_found("转播任务不存在"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_source() -> LiveSource {
        LiveSource {
            platform: "douyin".into(),
            url: "https://cdn.example/live.flv".into(),
            headers: HashMap::new(),
        }
    }

    fn target(url: &str) -> RelayTarget {
        RelayTarget {
            url: url.into(),
            enabled: true,
        }
    }

    fn input(url: &str) -> RelayTargetInput {
        RelayTargetInput {
            url: url.into(),
            enabled: true,
            index: None,
        }
    }

    fn input_at(url: &str, index: usize) -> RelayTargetInput {
        RelayTargetInput {
            url: url.into(),
            enabled: true,
            index: Some(index),
        }
    }

    fn contains_args(args: &[String], needle: &[&str]) -> bool {
        args.windows(needle.len())
            .any(|window| window.iter().zip(needle).all(|(a, b)| a.as_str() == *b))
    }

    fn count_args(args: &[String], needle: &str) -> usize {
        args.iter().filter(|arg| arg.as_str() == needle).count()
    }

    fn sample_task(targets: Vec<RelayTarget>) -> RelayTask {
        RelayTask {
            id: 1,
            name: "任务".into(),
            streamer_id: 7,
            targets,
            source_mode: SourceMode::FollowRecording,
            video_mode: VideoMode::Copy,
            audio_mode: AudioMode::Inherit,
            transcode: TranscodeOptions::default(),
            enabled: true,
            created_at: 0,
        }
    }

    /// BUG-48: persist_tasks 用唯一临时文件原子落盘，并发写不冲突、不留 .tmp 残留。
    #[test]
    fn persist_tasks_writes_atomically_without_temp_residue() {
        let dir = tempfile::tempdir().unwrap();
        let tasks = vec![sample_task(vec![target("rtmp://a.example/live/k1")])];
        let dir_path = dir.path().to_path_buf();
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let d = dir_path.clone();
                let t = tasks.clone();
                std::thread::spawn(move || persist_tasks(std::path::Path::new(&d), &t).unwrap())
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        let text = std::fs::read_to_string(dir.path().join("tasks.json")).unwrap();
        let loaded: Vec<RelayTask> = serde_json::from_str(&text).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].targets[0].url, "rtmp://a.example/live/k1");
        let residue: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(residue.is_empty(), "不应残留临时文件: {:?}", residue);
    }

    #[test]
    fn legacy_task_with_single_target_is_migrated() {
        let legacy = r#"[
            {
                "id": 3,
                "name": "旧任务",
                "streamer_id": 7,
                "target": "rtmp://push.example.com/live/key",
                "created_at": 1700000000000
            }
        ]"#;
        let (tasks, migrated) = load_tasks(legacy);
        assert!(migrated);
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].targets.len(), 1);
        assert_eq!(tasks[0].targets[0].url, "rtmp://push.example.com/live/key");
        assert!(tasks[0].targets[0].enabled);
        // 旧字段缺失的其它字段取默认值
        assert_eq!(tasks[0].source_mode, SourceMode::FollowRecording);
        assert_eq!(tasks[0].video_mode, VideoMode::Copy);
        assert_eq!(tasks[0].audio_mode, AudioMode::Inherit);
        assert_eq!(tasks[0].transcode, TranscodeOptions::default());
        assert!(tasks[0].enabled);
    }

    #[test]
    fn new_format_tasks_are_kept_as_is() {
        let text = r#"[
            {
                "id": 1,
                "name": "多目标",
                "streamer_id": 7,
                "targets": [
                    { "url": "rtmp://a.example/live/k1", "enabled": true },
                    { "url": "rtmp://b.example/live/k2", "enabled": false }
                ],
                "source_mode": "standalone",
                "video_mode": "transcode",
                "audio_mode": "silent",
                "transcode": { "height": 720, "bitrate_kbps": 2500, "fps": 25 },
                "enabled": true,
                "created_at": 1700000000000
            }
        ]"#;
        let (tasks, migrated) = load_tasks(text);
        assert!(!migrated);
        assert_eq!(tasks[0].targets.len(), 2);
        assert_eq!(tasks[0].source_mode, SourceMode::Standalone);
        assert_eq!(tasks[0].video_mode, VideoMode::Transcode);
        assert_eq!(tasks[0].audio_mode, AudioMode::Silent);
        assert_eq!(tasks[0].transcode.height, 720);
        assert_eq!(tasks[0].transcode.fps, 25);
        assert!(!tasks[0].targets[1].enabled);
    }

    /// 复审反例组：任何一条输出都不得带出 SECRET / KEY 原值。
    #[test]
    fn mask_target_never_leaks_keys() {
        let cases = [
            // 两段式，无 app 段：单段路径像密钥就得藏。
            "rtmp://host/KEY",
            // query 式（B 站），密钥在问号后面。
            "rtmp://host/live?key=SECRET",
            "rtmp://host/app/KEY",
            "rtmps://host/app/KEY",
            "rtmp://host:1935/app/KEY",
            "rtmp://live-push.bilivideo.com/live-bvc/?streamname=x&key=SECRET",
        ];
        for raw in cases {
            let masked = mask_target(raw);
            assert!(
                !masked.contains("SECRET") && !masked.contains("KEY"),
                "密钥泄漏：{raw} -> {masked}"
            );
            // 整行日志走 mask_secrets 也不能泄漏（URL 片段被切出来再脱敏）。
            let line = format!("Error opening output {raw} failed");
            let masked_line = mask_secrets(&line);
            assert!(
                !masked_line.contains("SECRET") && !masked_line.contains("KEY"),
                "日志行密钥泄漏：{line} -> {masked_line}"
            );
        }
        assert_eq!(
            mask_target("rtmp://push.weixin.qq.com/live/abc123"),
            "rtmp://push.weixin.qq.com/live/(已隐藏)"
        );
        assert_eq!(
            mask_target("rtmp://host/app/KEY"),
            "rtmp://host/app/(已隐藏)"
        );
        assert_eq!(
            mask_target("rtmps://host/app/KEY"),
            "rtmps://host/app/(已隐藏)"
        );
        assert_eq!(
            mask_target("rtmp://host:1935/app/KEY"),
            "rtmp://host:1935/app/(已隐藏)"
        );
        assert_eq!(
            mask_target("rtmp://host/live?key=SECRET"),
            "rtmp://host/live?(已隐藏)"
        );
        assert_eq!(
            mask_target("rtmp://live-push.bilivideo.com/live-bvc/?streamname=x&key=SECRET"),
            "rtmp://live-push.bilivideo.com/live-bvc?(已隐藏)"
        );
    }

    /// app 名要保留，不能误伤；空串与无 scheme 串原样。
    #[test]
    fn mask_target_keeps_app_names_and_plain_input() {
        for app in ["live", "live-bvc", "live2", "app", "stream"] {
            let raw = format!("rtmp://host/{app}");
            assert_eq!(mask_target(&raw), raw);
        }
        assert_eq!(mask_target("rtmp://host/app"), "rtmp://host/app");
        assert_eq!(mask_target("rtmps://host"), "rtmps://host");
        assert_eq!(mask_target(""), "");
        assert_eq!(mask_target("not-a-url"), "not-a-url");
        assert_eq!(mask_target("rtmp://host/KEY"), "rtmp://host/(已隐藏)");
        assert_eq!(
            mask_target("rtmp://host?key=SECRET"),
            "rtmp://host?(已隐藏)"
        );
    }

    /// 单段路径的密钥判据：等号、长串、大写数字混合紧凑串。
    #[test]
    fn looks_like_secret_covers_common_key_shapes() {
        assert!(looks_like_secret("AbCd1234"));
        assert!(looks_like_secret("key=SECRET"));
        assert!(looks_like_secret("abcdefghijklmnopqrst"));
        assert!(looks_like_secret("abcdefghijklmno1"));
        assert!(looks_like_secret("KEY"));
        assert!(!looks_like_secret("live"));
        assert!(!looks_like_secret("live-bvc"));
        assert!(!looks_like_secret("my_app"));
        assert!(!looks_like_secret(""));
    }

    #[test]
    fn mask_secrets_hides_every_url_in_a_line() {
        let raw = "Error opening output rtmp://push.example.com/live/SECRET failed";
        // 反例：原文带密钥，脱敏后必须查不到，否则 /log 会把密钥下发给前端。
        assert!(raw.contains("SECRET"));
        let masked = mask_secrets(raw);
        assert!(!masked.contains("SECRET"));
        assert_eq!(
            masked,
            "Error opening output rtmp://push.example.com/live/(已隐藏) failed"
        );
        assert_eq!(
            mask_secrets("url=rtmps://host/app/KEY failed"),
            "url=rtmps://host/app/(已隐藏) failed"
        );
        assert_eq!(
            mask_secrets("a rtmp://h1.example/app/k1 and rtmps://h2.example/app/k2"),
            "a rtmp://h1.example/app/(已隐藏) and rtmps://h2.example/app/(已隐藏)"
        );
        // 无 url 的行原样，只有 host/app 的地址也原样。
        assert_eq!(mask_secrets("Connection refused"), "Connection refused");
        assert_eq!(
            mask_secrets("to rtmp://host/app done"),
            "to rtmp://host/app done"
        );
        // 带端口的地址不能被冒号切断，否则后半段会漏出密钥。
        assert_eq!(
            mask_secrets("rtmp://host:1935/app/KEY broken"),
            "rtmp://host:1935/app/(已隐藏) broken"
        );
        // 中文紧邻 URL 时不能切成半个 UTF-8 字符，日志正文也要保留。
        assert_eq!(
            mask_secrets("推流地址=rtmp://host/app/KEY，连接失败"),
            "推流地址=rtmp://host/app/(已隐藏)，连接失败"
        );
    }

    #[test]
    fn backoff_grows_from_one_second_to_thirty_seconds() {
        let delays: Vec<i64> = (0..8).map(backoff_delay_ms).collect();
        assert_eq!(
            delays,
            vec![1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000, 30_000]
        );
    }

    #[test]
    fn progress_lines_update_statistics() {
        let mut stats = RelayStats::default();
        parse_progress_line("out_time_us=61000000", &mut stats);
        parse_progress_line("total_size=116877", &mut stats);
        parse_progress_line("bitrate= 311.7kbits/s", &mut stats);
        parse_progress_line("drop_frames=3", &mut stats);
        parse_progress_line("speed=1.02x", &mut stats);
        parse_progress_line("progress=continue", &mut stats);
        assert_eq!(stats.uptime_ms, 61_000);
        assert_eq!(stats.bytes, 116_877);
        assert!((stats.kbps - 311.7).abs() < 0.01);
        assert_eq!(stats.drop_frames, 3);
        assert!((stats.speed - 1.02).abs() < 0.001);
    }

    #[test]
    fn progress_ignores_unparsable_values() {
        let mut stats = RelayStats::default();
        parse_progress_line("total_size=N/A", &mut stats);
        parse_progress_line("bitrate=N/A", &mut stats);
        assert_eq!(stats.bytes, 0);
        assert_eq!(stats.kbps, 0.0);
    }

    /// 实测 ffmpeg 的 speed 可能是科学计数法（`1.65e+03x`），要能解析。
    #[test]
    fn progress_handles_scientific_speed() {
        let mut stats = RelayStats::default();
        parse_progress_line("speed=1.65e+03x", &mut stats);
        assert!((stats.speed - 1650.0).abs() < 0.001);
        parse_progress_line("speed=0.98x", &mut stats);
        assert!((stats.speed - 0.98).abs() < 0.001);
    }

    /// 实测 ffmpeg 的 out_time 是 `HH:MM:SS.ffffff`，与 out_time_us 互为备份。
    #[test]
    fn progress_handles_out_time_clock_format() {
        let mut stats = RelayStats::default();
        parse_progress_line("out_time=00:01:01.500000", &mut stats);
        assert_eq!(stats.uptime_ms, 61_500);
    }

    #[test]
    fn copy_mode_uses_existing_streams() {
        let args = build_ffmpeg_args(
            &sample_source(),
            VideoMode::Copy,
            AudioMode::Inherit,
            &TranscodeOptions::default(),
            &target("rtmp://a.example/live/k1"),
        );
        assert!(contains_args(&args, &["-progress", "pipe:1"]));
        assert!(contains_args(&args, &["-map", "0:v:0?"]));
        assert!(contains_args(&args, &["-map", "0:a:0?"]));
        assert!(contains_args(&args, &["-c", "copy"]));
        assert!(contains_args(
            &args,
            &["-i", "https://cdn.example/live.flv"]
        ));
        assert!(
            !args
                .iter()
                .any(|arg| arg == "anullsrc=channel_layout=stereo:sample_rate=44100")
        );
        assert!(contains_args(
            &args,
            &["-f", "flv", "-flvflags", "no_duration_filesize"]
        ));
        assert_eq!(count_args(&args, "flv"), 1);
    }

    #[test]
    fn copy_with_silent_adds_anullsrc_and_encodes_audio() {
        let args = build_ffmpeg_args(
            &sample_source(),
            VideoMode::Copy,
            AudioMode::Silent,
            &TranscodeOptions::default(),
            &target("rtmp://a.example/live/k1"),
        );
        assert!(contains_args(
            &args,
            &[
                "-f",
                "lavfi",
                "-i",
                "anullsrc=channel_layout=stereo:sample_rate=44100"
            ]
        ));
        assert!(contains_args(&args, &["-map", "0:v:0"]));
        assert!(contains_args(&args, &["-map", "1:a:0"]));
        assert!(contains_args(&args, &["-c:v", "copy"]));
        assert!(contains_args(&args, &["-c:a", "aac"]));
    }

    #[test]
    fn transcode_mode_encodes_video_and_audio() {
        let transcode = TranscodeOptions {
            height: 720,
            bitrate_kbps: 2500,
            fps: 25,
        };
        let args = build_ffmpeg_args(
            &sample_source(),
            VideoMode::Transcode,
            AudioMode::Inherit,
            &transcode,
            &target("rtmp://a.example/live/k1"),
        );
        assert!(contains_args(&args, &["-c:v", "libx264"]));
        assert!(contains_args(&args, &["-c:a", "aac"]));
        assert!(contains_args(&args, &["-g", "50"]));
        assert!(contains_args(&args, &["-r", "25"]));
        // 缩放取配置高度与源高度的较小值，低分辨率源不被放大。
        assert!(contains_args(&args, &["-vf", "scale=-2:min(720\\,ih)"]));
        assert!(contains_args(&args, &["-b:v", "2500k"]));
        assert!(contains_args(&args, &["-maxrate", "3000k"]));
        assert!(contains_args(&args, &["-bufsize", "5000k"]));
        assert!(
            !args
                .iter()
                .any(|arg| arg == "anullsrc=channel_layout=stereo:sample_rate=44100")
        );
    }

    #[test]
    fn transcode_params_are_clamped() {
        let low = TranscodeOptions {
            height: 1,
            bitrate_kbps: 1,
            fps: 1,
        };
        let args = build_ffmpeg_args(
            &sample_source(),
            VideoMode::Transcode,
            AudioMode::Inherit,
            &low,
            &target("rtmp://a.example/live/k1"),
        );
        assert!(contains_args(&args, &["-vf", "scale=-2:min(144\\,ih)"]));
        assert!(contains_args(&args, &["-r", "5"]));
        assert!(contains_args(&args, &["-g", "10"]));
        assert!(contains_args(&args, &["-b:v", "100k"]));
        assert!(contains_args(&args, &["-maxrate", "120k"]));
        assert!(contains_args(&args, &["-bufsize", "200k"]));

        let high = TranscodeOptions {
            height: u32::MAX,
            bitrate_kbps: u32::MAX,
            fps: u32::MAX,
        };
        let args = build_ffmpeg_args(
            &sample_source(),
            VideoMode::Transcode,
            AudioMode::Inherit,
            &high,
            &target("rtmp://a.example/live/k1"),
        );
        assert!(contains_args(&args, &["-vf", "scale=-2:min(4320\\,ih)"]));
        assert!(contains_args(&args, &["-r", "120"]));
        assert!(contains_args(&args, &["-g", "240"]));
        assert!(contains_args(&args, &["-b:v", "50000k"]));
        assert!(contains_args(&args, &["-maxrate", "60000k"]));
        assert!(contains_args(&args, &["-bufsize", "100000k"]));
    }

    /// 两个目标生成两条独立命令，每条只有一组 `-f flv` 输出。
    #[test]
    fn each_target_builds_its_own_command() {
        let urls = ["rtmp://a.example/live/k1", "rtmps://b.example/live/k2"];
        let commands: Vec<Vec<String>> = urls
            .iter()
            .map(|url| {
                build_ffmpeg_args(
                    &sample_source(),
                    VideoMode::Copy,
                    AudioMode::Inherit,
                    &TranscodeOptions::default(),
                    &target(url),
                )
            })
            .collect();
        assert_eq!(commands.len(), 2);
        for (index, args) in commands.iter().enumerate() {
            assert_eq!(count_args(args, "flv"), 1);
            assert_eq!(count_args(args, "-flvflags"), 1);
            assert_eq!(count_args(args, "-i"), 1);
            assert!(args.contains(&urls[index].to_string()));
            assert!(!args.contains(&urls[1 - index].to_string()));
            // 输出段必须在 -c copy 之后，单输出不会被第二路继承问题影响。
            let flv = args.iter().position(|arg| arg == "flv").unwrap();
            let copy = args.iter().position(|arg| arg == "copy").unwrap();
            assert!(flv > copy);
        }
    }

    #[test]
    fn only_rtmp_targets_are_accepted() {
        assert!(is_rtmp_target("rtmp://a/b"));
        assert!(is_rtmp_target("RTMPS://a/b"));
        assert!(!is_rtmp_target("http://a/b"));
        assert!(!is_rtmp_target("file:///tmp/x"));
    }

    /// BUG-26: RTMP 目标必须拦截空白/控制字符（librtmp 选项注入）与私网/回环 IP。
    #[test]
    fn rtmp_target_rejects_injection_and_private_ips() {
        // 空白 / 控制字符 = librtmp 选项注入面。
        assert!(!is_rtmp_target("rtmp://a.example/live/k -f flv"));
        assert!(!is_rtmp_target("rtmp://a.example/live/k\n"));
        assert!(!is_rtmp_target("rtmp://a.example/live/k\0x"));
        // 私网 / 回环 / 链路本地 / IPv6 回环（含端口）必须拒绝。
        assert!(!is_rtmp_target("rtmp://127.0.0.1/live/k"));
        assert!(!is_rtmp_target("rtmp://192.168.1.1/live/k"));
        assert!(!is_rtmp_target("rtmp://10.0.0.1:1935/live/k"));
        assert!(!is_rtmp_target("rtmp://169.254.169.254/live/k"));
        assert!(!is_rtmp_target("rtmp://[::1]/live/k"));
        assert!(!is_rtmp_target("rtmp://[::1]:1935/live/k"));
        // 公网域名与带认证段仍放行。
        assert!(is_rtmp_target("rtmp://push.example.com/live/k"));
        assert!(is_rtmp_target("rtmp://user:pw123@push.example.com/live/k"));
    }

    /// BUG-26: mask_target 必须剥离 user:pass@ 认证段，不泄漏推流凭据。
    #[test]
    fn mask_target_strips_auth_credentials() {
        assert_eq!(
            mask_target("rtmp://user:pw123@host/live/secretkey"),
            "rtmp://host/live/(已隐藏)"
        );
    }

    /// BUG-26 回归：key/streamname 里的 @ 不是认证段，不能切错导致丢 host / 泄漏密钥。
    #[test]
    fn mask_target_keeps_host_when_at_appears_in_key() {
        let a = mask_target("rtmp://host/live?key=ab@cd");
        assert!(a.starts_with("rtmp://host"), "必须保留 host: {a}");
        assert!(!a.contains("ab@cd"), "不能泄漏 key: {a}");
        let b = mask_target("rtmp://host/app/ab@cd");
        assert!(b.starts_with("rtmp://host"), "必须保留 host: {b}");
        assert!(!b.contains("ab@cd"), "不能泄漏密钥段: {b}");
    }

    #[test]
    fn invalid_or_empty_targets_are_rejected() {
        let http = vec![input("http://a/b")];
        assert!(normalize_targets(&http, "", None).is_err());
        assert!(normalize_targets(&[], "", None).is_err());
    }

    #[test]
    fn duplicate_targets_are_removed_and_empty_url_keeps_the_old_one() {
        let inputs = vec![
            input("rtmp://a.example/live/k1"),
            input(" rtmp://a.example/live/k1 "),
        ];
        let targets = normalize_targets(&inputs, "", None).expect("应通过校验");
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].url, "rtmp://a.example/live/k1");

        let existing = sample_task(vec![target("rtmp://old.example/live/secret")]);
        let inputs = vec![input("")];
        let targets = normalize_targets(&inputs, "", Some(&existing)).expect("应沿用原地址");
        assert_eq!(targets[0].url, "rtmp://old.example/live/secret");
    }

    /// 删掉中间一行时，后面的行按原 index 找回自己的地址，不会复活被删的那条。
    #[test]
    fn index_keeps_the_right_address_when_middle_row_is_deleted() {
        let existing = sample_task(vec![
            target("rtmp://a.example/live/A"),
            target("rtmp://b.example/live/B"),
            target("rtmp://c.example/live/C"),
        ]);
        let inputs = vec![input_at("", 0), input_at("", 2)];
        let targets = normalize_targets(&inputs, "", Some(&existing)).expect("应通过校验");
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].url, "rtmp://a.example/live/A");
        assert_eq!(targets[1].url, "rtmp://c.example/live/C");

        // index 越界时退回行位置。
        let inputs = vec![input_at("", 99)];
        let targets = normalize_targets(&inputs, "", Some(&existing)).expect("应通过校验");
        assert_eq!(targets[0].url, "rtmp://a.example/live/A");
    }

    #[test]
    fn legacy_single_target_field_is_still_accepted() {
        let input = RelayInput {
            name: "旧前端".into(),
            streamer_id: 7,
            targets: Vec::new(),
            target: "rtmp://a.example/live/k1".into(),
            source_mode: SourceMode::FollowRecording,
            video_mode: VideoMode::Copy,
            audio_mode: AudioMode::Inherit,
            transcode: TranscodeOptions::default(),
            enabled: true,
        };
        let spec = input.to_spec(None).expect("应通过校验");
        assert_eq!(spec.targets.len(), 1);
        assert_eq!(spec.targets[0].url, "rtmp://a.example/live/k1");
    }

    #[test]
    fn states_aggregate_to_the_relaying_one() {
        assert_eq!(aggregate_state(&["relaying", "error"]), "relaying");
        assert_eq!(aggregate_state(&["error", "retrying"]), "error");
        assert_eq!(aggregate_state(&["retrying", "waiting"]), "retrying");
        assert_eq!(aggregate_state(&["waiting", "disabled"]), "waiting");
        assert_eq!(aggregate_state(&["disabled", "disabled"]), "disabled");
        assert_eq!(aggregate_state(&[]), "disabled");
    }

    #[test]
    fn aggregate_stats_sums_and_picks_bounds() {
        let a = RelayStats {
            uptime_ms: 10_000,
            bytes: 100,
            kbps: 1.5,
            drop_frames: 2,
            speed: 1.2,
        };
        let b = RelayStats {
            uptime_ms: 20_000,
            bytes: 200,
            kbps: 2.5,
            drop_frames: 3,
            speed: 0.9,
        };
        let total = aggregate_task_stats(&[("relaying", a), ("relaying", b)]);
        assert_eq!(total.uptime_ms, 20_000);
        assert_eq!(total.bytes, 300);
        assert!((total.kbps - 4.0).abs() < 0.001);
        assert_eq!(total.drop_frames, 5);
        assert!((total.speed - 0.9).abs() < 0.001);

        // 非 relaying 的目标不参与时长与倍速；倍速 0 不算最小正值。
        let total = aggregate_task_stats(&[("waiting", a), ("error", b)]);
        assert_eq!(total.uptime_ms, 0);
        assert_eq!(total.speed, 0.0);
        let total = aggregate_task_stats(&[
            ("relaying", RelayStats { speed: 0.0, ..a }),
            ("relaying", b),
        ]);
        assert!((total.speed - 0.9).abs() < 0.001);
    }

    #[test]
    fn stderr_error_lines_are_detected() {
        assert!(is_target_error_line(
            "Connection error to rtmp://a.example/live/k1: Connection refused"
        ));
        assert!(is_target_error_line(
            "rtmp://a.example/live/k1 failed to write"
        ));
        assert!(!is_target_error_line("rtmp://a.example/live/k1 opened"));
        assert!(!is_target_error_line("Connection refused"));
    }

    /// rtmps 目标同样要能抓到错误行。
    #[test]
    fn stderr_error_lines_cover_rtmps_targets() {
        assert!(is_target_error_line(
            "Connection error to rtmps://a.example/live/k1: Connection refused"
        ));
        assert!(is_target_error_line(
            "rtmps://a.example/live/k1 failed to write"
        ));
        assert!(!is_target_error_line("rtmps://a.example/live/k1 opened"));
    }

    /// 任务级统计与逐目标统计都要能从视图里读到。
    #[test]
    fn view_carries_per_target_and_aggregate_stats() {
        let task = sample_task(vec![
            target("rtmp://a.example/live/k1"),
            target("rtmps://b.example/live/k2"),
        ]);
        let names = HashMap::new();
        let mut runtimes: HashMap<TargetKey, Runtime> = HashMap::new();
        runtimes.insert(
            (task.id, 0),
            Runtime {
                state: "relaying",
                ..Runtime::default()
            },
        );
        runtimes.insert(
            (task.id, 1),
            Runtime {
                state: "error",
                message: Some("连接被拒绝".into()),
                ..Runtime::default()
            },
        );
        let mut snapshots: HashMap<TargetKey, (i64, RelayStats)> = HashMap::new();
        snapshots.insert(
            (task.id, 0),
            (
                1_700_000_000_000,
                RelayStats {
                    uptime_ms: 61_000,
                    bytes: 116_877,
                    kbps: 311.7,
                    drop_frames: 3,
                    speed: 1.02,
                },
            ),
        );
        let view = build_view(task.clone(), &names, &runtimes, &snapshots);
        assert_eq!(view.state, "relaying");
        assert_eq!(view.message.as_deref(), Some("连接被拒绝"));
        assert_eq!(view.since, Some(1_700_000_000_000));
        assert_eq!(view.stats.uptime_ms, 61_000);
        assert_eq!(view.stats.bytes, 116_877);
        assert!((view.stats.kbps - 311.7).abs() < 0.01);
        assert_eq!(view.stats.drop_frames, 3);
        assert!((view.stats.speed - 1.02).abs() < 0.001);
        assert_eq!(view.targets[0].stats.uptime_ms, 61_000);
        assert_eq!(view.targets[1].stats, RelayStats::default());

        // 没有进程时统计归零，不给前端假数
        let view = build_view(task, &names, &runtimes, &HashMap::new());
        assert_eq!(view.stats, RelayStats::default());
    }

    #[test]
    fn fallback_markers_are_recognised() {
        assert!(is_fallback_marker(
            "Stream map '0:v:0' matches no streams. does not contain any stream"
        ));
        assert!(is_fallback_marker("Could not find tag for codec none"));
        assert!(is_fallback_marker("Error while opening encoder"));
        assert!(!is_fallback_marker("Connection refused"));
    }

    /// 目标数与全局进程上限。
    #[test]
    fn target_and_process_limits_are_enforced() {
        let under: Vec<RelayTarget> = (0..MAX_TARGETS_PER_TASK)
            .map(|i| target(&format!("rtmp://host/app/k{i}")))
            .collect();
        assert!(validate_target_count(&under).is_ok());
        let over: Vec<RelayTarget> = (0..=MAX_TARGETS_PER_TASK)
            .map(|i| target(&format!("rtmp://host/app/k{i}")))
            .collect();
        let error = validate_target_count(&over).unwrap_err();
        assert!(error.contains('8'));
        assert!(!at_process_limit(MAX_ACTIVE_PROCESSES - 1));
        assert!(at_process_limit(MAX_ACTIVE_PROCESSES));
        assert!(at_process_limit(MAX_ACTIVE_PROCESSES + 1));
        let message = process_limit_message();
        assert!(message.contains("16") && message.contains("稍后自动重试"));
        // 9 个目标走 HTTP 归一化也要被拒（对应 400）。
        let inputs: Vec<RelayTargetInput> = (0..=MAX_TARGETS_PER_TASK)
            .map(|i| input(&format!("rtmp://host/app/k{i}")))
            .collect();
        assert!(normalize_targets(&inputs, "", None).is_err());
    }

    /// 日志轮转：到达上限就截断重写，失败时保留 pending 供下一次重试。
    #[test]
    fn log_rotation_truncates_and_keeps_pending_on_failure() {
        let dir = std::env::temp_dir().join(format!("relay-rotate-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("probe.log");
        let mut log = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut log, b"old log content").unwrap();
        let mut written = 20u64;
        let mut pending = false;
        // 未到上限：不动文件。
        rotate_log_if_needed(&mut log, &mut written, &mut pending);
        assert_eq!(written, 20);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 15);
        // 到上限：截断并归零。
        written = LOG_MAX_BYTES;
        rotate_log_if_needed(&mut log, &mut written, &mut pending);
        assert_eq!(written, 0);
        assert!(!pending);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        // pending 为真时即使 written 很小也会再试，并清掉 pending。
        std::io::Write::write_all(&mut log, b"x").unwrap();
        let mut written = 1u64;
        let mut pending = true;
        rotate_log_if_needed(&mut log, &mut written, &mut pending);
        assert_eq!(written, 0);
        assert!(!pending);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    /// wait 返回 Err 必须映射成失败退出。
    #[test]
    fn wait_error_still_marks_the_slot_as_exited() {
        assert!(!exit_info_from_wait(None).success);
        assert!(exit_info_from_wait(Some(true)).success);
        assert!(!exit_info_from_wait(Some(false)).success);
    }

    /// 退出回收超时要 abort，不能无限挂住 gate。
    #[tokio::test]
    async fn exit_reclaim_times_out_instead_of_hanging() {
        assert_eq!(KILL_TIMEOUT, Duration::from_secs(5));
        let mut stuck = tokio::spawn(async {
            std::future::pending::<()>().await;
        });
        assert!(await_exit(&mut stuck, Duration::from_millis(20)).await);
        assert!(stuck.is_finished());
        let mut quick = tokio::spawn(async {});
        assert!(!await_exit(&mut quick, Duration::from_secs(1)).await);
    }

    /// 日志查询目标越界返回 None（空文本），不回退读全部。
    #[test]
    fn log_target_out_of_range_is_rejected() {
        assert_eq!(log_target_indices(Some(0), 2), Some(vec![0]));
        assert_eq!(log_target_indices(None, 3), Some(vec![0, 1, 2]));
        assert_eq!(log_target_indices(Some(999), 2), None);
        assert_eq!(log_target_indices(Some(2), 2), None);
        assert_eq!(log_target_indices(None, 0), Some(vec![]));
    }

    /// 错误行的 scheme 判断大小写无关。
    #[test]
    fn target_error_lines_are_scheme_case_insensitive() {
        assert!(is_target_error_line(
            "Connection ERROR to RTMP://a.example/live/k1"
        ));
        assert!(is_target_error_line(
            "RTMPS://a.example/live/k1 Failed to write"
        ));
        assert!(!is_target_error_line("RTMP://a.example/live/k1 opened"));
    }

    /// 逗号是分隔符，同行两个地址都要各自脱敏。
    #[test]
    fn comma_separates_two_urls_in_one_line() {
        assert!(is_url_delimiter(b','));
        assert_eq!(
            mask_secrets("to rtmp://h1/app/KEY,rtmps://h2/app/SECRET done"),
            "to rtmp://h1/app/(已隐藏),rtmps://h2/app/(已隐藏) done"
        );
    }

    /// 源解析结果类型：gate 内只靠它做分支，不能再有网络调用。
    #[test]
    fn source_resolution_variants_cover_every_branch() {
        let source = sample_source();
        assert!(matches!(
            SourceResolution::Disabled,
            SourceResolution::Disabled
        ));
        assert!(matches!(
            SourceResolution::Ready(source.clone()),
            SourceResolution::Ready(_)
        ));
        match SourceResolution::MissingRoom("源直播间不存在或已删除".into()) {
            SourceResolution::MissingRoom(message) => assert!(message.contains("不存在")),
            _ => panic!("分支不匹配"),
        }
        assert!(matches!(
            SourceResolution::Waiting,
            SourceResolution::Waiting
        ));
        assert!(matches!(
            SourceResolution::Error("boom".into()),
            SourceResolution::Error(_)
        ));
        assert!(!source.url.is_empty());
    }

    /// exit 0 不累加失败、不进入退避。
    #[test]
    fn successful_exit_never_enters_backoff() {
        let (delay, next) = exit_backoff(3, true);
        assert_eq!(delay, 0, "正常退出不排退避");
        assert_eq!(next, 3, "正常退出不累加失败次数");
        let (delay, next) = exit_backoff(3, false);
        assert_eq!(delay, backoff_delay_ms(3));
        assert_eq!(next, 4);
    }

    /// 降级重试按每小时 2 次时间窗计数，第三次被阻止，跨窗后恢复。
    #[test]
    fn fallback_is_capped_per_hour() {
        let now = 1_700_000_000_000i64;
        let mut times: VecDeque<i64> = VecDeque::new();
        assert!(fallback_allowed(&times, now), "窗口内第一次允许降级");
        times.push_back(now);
        assert!(fallback_allowed(&times, now + 1), "窗口内第二次允许降级");
        times.push_back(now + 1);
        assert!(!fallback_allowed(&times, now + 2), "窗口内第三次必须被阻止");
        prune_fallback_times(&mut times, now + FALLBACK_WINDOW_HOUR_MS + 1);
        assert!(times.is_empty());
        assert!(
            fallback_allowed(&times, now + FALLBACK_WINDOW_HOUR_MS + 1),
            "跨过窗口后恢复"
        );
    }

    /// 任务级 stats 序列化后必须是对象，不能是 null。
    #[test]
    fn view_stats_serialize_as_object() {
        let task = sample_task(vec![target("rtmp://a.example/live/k1")]);
        let names = HashMap::new();
        let view = build_view(task, &names, &HashMap::new(), &HashMap::new());
        let value = serde_json::to_value(&view).unwrap();
        assert!(value["stats"].is_object(), "stats 必须是对象：{value}");
        assert!(!value["stats"].is_null());
        assert!(value["targets"][0]["stats"].is_object());
    }
}
