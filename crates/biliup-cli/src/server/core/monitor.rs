use crate::server::common::download::{DownloadTask, start_download_workflow};
use crate::server::common::recording_policy;
use crate::server::common::upload::UploaderMessage;
use crate::server::core::download_manager::persist_pause;
use crate::server::core::live::{batch_check_request, live_request, streamer_info};
use crate::server::core::live_capability::{self, ProbeFault, ProbeFaultKind};
use crate::server::core::slots::{Slot, Slots};
use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::server::infrastructure::context::{Context, Stage, Worker, WorkerStatus};
use crate::server::workbench;
use async_channel::Sender;
use biliup::downloader::live::{LivePlugin, LiveStatus, is_oneshot};
use futures::FutureExt;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, error, info, trace, warn};

/// 批量检测平台的开播缓存：一次批量请求的结果在一个检测周期内复用，
/// 供逐间循环快速判定某房间是否开播，避免对未开播房间做逐间请求。
#[derive(Debug)]
struct BatchLiveCache {
    live_urls: HashSet<String>,
    refreshed_at: Instant,
}

/// 批量检测对单个房间的判定结果。
enum BatchVerdict {
    /// 批量结果显示开播，继续逐间完整检测以获取流信息
    Live,
    /// 批量结果显示未开播，直接放回队列
    Offline,
    /// 平台不支持批量检测或本轮批量请求失败，回退逐间检测
    Fallback,
}

/// 插件网络调用（`check_stream` / `batch_check` / 开播复检）的单次超时：
/// 平台接口挂死时监控循环不能跟着冻住，60 秒按检测失败处理并归还槽位。
pub(crate) const PLUGIN_CHECK_TIMEOUT: Duration = Duration::from_secs(60);

/// 无网络开销的跳过路径（批量结果判定未开播、不在录制时间范围内）使用的快速轮换间隔：
/// 这些判定不发请求，短暂停即可在一个检测周期内扫完整个队列，
/// 也让窗口一开就能立刻开录（网络频率仍由批量缓存 TTL 限制）。
const QUICK_ROTATE_SLEEP: Duration = Duration::from_secs(1);

#[derive(Debug)]
struct MonitorTask {
    handle: JoinHandle<()>,
    wake: Arc<Notify>,
    available: Arc<Notify>,
}

/// `Monitor::add` / `DownloadManager::add_room` 失败的原因：三种情况必须区分开，
/// 启动日志要说真话——以前三种失败都报成同一个 "not supported url"。
#[derive(Debug)]
pub enum AddRoomError {
    /// 读 DB 里 `recording_paused` 出错（瞬态数据库错误）。
    Database(String),
    /// URL 没有匹配的插件。
    UnsupportedUrl(String),
    /// RoomsActor 未响应（Actor 死了或消息处理 panic）。
    ActorUnavailable,
}

impl std::fmt::Display for AddRoomError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Database(error) => write!(f, "读取录制暂停状态失败：{error}"),
            Self::UnsupportedUrl(url) => write!(f, "没有插件支持这个直播间地址：{url}"),
            Self::ActorUnavailable => write!(f, "房间 Actor 未响应"),
        }
    }
}

impl std::error::Error for AddRoomError {}

impl From<AddRoomError> for error_stack::Report<crate::server::errors::AppError> {
    fn from(error: AddRoomError) -> Self {
        error_stack::Report::new(crate::server::errors::AppError::Custom(error.to_string()))
    }
}

/// 房间处理器
/// 管理多个直播间的状态和操作
#[derive(Debug)]
pub struct Monitor {
    /// 消息发送器
    sender: tokio::sync::mpsc::Sender<ActorMessage>,
    /// Actor任务句柄
    pool: ConnectionPool,
    /// 上传消息发送器，下载任务产生分段后会通过它交给上传流程。
    uploader: Sender<UploaderMessage>,
    /// 下载池槽位。监控循环必须先拿到槽位，才允许检测开播并启动录制。
    /// 这样 “开播了/成功开始录制” 只会出现在真正拥有下载并发槽位时。
    /// 槽位由下载任务持有到录制结束，pool1_size 的唯一限流语义在这里表达；
    /// 容量随配置保存即时调整（`DownloadManager::resize_pools`）。
    download_slots: Arc<Slots>,
    monitors: RwLock<HashMap<String, MonitorTask>>,
    /// 各批量检测平台的开播缓存（platform_name -> 最近一次批量结果）。
    batch_live: RwLock<HashMap<String, BatchLiveCache>>,
    /// RoomsActor 任务句柄：`Drop` 里只 `abort` 它，`shutdown()` 里接管并等它退出。
    /// 绝不能在 `Drop` 里 `tokio::spawn` 发 Shutdown——Drop 可能发生在运行时已
    /// 关闭或根本没有运行时上下文里，那时 spawn 会 panic，而 Drop 里 panic = abort。
    actor_task: std::sync::Mutex<Option<JoinHandle<()>>>,
    #[cfg(test)]
    probe_gate: RwLock<Option<Arc<tokio::sync::Semaphore>>>,
}

impl Drop for Monitor {
    /// 监控器销毁时的清理逻辑：只 abort，不 spawn、不 await、不发消息。
    /// `tokio::spawn` / `.await` 都依赖运行时上下文，Drop 发生在运行时关闭后
    /// 或非运行时上下文（如测试收尾）时会直接 panic；Actor 退出靠 sender 随
    /// Monitor 一起 drop（receiver 收到 `None`）或 `shutdown()` 的显式处理。
    fn drop(&mut self) {
        if let Ok(monitors) = self.monitors.get_mut() {
            for monitor in monitors.values() {
                monitor.handle.abort();
            }
        }
        if let Ok(mut actor_task) = self.actor_task.lock() {
            if let Some(handle) = actor_task.take() {
                handle.abort();
            }
        }
    }
}

impl Monitor {
    /// 创建新的房间处理器实例
    ///
    /// # 参数
    /// * `name` - 平台名称
    pub fn new(
        uploader: Sender<UploaderMessage>,
        download_slots: Arc<Slots>,
        pool: ConnectionPool,
    ) -> Self {
        // 创建消息通道
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        let mut actor = RoomsActor::new(receiver);
        // 启动Actor任务
        let actor_task = tokio::spawn(async move { actor.run().await });

        Self {
            sender,
            pool,
            uploader,
            download_slots,
            monitors: Default::default(),
            batch_live: Default::default(),
            actor_task: std::sync::Mutex::new(Some(actor_task)),
            #[cfg(test)]
            probe_gate: Default::default(),
        }
    }

    /// BUG-29 回归用：暴露上传通道容量（无界为 None），验证全局上传通道
    /// 由 DownloadManager::new 建为无界，杜绝 bounded(16)+force_send 挤掉投稿。
    #[cfg(test)]
    pub(crate) fn uploader_capacity(&self) -> Option<usize> {
        self.uploader.capacity()
    }

    /// 显式关闭：停掉全部平台监控任务，发 Shutdown 让 RoomsActor 退出并等它
    /// （5 秒上限，超时直接 abort）。由关机流程（`DownloadManager::cleanup`）
    /// 调用；`Drop` 只做 abort 兜底，不保证 actor 优雅退出。
    pub async fn shutdown(&self) {
        for monitor in self
            .monitors
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .values()
        {
            monitor.handle.abort();
        }
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            self.sender.send(ActorMessage::Shutdown),
        )
        .await;
        let handle = self
            .actor_task
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(handle) = handle {
            let _ = await_actor_exit(handle, Duration::from_secs(5)).await;
        }
    }

    #[cfg(test)]
    pub(crate) fn set_probe_gate(&self, gate: Arc<tokio::sync::Semaphore>) {
        *self.probe_gate.write().unwrap() = Some(gate);
    }

    /// 检测下一个房间，返回本轮之后应等待的间隔；空队列由后台任务等待显式唤醒。
    ///
    async fn check_next_room(
        self: &Arc<Self>,
        platform_name: &str,
        plugin: Arc<dyn LivePlugin + Send + Sync>,
    ) -> Option<Duration> {
        #[cfg(test)]
        {
            let gate = self.probe_gate.read().unwrap().clone();
            if let Some(gate) = gate {
                // 状态断言完成前阻止测试中的后台检测取得房间；Actor 消息仍照常处理。
                let Ok(permit) = gate.acquire().await else {
                    return None;
                };
                permit.forget();
            }
        }
        let room = self.next(platform_name).await?;
        let mut monitor_changes = room.monitor_changes();
        // `next` 已经标为 Pending；暂停/删除可能发生在 Actor 回复与本任务恢复之间。
        if !matches!(
            *room
                .downloader_status
                .read()
                .unwrap_or_else(|error| error.into_inner()),
            WorkerStatus::Pending
        ) {
            return Some(Duration::ZERO);
        }
        let url = room.get_streamer().url.clone();
        let interval = room.get_config().event_loop_interval;
        // 探测前的录制策略：不满足就直接放回队列，既不占用下载槽位也不发任何请求。
        // 这类条件只看配置和时钟、判定无开销，所以用快速轮换而不是整个检测周期，
        // 条件一满足即可开录。
        if let Some(rejection) = recording_policy::reject_before_probe(room.get_streamer()) {
            self.wake_worker(&room).await;
            debug!(url = url, reason = %rejection, "跳过检测");
            return Some(QUICK_ROTATE_SLEEP);
        }
        // 批量检测平台：先用一个检测周期内共享的批量结果快速判定是否开播。
        // 未开播直接跳过（不占用下载槽位、不做逐间请求），并以较短间隔轮换到
        // 下一个房间，使整条队列在一个检测周期内扫完；批量请求本身由缓存 TTL 限流。
        if plugin.supports_batch_check() {
            let verdict = tokio::select! {
                biased;
                _ = monitor_changes.changed() => return Some(Duration::ZERO),
                verdict = self.batch_verdict(platform_name, &plugin, &room, interval) => verdict,
            };
            match verdict {
                BatchVerdict::Offline => {
                    // 批量结果是权威的「未开播」，说明平台查询链路通：清掉这一间上一轮
                    // 的查询失败，否则界面会一直停在旧的「查询失败」上。
                    room.reset_probe_failure();
                    self.wake_worker(&room).await;
                    debug!(url = url, "批量检测未开播");
                    return Some(QUICK_ROTATE_SLEEP);
                }
                // Live / Fallback 都继续走下面的逐间完整检测
                BatchVerdict::Live | BatchVerdict::Fallback => {}
            }
        }
        let Some(download_slot) = self.try_acquire_download_slot(&room).await else {
            self.wake_worker(&room).await;
            return Some(Duration::from_secs(interval));
        };
        let request = live_request(&room);
        // 检查直播状态
        // 没有开始录制的分支都要先归还槽位，不能带着它睡过检测间隔：各平台的监控循环
        // 共用下载池，只剩一个空闲槽位时会被一个平台的循环一直占着，其他平台的房间
        // 始终拿不到槽位去检测。
        // 平台接口挂死时不能无限等：超时按检测失败处理，超时分支必须先归还槽位再返回。
        let result = tokio::select! {
            biased;
            _ = monitor_changes.changed() => return Some(Duration::ZERO),
            result = tokio::time::timeout(PLUGIN_CHECK_TIMEOUT, plugin.check_stream(request)) => match result {
                Ok(result) => result,
                Err(_) => {
                    drop(download_slot);
                    // 超时也是「查询失败」：计入连续失败并退避，但绝不当成下播。
                    let fault = ProbeFault::classify(
                        platform_name,
                        &format!(
                            "平台接口在 {} 秒内没有返回",
                            PLUGIN_CHECK_TIMEOUT.as_secs()
                        ),
                    );
                    let failures = room.note_probe_failure(
                        fault,
                        workbench::recorder::now_ms(),
                    );
                    self.wake_worker(&room).await;
                    error!(
                        url = url,
                        failures,
                        "检测平台接口超时（{} 秒），已归还下载槽位，按查询失败退避",
                        PLUGIN_CHECK_TIMEOUT.as_secs()
                    );
                    return Some(live_capability::probe_wait(interval, failures));
                }
            },
        };
        match result {
            Ok(LiveStatus::Live { stream }) => {
                // 直播流仍有效，清掉一次性流之前累计的未开播次数。
                room.reset_oneshot_offline();
                // 探测成功：清掉连续查询失败计数与退避，界面回到「直播中」。
                room.reset_probe_failure();
                // 检测期间被暂停了（界面上点了暂停、Fleet 节点启动时恢复暂停状态）：不开录。
                // 暂停时已经移出队列，这里也不放回，等恢复时再入队
                if monitor_changes.has_changed().unwrap_or(true)
                    || !matches!(
                        *room
                            .downloader_status
                            .read()
                            .unwrap_or_else(|error| error.into_inner()),
                        WorkerStatus::Pending
                    )
                {
                    drop(download_slot);
                    info!(url = url, "检测期间已暂停或更新，不开录");
                    return Some(Duration::ZERO);
                }
                // 一主一备：主机在等备机上报 / 备机正在录这一场，模式 2 备机在主机在线时只监控不录
                if let Some(hold) = crate::server::fleet::ha::hold_recording(&url) {
                    drop(download_slot);
                    self.wake_worker(&room).await;
                    info!(url = url, reason = hold.reason, "开播但不录制（HA）");
                    let wait = if hold.quick {
                        QUICK_ROTATE_SLEEP
                    } else {
                        Duration::from_secs(interval)
                    };
                    return Some(wait);
                }
                // 依赖房间标题的策略要拿到流信息才能判定。命中就按「本轮不录」处理：
                // 不建场次记录、不启动下载，等下个检测周期再看。
                if let Some(rejection) =
                    recording_policy::reject_before_record(room.get_streamer(), &stream.title)
                {
                    drop(download_slot);
                    room.set_rejection(Some(rejection.clone()));
                    self.wake_worker(&room).await;
                    info!(url = url, title = stream.title, reason = %rejection, "开播但不录制");
                    return Some(Duration::from_secs(interval));
                }
                room.set_rejection(None);
                let mut info = streamer_info(&stream);
                info.name = room.live_streamer.remark.clone();
                let session = match workbench::store::open_session(
                    &self.pool,
                    room.live_streamer.id,
                    &info,
                    workbench::recorder::now_ms(),
                    // A new recorder owns a new source; continuity is confirmed in the workbench.
                    0,
                )
                .await
                {
                    Ok(session) => session,
                    Err(e) => {
                        drop(download_slot);
                        error!(e=?e, "插入数据库失败");
                        self.wake_worker(&room).await;
                        // 失败多半是持续性的（磁盘满、直播间行已删）：不等检测间隔就
                        // 立刻重新检测，只有这一个房间时会零间隔地反复请求平台接口
                        return Some(Duration::from_secs(interval));
                    }
                };
                if monitor_changes.has_changed().unwrap_or(true)
                    || !matches!(
                        *room
                            .downloader_status
                            .read()
                            .unwrap_or_else(|error| error.into_inner()),
                        WorkerStatus::Pending
                    )
                {
                    drop(download_slot);
                    if !session.resumed
                        && let Err(e) = workbench::store::close_session(
                            &self.pool,
                            session.id,
                            workbench::recorder::now_ms(),
                        )
                        .await
                    {
                        error!(e = ?e, "关闭取消检测的场次失败");
                    }
                    return Some(Duration::ZERO);
                }
                if session.resumed {
                    info!(
                        url = url,
                        session = session.id,
                        "room: is live -> 开播了（下播后很快又开播，接着记在上一场）"
                    );
                } else {
                    info!(url = url, "room: is live -> 开播了");
                }

                let context = Context::new(session.id, room.clone(), self.pool.clone(), *stream);
                let downloader = plugin.clone();
                let uploader = self.uploader.clone();
                let rooms_handle = Arc::clone(self);

                // 只能在已经拿到下载池槽位后启动录制。槽位移动到任务内并持有到流程结束，
                // 因此 pool1_size 只在这里表达，不再通过下载 Actor 池或消息队列重复限流。
                let supervised_room = room.clone();
                let recording = tokio::spawn(async move {
                    let _download_slot = download_slot;
                    start_download_workflow(
                        downloader,
                        context,
                        uploader,
                        rooms_handle,
                        monitor_changes,
                        session.resumed,
                    )
                    .await;
                });
                // 下载任务里的 panic 以前没有任何观察者：worker 永远停在 Working，
                // 房间再也不会被检测，直到重启进程。这里收尸并复位状态、放回队列。
                tokio::spawn(supervise_recording(
                    Arc::clone(self),
                    supervised_room,
                    recording,
                ));

                info!("成功开始录制 {}", url);
            }
            Ok(LiveStatus::Offline) => {
                drop(download_slot);
                // 权威的「未开播」结论同样说明查询成功：清掉失败计数与退避。
                room.reset_probe_failure();
                // 视频号一次性流下播后链接即失效，连续几次未开播就自动暂停，
                // 否则监控会一直轮询一个再也开不了的链接。
                let mut expired = false;
                if is_oneshot(&url) {
                    let hits = room.note_oneshot_offline();
                    if hits == 1 {
                        info!(url, "视频号一次性流未就绪或已结束");
                    } else if hits > 1 {
                        debug!(url, "视频号一次性流未就绪或已结束");
                    }
                    if hits >= 3 {
                        // 与手动暂停等价：落库、改状态、放回队列。
                        if let Err(error) = persist_pause(&self.pool, room.id(), true).await {
                            error!(url, %error, "视频号一次性流过期后保存暂停状态失败");
                        }
                        room.change_status(Stage::Download, WorkerStatus::Pause)
                            .await;
                        self.wake_worker(&room).await;
                        room.set_rejection(Some(recording_policy::Rejection::StreamExpired));
                        info!(url, "视频号一次性流已过期，已自动暂停监控");
                        expired = true;
                    }
                }
                if !expired {
                    // 探测结果推翻了上一轮的策略判定，清掉以免界面停在旧原因上
                    room.set_rejection(None);
                    self.wake_worker(&room).await;
                }
                debug!(url = room.get_streamer().url, "未开播")
            }
            Err(e) => {
                drop(download_slot);
                room.set_rejection(None);
                // 查询失败 ≠ 下播：这里不碰 downloader_status、不关场次、不落库暂停，
                // 只记一次连续失败并按指数退避重试（1x→2x→4x→8x 封顶）。
                // 以前这里只写一行 error! 日志就用检测间隔原速重试，界面上还把这个房间
                // 显示成「未开播」（放回队列会置 Idle），用户看不出「是平台不让我们查」。
                let fault = ProbeFault::classify(platform_name, &e.to_string());
                let failures =
                    room.note_probe_failure(fault.clone(), workbench::recorder::now_ms());
                self.wake_worker(&room).await;
                let wait = live_capability::probe_wait(interval, failures);
                match fault.kind {
                    ProbeFaultKind::CapabilityUnavailable => warn!(
                        url = url,
                        failures,
                        capability = fault.capability.code(),
                        next_check_in_secs = wait.as_secs(),
                        cause = %fault.message,
                        "直播间查询失败：平台能力不可用（已按退避重试，不计作下播）"
                    ),
                    ProbeFaultKind::Transient => error!(
                        e=?e,
                        ctx = url,
                        failures,
                        next_check_in_secs = wait.as_secs(),
                        "检查直播间出错（按查询失败退避，不计作下播）"
                    ),
                }
                return Some(wait);
            }
        };
        Some(Duration::from_secs(interval))
    }

    async fn try_acquire_download_slot(&self, room: &Arc<Worker>) -> Option<Slot> {
        let slot = self.download_slots.try_acquire();
        if slot.is_none() {
            debug!(
                url = room.get_streamer().url,
                "download pool is full, skip live check"
            );
        }
        slot
    }

    /// 用批量检测结果判定单个房间是否开播。
    /// 缓存超过一个检测周期即刷新：以当前房间的客户端/配置为该平台所有房间发起一次批量请求。
    async fn batch_verdict(
        self: &Arc<Self>,
        platform_name: &str,
        plugin: &Arc<dyn LivePlugin + Send + Sync>,
        room: &Arc<Worker>,
        interval: u64,
    ) -> BatchVerdict {
        let url = room.get_streamer().url.clone();

        // 命中未过期缓存直接判定
        if let Some(cache) = self
            .batch_live
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .get(platform_name)
            && cache.refreshed_at.elapsed() < Duration::from_secs(interval)
        {
            return if cache.live_urls.contains(&url) {
                BatchVerdict::Live
            } else {
                BatchVerdict::Offline
            };
        }

        // 缓存过期或缺失：为该平台所有房间发起一次批量检测
        let urls = self.platform_urls(platform_name).await;
        if urls.is_empty() {
            return BatchVerdict::Fallback;
        }
        let request = batch_check_request(room, urls);
        match tokio::time::timeout(PLUGIN_CHECK_TIMEOUT, plugin.batch_check(request)).await {
            Ok(Ok(live_urls)) => {
                let live_urls: HashSet<String> = live_urls.into_iter().collect();
                let is_live = live_urls.contains(&url);
                self.batch_live
                    .write()
                    .unwrap_or_else(|error| error.into_inner())
                    .insert(
                        platform_name.to_string(),
                        BatchLiveCache {
                            live_urls,
                            refreshed_at: Instant::now(),
                        },
                    );
                if is_live {
                    BatchVerdict::Live
                } else {
                    BatchVerdict::Offline
                }
            }
            Ok(Err(e)) => {
                // 批量请求失败时回退逐间检测，避免整平台漏检
                warn!(platform = platform_name, e = ?e, "批量检测失败，回退逐间检测");
                BatchVerdict::Fallback
            }
            Err(_) => {
                // 批量请求挂死时同样回退逐间检测（逐间检测自己也有超时兜底），
                // 不能让整个平台的监控循环停在这里。
                warn!(
                    platform = platform_name,
                    "批量检测超时（{} 秒），回退逐间检测",
                    PLUGIN_CHECK_TIMEOUT.as_secs()
                );
                BatchVerdict::Fallback
            }
        }
    }

    /// 按房间 URL 找到对应的平台插件。
    pub async fn plugin_for(
        self: &Arc<Self>,
        url: &str,
    ) -> Option<Arc<dyn LivePlugin + Send + Sync>> {
        let (send, recv) = oneshot::channel();
        let msg = ActorMessage::PluginFor {
            respond_to: send,
            url: url.to_owned(),
        };
        let _ = self.sender.send(msg).await;
        recv.await.ok().flatten()
    }

    /// 获取某平台当前队列中所有房间的 URL（用于批量检测）。
    async fn platform_urls(self: &Arc<Self>, platform_name: &str) -> Vec<String> {
        let (send, recv) = oneshot::channel();
        let msg = ActorMessage::PlatformUrls {
            respond_to: send,
            platform_name: platform_name.to_owned(),
        };
        let _ = self.sender.send(msg).await;
        recv.await.unwrap_or_default()
    }

    /// 添加工作器到房间列表
    ///
    /// # 参数
    /// * `worker` - 要添加的工作器
    pub async fn add(
        self: &Arc<Self>,
        worker: Arc<Worker>,
    ) -> Result<Arc<dyn LivePlugin + Send + Sync>, AddRoomError> {
        let (send, recv) = oneshot::channel();
        let msg = ActorMessage::Add(send, worker.clone());
        let _ = self.sender.send(msg).await;
        // 两层 `None` 含义不同，必须区分：Actor 没回 = Actor 死了，
        // Actor 回了 `None` = 没有插件支持这个地址。
        let plugin = actor_reply(recv)
            .await
            .ok_or(AddRoomError::ActorUnavailable)?
            .ok_or_else(|| AddRoomError::UnsupportedUrl(worker.live_streamer.url.clone()))?;

        self.rooms_handle_pool(plugin.clone(), true);
        Ok(plugin)
    }

    /// 添加工作器到房间列表
    ///
    /// # 参数
    /// * `worker` - 要添加的工作器
    pub async fn add_plugin(&self, plugin: Arc<dyn LivePlugin + Send + Sync>) {
        let (send, recv) = oneshot::channel();
        let msg = ActorMessage::AddPlugin(send, plugin);
        let _ = self.sender.send(msg).await;
        let _ = actor_reply(recv).await;
    }

    /// 删除指定ID的工作器
    ///
    /// # 参数
    /// * `id` - 要删除的工作器ID
    ///
    /// # 返回
    /// 返回剩余工作器数量
    pub async fn del(&self, id: i64) {
        let (send, recv) = oneshot::channel();
        let msg = ActorMessage::Del {
            respond_to: send,
            id,
        };

        // 忽略发送错误。如果发送失败，下面的recv.await也会失败
        // 没有必要检查两次失败
        let _ = self.sender.send(msg).await;
        if let Some(Some(worker)) = actor_reply(recv).await {
            worker
                .change_status(Stage::Download, WorkerStatus::Idle)
                .await;
        }
    }

    /// 删除指定ID的工作器
    ///
    /// # 参数
    /// * `id` - 要删除的工作器ID
    ///
    /// # 返回
    /// 返回剩余工作器数量
    pub async fn get_worker(&self, id: i64) -> Option<Arc<Worker>> {
        let (send, recv) = oneshot::channel();
        let msg = ActorMessage::GetWorker {
            respond_to: send,
            id,
        };

        // 忽略发送错误。如果发送失败，下面的recv.await也会失败
        // 没有必要检查两次失败
        let _ = self.sender.send(msg).await;
        actor_reply(recv).await.flatten()
    }

    /// 删除指定ID的工作器
    ///
    /// # 参数
    /// * `id` - 要删除的工作器ID
    ///
    /// # 返回
    /// 返回剩余工作器数量
    pub async fn get_all(&self) -> Vec<Arc<Worker>> {
        let (send, recv) = oneshot::channel();
        let msg = ActorMessage::GetAll { respond_to: send };

        // 忽略发送错误。如果发送失败，下面的recv.await也会失败
        // 没有必要检查两次失败
        let _ = self.sender.send(msg).await;
        actor_reply(recv).await.unwrap_or_default()
    }

    /// 获取下一个要处理的工作器
    ///
    /// # 返回
    /// 返回下一个工作器，如果没有则返回None
    async fn next(self: &Arc<Self>, platform_name: &str) -> Option<Arc<Worker>> {
        let (send, recv) = oneshot::channel();
        let msg = ActorMessage::NextRoom {
            respond_to: send,
            platform_name: platform_name.to_owned(),
        };

        // 忽略发送错误。如果发送失败，下面的recv.await也会失败
        // 没有必要检查两次失败
        let _ = self.sender.send(msg).await;
        actor_reply(recv).await.flatten()
    }

    /// 放回工作队列
    ///
    /// # 参数
    /// * `worker` - 要切换的工作器
    pub async fn wake_waker(
        self: &Arc<Self>,
        id: i64,
    ) -> Option<Arc<dyn LivePlugin + Send + Sync>> {
        self.requeue(id, None, None, false).await
    }

    /// 旧工作器的检测结束时，只放回同一个实例，不能唤醒同 ID 的新配置。
    pub(crate) async fn wake_worker(
        self: &Arc<Self>,
        worker: &Arc<Worker>,
    ) -> Option<Arc<dyn LivePlugin + Send + Sync>> {
        self.requeue(worker.id(), Some(worker.clone()), None, false)
            .await
    }

    /// 录制收尾只能放回它自己的任务，不能覆盖同一工作器恢复后启动的新检测或录制。
    pub(crate) async fn wake_download(
        self: &Arc<Self>,
        worker: &Arc<Worker>,
        task: &Arc<DownloadTask>,
    ) -> Option<Arc<dyn LivePlugin + Send + Sync>> {
        self.requeue(worker.id(), Some(worker.clone()), Some(task.clone()), false)
            .await
    }

    pub async fn resume_room(self: &Arc<Self>, id: i64) {
        self.requeue(id, None, None, true).await;
    }

    async fn requeue(
        self: &Arc<Self>,
        id: i64,
        expected: Option<Arc<Worker>>,
        expected_download: Option<Arc<DownloadTask>>,
        immediate: bool,
    ) -> Option<Arc<dyn LivePlugin + Send + Sync>> {
        let (send, recv) = oneshot::channel();
        let msg = ActorMessage::WakeWaker {
            respond_to: send,
            id,
            expected,
            expected_download,
            immediate,
        };

        // 忽略发送错误
        let _ = self.sender.send(msg).await;
        let plugin = actor_reply(recv).await??;
        self.rooms_handle_pool(plugin.clone(), immediate);
        Some(plugin)
    }

    /// 把卡在 Pending 状态的房间放回队列。房间被 `next()` 弹出后、下载任务接手前
    /// 如果检测任务 panic，状态就停在 Pending，再也不会被轮到。返回复位了几个。
    async fn recover_pending(&self) -> usize {
        let (send, recv) = oneshot::channel();
        let _ = self
            .sender
            .send(ActorMessage::RecoverPending { respond_to: send })
            .await;
        recv.await.unwrap_or_default()
    }

    /// 移出工作队列
    ///
    /// # 参数
    /// * `worker` - 要切换的工作器
    pub async fn make_waker(&self, id: i64) {
        let (send, recv) = oneshot::channel();

        let msg = ActorMessage::MakeWaker(send, id);

        // 忽略发送错误
        let _ = self.sender.send(msg).await;
        let _ = actor_reply(recv).await;
    }

    fn spawn_monitor_task(
        this: &Arc<Self>,
        plugin: Arc<dyn LivePlugin + Send + Sync>,
        platform_name: String,
        wake: Arc<Notify>,
        available: Arc<Notify>,
    ) -> JoinHandle<()> {
        let weak = Arc::downgrade(this);
        tokio::spawn(async move {
            info!("start -> [{platform_name}]");
            loop {
                // 先登记唤醒，再问 Actor 要房间；空队列回复与新增/恢复之间也不会丢通知。
                let notified = wake.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let room_available = available.notified();
                tokio::pin!(room_available);
                room_available.as_mut().enable();
                let Some(this) = weak.upgrade() else {
                    break;
                };
                // 单次探测（平台接口、解析、数据库）里的 panic 只应该丢掉这一轮，
                // 不能连同监控任务一起带走——`next()` 已经把房间弹出并置为 Pending，
                // 任务一死这个房间就永远卡在那儿了。复位本平台卡住的房间后继续。
                let outcome = std::panic::AssertUnwindSafe(
                    this.check_next_room(&platform_name, plugin.clone()),
                )
                .catch_unwind()
                .await;
                let interval = match outcome {
                    Ok(interval) => interval,
                    Err(_) => {
                        error!(platform = %platform_name, "房间检测 panic，复位卡住的房间后继续监控");
                        this.recover_pending().await;
                        Some(Duration::from_secs(1))
                    }
                };
                // 等待时不持有 Monitor 的强引用，管理器退出即可取消所有监控任务。
                drop(this);
                match interval {
                    Some(interval) => {
                        tokio::select! {
                            _ = notified => {},
                            _ = tokio::time::sleep(interval) => {},
                        }
                    }
                    None => room_available.await,
                }
            }
            info!("exit -> [{platform_name}]");
        })
    }

    fn rooms_handle_pool(
        self: &Arc<Self>,
        plugin: Arc<dyn LivePlugin + Send + Sync>,
        immediate: bool,
    ) {
        let platform_name = plugin.name().to_owned();
        match self
            .monitors
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .entry(platform_name.clone())
        {
            Entry::Occupied(mut entry) => {
                if entry.get().handle.is_finished() {
                    let handle = Self::spawn_monitor_task(
                        self,
                        plugin.clone(),
                        platform_name.clone(),
                        entry.get().wake.clone(),
                        entry.get().available.clone(),
                    );
                    entry.get_mut().handle = handle;
                } else {
                    // 自动放回只唤醒空队列；显式启动还会打断本轮检测后的休眠。
                    entry.get().available.notify_one();
                    if immediate {
                        entry.get().wake.notify_one();
                    }
                }
            }
            Entry::Vacant(entry) => {
                let wake = Arc::new(Notify::new());
                let available = Arc::new(Notify::new());
                let handle = Self::spawn_monitor_task(
                    self,
                    plugin.clone(),
                    platform_name.clone(),
                    wake.clone(),
                    available.clone(),
                );
                entry.insert(MonitorTask {
                    handle,
                    wake,
                    available,
                });
            }
        }
    }
}

/// 等 actor 的回复。actor 已退出、或处理这条消息时 panic（回复通道随 future 一起丢弃）时
/// 返回 `None`，让调用方按空结果处理——以前这里是 `expect("Actor task has been killed")`，
/// actor 一死所有监控 / API 调用会连锁 panic。
async fn actor_reply<T>(recv: oneshot::Receiver<T>) -> Option<T> {
    match recv.await {
        Ok(value) => Some(value),
        Err(error) => {
            warn!(%error, "房间 Actor 未响应，本次调用按空结果处理");
            None
        }
    }
}

/// 等待 RoomsActor 任务退出，超时则显式 abort 并回收。返回是否因超时而 abort。
///
/// 用 `&mut JoinHandle` 借用等待，而不是按值 `timeout(limit, handle)`：
/// 按值 await 时超时分支 handle 被 drop，tokio 只会 detach 任务，Actor 继续泄漏；
/// 借用的话超时后仍持有 handle，可以显式 `abort()`。
async fn await_actor_exit(mut handle: JoinHandle<()>, limit: Duration) -> bool {
    if tokio::time::timeout(limit, &mut handle).await.is_err() {
        warn!("RoomsActor 未在 {:?} 内退出，已 abort", limit);
        handle.abort();
        true
    } else {
        false
    }
}

/// 观察录制任务：panic 时复位房间并重新排队。
///
/// 抽成独立函数便于测试直接传一个 panic 的 `JoinHandle`，不必跑完整下载链路。
async fn supervise_recording(
    supervisor: Arc<Monitor>,
    room: Arc<Worker>,
    recording: tokio::task::JoinHandle<()>,
) {
    if let Err(failure) = recording.await
        && failure.is_panic()
    {
        error!(
            url = room.live_streamer.url,
            "录制任务 panic，房间已复位并重新排队"
        );
        room.change_status(Stage::Download, WorkerStatus::Idle)
            .await;
        supervisor.wake_worker(&room).await;
    }
}

/// Actor消息枚举
/// 定义RoomsActor可以处理的消息类型
enum ActorMessage {
    /// 获取下一个房间
    NextRoom {
        respond_to: oneshot::Sender<Option<Arc<Worker>>>,
        platform_name: String,
    },
    /// 获取某平台所有房间的 URL（用于批量检测）
    PlatformUrls {
        respond_to: oneshot::Sender<Vec<String>>,
        platform_name: String,
    },
    /// 按房间 URL 找到对应平台插件（预览直连模式向平台要一条新直链时用）
    PluginFor {
        respond_to: oneshot::Sender<Option<Arc<dyn LivePlugin + Send + Sync>>>,
        url: String,
    },
    /// 添加工作器
    Add(
        oneshot::Sender<Option<Arc<dyn LivePlugin + Send + Sync>>>,
        Arc<Worker>,
    ),
    /// 添加工作器
    AddPlugin(oneshot::Sender<()>, Arc<dyn LivePlugin + Send + Sync>),
    /// 删除工作器
    Del {
        respond_to: oneshot::Sender<Option<Arc<Worker>>>,
        id: i64,
    },
    /// 查找
    GetWorker {
        respond_to: oneshot::Sender<Option<Arc<Worker>>>,
        id: i64,
    },
    /// 查找所有
    GetAll {
        respond_to: oneshot::Sender<Vec<Arc<Worker>>>,
    },
    /// 放回工作队列
    WakeWaker {
        respond_to: oneshot::Sender<Option<Arc<dyn LivePlugin + Send + Sync>>>,
        id: i64,
        expected: Option<Arc<Worker>>,
        expected_download: Option<Arc<DownloadTask>>,
        immediate: bool,
    },
    /// 移出工作队列
    MakeWaker(oneshot::Sender<()>, i64),
    /// 把卡在 Pending 状态的房间放回队列（检测任务 panic 后的兜底），返回复位了几个
    RecoverPending {
        respond_to: oneshot::Sender<usize>,
    },
    Shutdown,
}

/// 房间Actor
/// 管理房间列表的内部Actor
/// 平台名称
//     name: String,
struct RoomsActor {
    /// 消息接收器
    receiver: tokio::sync::mpsc::Receiver<ActorMessage>,
    /// 活跃房间列表
    platforms: HashMap<String, VecDeque<Arc<Worker>>>,
    /// 当前索引
    /// 等待房间列表
    all_workers: Vec<Arc<Worker>>,
    // index: usize,
    // rooms: Vec<Arc<Worker>>,
    // waiting: Vec<Arc<Worker>>,
    /// 下载插件
    plugins: Vec<Arc<dyn LivePlugin + Send + Sync>>,
    /// 房间添加时确定的平台归属。恢复队列不能重新跑 `matches()`：插件实现有 bug 时
    /// 会 panic，而 `push_back` 在改状态之前就调用它，房间会停在 Idle 且不在任何队列里，
    /// `recover_pending` 只看 Pending，也救不回来。
    bindings: HashMap<i64, WorkerBinding>,
}

/// 房间与平台/插件的稳定绑定，见 [`RoomsActor::bindings`]。
struct WorkerBinding {
    platform: String,
    plugin: Arc<dyn LivePlugin + Send + Sync>,
}

impl RoomsActor {
    /// 创建新的房间Actor实例
    fn new(receiver: tokio::sync::mpsc::Receiver<ActorMessage>) -> Self {
        Self {
            receiver,
            // index: 0,
            platforms: Default::default(),
            all_workers: Default::default(),
            plugins: Vec::new(),
            bindings: HashMap::new(),
        }
    }

    /// 运行Actor主循环
    /// 处理接收到的消息
    ///
    /// 单条消息处理中的 panic 不会杀死 actor：插件 `matches()`、锁中毒等意外只丢这一次调用，
    /// 调用方拿到的是「actor 未响应」而不是跟着一起 panic。以前 actor 一死，
    /// 之后每个监控/API 调用都会在 `expect("Actor task has been killed")` 上连锁崩溃。
    async fn run(&mut self) {
        while let Some(msg) = self.receiver.recv().await {
            let shutdown = matches!(&msg, ActorMessage::Shutdown);
            let handled = std::panic::AssertUnwindSafe(async {
                match msg {
                    ActorMessage::NextRoom {
                        respond_to,
                        platform_name,
                    } => {
                        // `let _ =` 忽略发送时的任何错误
                        // 如果使用`select!`宏取消等待响应，可能会发生这种情况
                        let _ = respond_to.send(self.next(&platform_name));
                    }
                    ActorMessage::PluginFor { respond_to, url } => {
                        let _ = respond_to.send(self.matches(&url));
                    }
                    ActorMessage::PlatformUrls {
                        respond_to,
                        platform_name,
                    } => {
                        // `let _ =` 忽略发送时的任何错误
                        let _ = respond_to.send(self.platform_urls(&platform_name));
                    }
                    ActorMessage::Add(respond_to, worker) => {
                        let plugin = self.add(worker);
                        let _ = respond_to.send(plugin);
                    }
                    ActorMessage::Del { respond_to, id } => {
                        // `let _ =` 忽略发送时的任何错误
                        // 如果使用`select!`宏取消等待响应，可能会发生这种情况

                        let _ = respond_to.send(self.del(id).await);
                    }
                    ActorMessage::WakeWaker {
                        respond_to,
                        id,
                        expected,
                        expected_download,
                        immediate,
                    } => {
                        // `let _ =` 忽略发送时的任何错误
                        let _ = respond_to.send(self.push_back(
                            id,
                            expected.as_ref(),
                            expected_download.as_ref(),
                            immediate,
                        ));
                    }
                    ActorMessage::Shutdown => {}
                    ActorMessage::RecoverPending { respond_to } => {
                        let _ = respond_to.send(self.recover_pending());
                    }
                    ActorMessage::GetWorker { respond_to, id } => {
                        let option = self.get_worker(id);
                        // `let _ =` 忽略发送时的任何错误
                        let _ = respond_to.send(option);
                    }
                    ActorMessage::GetAll { respond_to } => {
                        // `let _ =` 忽略发送时的任何错误
                        let _ = respond_to.send(self.get_all());
                    }
                    ActorMessage::MakeWaker(respond_to, id) => {
                        self.pop(id);
                        // `let _ =` 忽略发送时的任何错误
                        let _ = respond_to.send(());
                    }
                    ActorMessage::AddPlugin(respond_to, plugin) => {
                        self.add_plugin(plugin);
                        // `let _ =` 忽略发送时的任何错误
                        let _ = respond_to.send(());
                    }
                }
            })
            .catch_unwind()
            .await;
            if handled.is_err() {
                error!("房间 Actor 处理消息时 panic，已隔离本次调用；调用方会拿到空结果");
            }
            if shutdown {
                return;
            }
        }
        info!("Rooms actor terminated");
    }

    fn add(&mut self, worker: Arc<Worker>) -> Option<Arc<dyn LivePlugin + Send + Sync>> {
        // 同 id 的房间只留一份：重复添加会让同一房间在队列里出现两次，
        // 两次并发检测、两次开播，`platform_urls` 也会返回重复 URL。
        // 已存在就直接返回已绑定的插件，不重复入队。
        if self
            .all_workers
            .iter()
            .any(|existing| existing.id() == worker.id())
        {
            warn!(
                id = worker.id(),
                url = worker.live_streamer.url,
                "房间已存在，拒绝重复添加"
            );
            return self
                .bindings
                .get(&worker.id())
                .map(|binding| binding.plugin.clone());
        }
        let plugin = self.matches(&worker.live_streamer.url)?;
        let platform_name = plugin.name().to_owned();
        self.bindings.insert(
            worker.id(),
            WorkerBinding {
                platform: platform_name.clone(),
                plugin: plugin.clone(),
            },
        );
        self.all_workers.push(worker.clone());
        let queue = self.platforms.entry(platform_name).or_default();
        if !matches!(
            *worker
                .downloader_status
                .read()
                .unwrap_or_else(|error| error.into_inner()),
            WorkerStatus::Pause
        ) {
            queue.push_back(worker.clone());
        }
        debug!("Added room [{}]", worker.live_streamer.url);
        Some(plugin)
    }

    fn add_plugin(&mut self, plugin: Arc<dyn LivePlugin + Send + Sync>) {
        self.plugins.push(plugin);
        debug!("Added plugin size[{}]", self.plugins.len());
    }

    fn get_worker(&mut self, id: i64) -> Option<Arc<Worker>> {
        self.all_workers
            .iter()
            .find(|worker| worker.id() == id)
            .cloned()
    }

    fn get_all(&mut self) -> Vec<Arc<Worker>> {
        reuse_vec_arc(&mut self.all_workers.iter())
    }

    /// 获取下一个工作器（循环遍历）
    fn next(&mut self, platform_name: &str) -> Option<Arc<Worker>> {
        let queue = self.platforms.get_mut(platform_name)?;
        while let Some(worker) = queue.pop_front() {
            let mut status = worker
                .downloader_status
                .write()
                .unwrap_or_else(|error| error.into_inner());
            if matches!(*status, WorkerStatus::Pause | WorkerStatus::Working(_)) {
                continue;
            }
            *status = WorkerStatus::Pending;
            drop(status);
            return Some(worker);
        }
        None
    }

    /// 获取某平台所有房间的 URL（含正在检测、已弹出队列的房间）。
    /// 以 all_workers 为源、按添加时确定的绑定过滤，保证覆盖整平台而非仅队列内房间。
    fn platform_urls(&self, platform_name: &str) -> Vec<String> {
        self.all_workers
            .iter()
            .filter(|worker| {
                self.bindings
                    .get(&worker.id())
                    .is_some_and(|binding| binding.platform == platform_name)
            })
            .map(|worker| worker.live_streamer.url.clone())
            .collect()
    }

    /// 放回工作队列
    fn push_back(
        &mut self,
        id: i64,
        expected: Option<&Arc<Worker>>,
        expected_download: Option<&Arc<DownloadTask>>,
        immediate: bool,
    ) -> Option<Arc<dyn LivePlugin + Send + Sync>> {
        // 在总数组中找不到，说明该房间已被移除我们也不放回
        let worker = self.get_worker(id)?;
        if expected.is_some_and(|expected| !Arc::ptr_eq(expected, &worker)) {
            return None;
        }
        if let WorkerStatus::Pause = *worker
            .downloader_status
            .write()
            .unwrap_or_else(|error| error.into_inner())
        {
            // 暂停状态则不放回
            warn!("Paused room [{}]", worker.live_streamer.url);
            return None;
        }
        for (name, queue) in self.platforms.iter_mut() {
            if queue.iter().any(|w| w.id() == id) {
                // 说明找到了已经入队的房间，则是更新的情况
                warn!(name = name, "房间已更新无需入队");
                return None;
            }
        }

        // 用添加时的绑定，不再重新跑 `matches()`：插件 panic 时房间会卡在 Idle 且不在队列里。
        let binding = self.bindings.get(&id)?;
        let platform_name = binding.platform.clone();
        let plugin = binding.plugin.clone();
        let queue = self.platforms.get_mut(&platform_name)?;
        let mut status = worker
            .downloader_status
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if matches!(*status, WorkerStatus::Pause) {
            return None;
        }
        if let Some(expected_download) = expected_download {
            // 带期望任务时只认同一个任务：旧任务收尾不能覆盖新任务的录制状态，
            // 也不能把已被重新检测（Pending）的房间写回 Idle。
            if !matches!(
                &*status,
                WorkerStatus::Working(task) if Arc::ptr_eq(task, expected_download)
            ) {
                return None;
            }
        } else if matches!(*status, WorkerStatus::Working(_)) {
            // 没有期望任务时绝不能把正在录制的房间写回 Idle：monitor 会把它取出来再启动
            // 第二个下载任务，两个写者按同一文件名模板写盘，互相覆盖。
            warn!(
                url = worker.live_streamer.url,
                "房间仍在录制，拒绝在没有对应下载任务的情况下放回队列"
            );
            return None;
        }
        *status = WorkerStatus::Idle;
        drop(status);
        if immediate {
            queue.push_front(worker);
        } else {
            queue.push_back(worker);
        }
        Some(plugin)
    }

    /// 把卡在 Pending 状态的房间放回队列。
    ///
    /// `next()` 弹出房间时就置了 Pending：之后只有下载任务接手（Working），或检测结束时
    /// `wake_worker`（Idle）才会继续流转。检测任务中途 panic 会让这个房间再无入口，
    /// 所以恢复时把所有 Pending 都当作卡住处理。误伤并发检测中的房间也只是让它这一轮
    /// 开录失败、重新排队，不会产生重复录制（Working 状态不动）。
    fn recover_pending(&mut self) -> usize {
        let stuck: Vec<Arc<Worker>> = self
            .all_workers
            .iter()
            .filter(|worker| {
                matches!(
                    *worker
                        .downloader_status
                        .read()
                        .unwrap_or_else(|error| error.into_inner()),
                    WorkerStatus::Pending
                )
            })
            .cloned()
            .collect();
        let mut recovered = 0;
        for worker in stuck {
            if self
                .push_back(worker.id(), Some(&worker), None, false)
                .is_some()
            {
                warn!(
                    url = worker.live_streamer.url,
                    "复位卡在 Pending 的房间并重新排队"
                );
                recovered += 1;
            }
        }
        recovered
    }

    /// 移出工作队列
    fn pop(&mut self, id: i64) {
        for (_name, queue) in self.platforms.iter_mut() {
            if let Some(pos) = queue.iter().position(|w| w.id() == id) {
                queue.remove(pos); // 只删掉这个队列中第一个匹配的 worker
                return;
            }
        }
        warn!("移出工作队列 failed: No room found with id {}", id);
    }

    /// 删除指定ID的工作器
    async fn del(&mut self, id: i64) -> Option<Arc<Worker>> {
        let worker = self.get_worker(id)?;
        // 绑定缺失说明房间从未成功匹配过插件；仍然要把它从总表里删掉，
        // 但不再调用可能 panic 的 `matches()`。
        let platform_name = self.bindings.remove(&id).map(|binding| binding.platform);
        match platform_name.as_deref() {
            Some(platform_name) => match self.platforms.get_mut(platform_name) {
                Some(workers) => {
                    workers.retain(|w| w.id() != id);
                }
                None => error!("Removed room [{:?}] {}", platform_name, id),
            },
            None => error!("Removed room without a platform binding: {id}"),
        }

        // 从 all_workers 中删除
        self.all_workers.retain(|w| w.id() != id);

        debug!("del worker size[{}]", self.all_workers.len());
        Some(worker)
    }

    /// 检查URL是否匹配此下载管理器的插件
    ///
    /// # 参数
    /// * `url` - 要检查的URL
    ///
    /// # 返回
    /// 如果URL匹配返回true，否则返回false
    pub fn matches(&self, url: &str) -> Option<Arc<dyn LivePlugin + Send + Sync>> {
        for plugin in &self.plugins {
            trace!(
                platform_name = plugin.name(),
                url = url,
                "Found plugin for URL"
            );
            // 单个插件 panic 只按「不匹配」处理，不能拖垮整个 actor 消息。
            let matched =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| plugin.matches(url)))
                    .unwrap_or_else(|_| {
                        error!(
                            platform_name = plugin.name(),
                            url = url,
                            "插件 matches() panic，按不匹配处理"
                        );
                        false
                    });
            if matched {
                return Some(plugin.clone());
            }
        }
        None
    }
}

fn reuse_vec_arc<'a, T: 'a, U: Iterator<Item = &'a Arc<T>>>(v: &mut U) -> Vec<Arc<T>> {
    v.into_iter().cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::{
        AddRoomError, BatchVerdict, DownloadTask, Monitor, RoomsActor, supervise_recording,
    };
    use crate::server::config::Config;
    use crate::server::core::downloader::DownloaderRuntime;
    use crate::server::core::downloader::mesio::Mesio;
    use crate::server::core::slots::Slots;
    use crate::server::infrastructure::connection_pool::ConnectionManager;
    use crate::server::infrastructure::context::Worker;
    use crate::server::infrastructure::context::{Stage, WorkerStatus};
    use crate::server::infrastructure::models::live_streamer::LiveStreamer;
    use async_trait::async_trait;
    use biliup::downloader::live::{LivePlugin, LiveRequest, LiveResult, LiveStatus};
    use std::collections::HashSet;
    use std::sync::{Arc, RwLock};
    use std::time::Duration;
    use tokio::sync::mpsc;

    /// BUG-51：Actor 不响应 Shutdown 时，等待超时必须显式 abort 任务。
    /// 按值 await JoinHandle 的旧写法超时只会 detach，Actor 泄漏且测试抓不到。
    #[tokio::test]
    async fn a_hung_rooms_actor_is_aborted_after_the_shutdown_timeout() {
        struct Dropped(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let exited = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let handle = {
            let flag = Arc::clone(&exited);
            tokio::spawn(async move {
                let _guard = Dropped(flag);
                std::future::pending::<()>().await;
            })
        };
        let timed_out = super::await_actor_exit(handle, Duration::from_millis(50)).await;
        assert!(timed_out, "Actor 不退出时应判定为超时");
        tokio::time::timeout(Duration::from_secs(2), async {
            while !exited.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("超时后 Actor 必须被 abort 并回收");
    }

    /// 始终未开播的平台，每次检测都把房间地址报给测试
    struct OfflinePlatform {
        name: &'static str,
        probed: mpsc::UnboundedSender<String>,
        /// 打开后 `matches()` 直接 panic，用于验证插件 bug 不会卡死恢复路径
        panic_on_matches: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl LivePlugin for OfflinePlatform {
        fn name(&self) -> &'static str {
            self.name
        }

        fn matches(&self, url: &str) -> bool {
            if self
                .panic_on_matches
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                panic!("injected matches panic");
            }
            url.starts_with(&format!("https://{}.example/", self.name))
        }

        async fn check_stream(&self, request: LiveRequest) -> LiveResult<LiveStatus> {
            let _ = self.probed.send(request.url);
            Ok(LiveStatus::Offline)
        }
    }

    /// 检测一直卡着、放行后报开播的平台
    struct GatedPlatform {
        probing: mpsc::UnboundedSender<()>,
        gate: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl LivePlugin for GatedPlatform {
        fn name(&self) -> &'static str {
            "gated"
        }

        fn matches(&self, url: &str) -> bool {
            url.starts_with("https://gated.example/")
        }

        async fn check_stream(&self, request: LiveRequest) -> LiveResult<LiveStatus> {
            let _ = self.probing.send(());
            self.gate.notified().await;
            let stream = serde_json::from_value(serde_json::json!({
                "name": "gated", "url": request.url, "title": "t", "date": "2026-01-01T00:00:00Z",
                "live_cover_url": "", "raw_stream_url": "http://127.0.0.1:9/x.flv", "platform": "gated",
                "stream_headers": {}, "suffix": "flv", "danmaku": null, "downloader_hint": "StreamGears",
                "runtime_options": null,
            }))
            .unwrap();
            Ok(LiveStatus::Live { stream })
        }
    }

    /// 每次探测都返回错误、可切换成「未开播/开播」的平台：
    /// 用于验证「查询失败」既可见、又有界退避、且绝不被当成下播。
    struct FlakyPlatform {
        name: &'static str,
        /// `None` 表示本轮探测成功（按 `offline` 决定开播/未开播）
        error: Arc<std::sync::RwLock<Option<String>>>,
        probed: mpsc::UnboundedSender<String>,
    }

    impl FlakyPlatform {
        fn new(name: &'static str, error: Option<&str>) -> (Self, mpsc::UnboundedReceiver<String>) {
            let (probed, rx) = mpsc::unbounded_channel();
            (
                Self {
                    name,
                    error: Arc::new(std::sync::RwLock::new(error.map(str::to_owned))),
                    probed,
                },
                rx,
            )
        }
    }

    #[async_trait]
    impl LivePlugin for FlakyPlatform {
        fn name(&self) -> &'static str {
            self.name
        }

        fn matches(&self, url: &str) -> bool {
            url.starts_with(&format!("https://{}.example/", self.name))
        }

        async fn check_stream(&self, request: LiveRequest) -> LiveResult<LiveStatus> {
            let _ = self.probed.send(request.url);
            if let Some(error) = self
                .error
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .clone()
            {
                return Err(biliup::downloader::live::LiveError::custom(error));
            }
            Ok(LiveStatus::Offline)
        }
    }

    /// 检测一直卡着的平台：`check_stream` 永远不返回，用于验证检测超时。
    struct StuckCheckPlatform {
        probed: mpsc::UnboundedSender<String>,
    }

    #[async_trait]
    impl LivePlugin for StuckCheckPlatform {
        fn name(&self) -> &'static str {
            "stuck-check"
        }

        fn matches(&self, url: &str) -> bool {
            url.starts_with("https://stuck-check.example/")
        }

        async fn check_stream(&self, request: LiveRequest) -> LiveResult<LiveStatus> {
            let _ = self.probed.send(request.url);
            std::future::pending().await
        }
    }

    /// 批量检测一直卡着的平台：`batch_check` 永远不返回，用于验证批量超时回退。
    struct StuckBatchPlatform;

    #[async_trait]
    impl LivePlugin for StuckBatchPlatform {
        fn name(&self) -> &'static str {
            "stuck-batch"
        }

        fn matches(&self, url: &str) -> bool {
            url.starts_with("https://stuck-batch.example/")
        }

        fn supports_batch_check(&self) -> bool {
            true
        }

        async fn batch_check(
            &self,
            _request: biliup::downloader::live::BatchCheckRequest,
        ) -> LiveResult<Vec<String>> {
            std::future::pending().await
        }

        async fn check_stream(&self, _request: LiveRequest) -> LiveResult<LiveStatus> {
            Ok(LiveStatus::Offline)
        }
    }

    fn worker(id: i64, url: &str) -> Arc<Worker> {
        let streamer = LiveStreamer {
            id,
            url: url.to_string(),
            remark: url.to_string(),
            filename_prefix: None,
            time_range: None,
            upload_streamers_id: None,
            format: None,
            override_cfg: None,
            preprocessor: None,
            segment_processor: None,
            downloaded_processor: None,
            postprocessor: None,
            opt_args: None,
            excluded_keywords: None,
        };
        Arc::new(Worker::new(
            streamer,
            None,
            Arc::new(RwLock::new(Config::default())),
            Default::default(),
        ))
    }

    fn recording_task() -> Arc<DownloadTask> {
        let stream = serde_json::from_value(serde_json::json!({
            "name": "a", "url": "https://a.example/1", "title": "t", "date": "2026-01-01T00:00:00Z",
            "live_cover_url": "", "raw_stream_url": "http://127.0.0.1:9/x.flv", "platform": "a",
            "stream_headers": {}, "suffix": "flv", "danmaku": null, "downloader_hint": "StreamGears",
            "runtime_options": null,
        }))
        .unwrap();
        Arc::new(DownloadTask::new(
            DownloaderRuntime::Mesio(Mesio::new()),
            &stream,
        ))
    }

    fn offline_platform(
        name: &'static str,
        probed: mpsc::UnboundedSender<String>,
    ) -> OfflinePlatform {
        OfflinePlatform {
            name,
            probed,
            panic_on_matches: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    fn rooms_actor() -> RoomsActor {
        rooms_actor_with_panic_switch().0
    }

    /// 与 [`rooms_actor`] 相同，另返回控制 `matches()` 是否 panic 的开关。
    fn rooms_actor_with_panic_switch() -> (RoomsActor, Arc<std::sync::atomic::AtomicBool>) {
        let (_, messages) = mpsc::channel(1);
        let mut actor = RoomsActor::new(messages);
        let (probed, _) = mpsc::unbounded_channel();
        let panic_on_matches = Arc::new(std::sync::atomic::AtomicBool::new(false));
        actor.add_plugin(Arc::new(OfflinePlatform {
            name: "a",
            probed,
            panic_on_matches: Arc::clone(&panic_on_matches),
        }));
        (actor, panic_on_matches)
    }

    /// `push_back` 用添加时的绑定，插件 `matches()` 之后再 panic 也不影响恢复入队。
    #[test]
    fn wake_waker_does_not_re_run_a_panicking_plugin_match() {
        let (mut actor, panic_on_matches) = rooms_actor_with_panic_switch();
        let room = worker(1, "https://a.example/1");
        actor.add(room.clone()).unwrap();
        actor.next("a").unwrap();
        panic_on_matches.store(true, std::sync::atomic::Ordering::SeqCst);

        assert!(actor.push_back(1, Some(&room), None, false).is_some());
        assert!(matches!(
            *room
                .downloader_status
                .read()
                .unwrap_or_else(|error| error.into_inner()),
            WorkerStatus::Idle
        ));
        assert_eq!(actor.platforms["a"].len(), 1);
    }

    /// 单个插件 `matches()` panic 只按不匹配处理，不拖垮插件查找。
    #[test]
    fn a_panicking_plugin_is_skipped_instead_of_killing_the_lookup() {
        let (actor, panic_on_matches) = rooms_actor_with_panic_switch();
        panic_on_matches.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(actor.matches("https://a.example/1").is_none());
    }

    #[tokio::test]
    async fn finished_recordings_requeue_only_the_task_that_still_owns_the_worker() {
        let mut actor = rooms_actor();
        let room = worker(1, "https://a.example/1");
        actor.add(room.clone()).unwrap();
        actor.next("a").unwrap();
        let old_task = recording_task();
        assert!(room.start_download(old_task.clone(), &room.monitor_changes()));

        // A paused recording must not be returned to monitoring by its cleanup.
        *room.downloader_status.write().unwrap() = WorkerStatus::Pause;
        assert!(
            actor
                .push_back(1, Some(&room), Some(&old_task), false)
                .is_none()
        );
        assert!(matches!(
            *room
                .downloader_status
                .read()
                .unwrap_or_else(|error| error.into_inner()),
            WorkerStatus::Pause
        ));
        assert!(actor.platforms["a"].is_empty());

        // Explicit resume may already have started a new check when old cleanup arrives.
        *room.downloader_status.write().unwrap() = WorkerStatus::Idle;
        actor.push_back(1, Some(&room), None, true).unwrap();
        actor.next("a").unwrap();
        assert!(
            actor
                .push_back(1, Some(&room), Some(&old_task), false)
                .is_none()
        );
        assert!(matches!(
            *room
                .downloader_status
                .read()
                .unwrap_or_else(|error| error.into_inner()),
            WorkerStatus::Pending
        ));
        assert!(actor.platforms["a"].is_empty());

        let resumed_task = recording_task();
        assert!(room.start_download(resumed_task.clone(), &room.monitor_changes()));
        assert!(
            actor
                .push_back(1, Some(&room), Some(&old_task), false)
                .is_none()
        );
        assert!(matches!(
            &*room.downloader_status.read().unwrap_or_else(|error| error.into_inner()),
            WorkerStatus::Working(task) if Arc::ptr_eq(task, &resumed_task)
        ));
        assert!(actor.platforms["a"].is_empty());

        // A normal completion still returns to Idle, once, then can be checked again.
        actor
            .push_back(1, Some(&room), Some(&resumed_task), false)
            .unwrap();
        assert!(matches!(
            *room
                .downloader_status
                .read()
                .unwrap_or_else(|error| error.into_inner()),
            WorkerStatus::Idle
        ));
        assert_eq!(actor.platforms["a"].len(), 1);
        assert!(
            actor
                .push_back(1, Some(&room), Some(&resumed_task), false)
                .is_none()
        );
        assert_eq!(actor.platforms["a"].len(), 1);
        actor.next("a").unwrap();
        assert!(matches!(
            *room
                .downloader_status
                .read()
                .unwrap_or_else(|error| error.into_inner()),
            WorkerStatus::Pending
        ));
    }

    #[tokio::test]
    async fn finishing_a_recording_does_not_requeue_a_replaced_or_deleted_worker() {
        let mut actor = rooms_actor();
        let original = worker(1, "https://a.example/1");
        actor.add(original.clone()).unwrap();
        actor.next("a").unwrap();
        let old_task = recording_task();
        assert!(original.start_download(old_task.clone(), &original.monitor_changes()));
        actor.del(1).await.unwrap();

        let replacement = worker(1, "https://a.example/1");
        actor.add(replacement.clone()).unwrap();
        actor.next("a").unwrap();
        let new_task = recording_task();
        assert!(replacement.start_download(new_task.clone(), &replacement.monitor_changes()));
        assert!(
            actor
                .push_back(1, Some(&original), Some(&old_task), false)
                .is_none()
        );
        assert!(matches!(
            &*replacement.downloader_status.read().unwrap(),
            WorkerStatus::Working(task) if Arc::ptr_eq(task, &new_task)
        ));
        assert!(actor.platforms["a"].is_empty());

        actor.del(1).await.unwrap();
        assert!(
            actor
                .push_back(1, Some(&replacement), Some(&new_task), false)
                .is_none()
        );
        assert!(actor.all_workers.is_empty());
        assert!(actor.platforms["a"].is_empty());
    }

    /// 检测任务中途 panic 会让房间卡在 Pending：`recover_pending` 把它放回队列，且只放一次。
    #[tokio::test]
    async fn recover_pending_requeues_stuck_pending_rooms_once() {
        let mut actor = rooms_actor();
        let room = worker(1, "https://a.example/1");
        actor.add(room.clone()).unwrap();
        actor.next("a").unwrap();
        assert!(matches!(
            *room
                .downloader_status
                .read()
                .unwrap_or_else(|error| error.into_inner()),
            WorkerStatus::Pending
        ));

        assert_eq!(actor.recover_pending(), 1);
        assert!(matches!(
            *room
                .downloader_status
                .read()
                .unwrap_or_else(|error| error.into_inner()),
            WorkerStatus::Idle
        ));
        assert_eq!(actor.platforms["a"].len(), 1);

        // 已经在队列里，不重复入队
        assert_eq!(actor.recover_pending(), 0);
        assert_eq!(actor.platforms["a"].len(), 1);
    }

    /// 正在录制的房间不能被恢复逻辑误伤（`push_back` 的 Working 守卫）。
    #[tokio::test]
    async fn recover_pending_does_not_touch_a_working_room() {
        let mut actor = rooms_actor();
        let room = worker(1, "https://a.example/1");
        actor.add(room.clone()).unwrap();
        actor.next("a").unwrap();
        let task = recording_task();
        assert!(room.start_download(task.clone(), &room.monitor_changes()));

        assert_eq!(actor.recover_pending(), 0);
        assert!(matches!(
            &*room
                .downloader_status
                .read()
                .unwrap_or_else(|error| error.into_inner()),
            WorkerStatus::Working(current) if Arc::ptr_eq(current, &task)
        ));
        assert!(actor.platforms["a"].is_empty());
    }

    /// 录制任务 panic 后，supervisor 立刻复位房间并重新排队，不等 `stop()` 的 30 秒超时。
    #[tokio::test]
    async fn a_panicking_recording_is_recovered_without_waiting_for_stop_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        let (uploader, _) = async_channel::bounded(1);
        let monitor = Arc::new(Monitor::new(uploader, Arc::new(Slots::new(1)), pool));
        let (probed, _) = mpsc::unbounded_channel();
        monitor
            .add_plugin(Arc::new(offline_platform("a", probed)))
            .await;
        let room = worker(1, "https://a.example/1");
        monitor.add(room.clone()).await.unwrap();
        assert!(monitor.next("a").await.is_some());

        let task = recording_task();
        assert!(room.start_download(task.clone(), &room.monitor_changes()));
        // 模拟 `start_download_workflow` 持有的完成通知守卫
        let completion = task.completion_guard();
        let recording = tokio::spawn(async move {
            let _completion = completion;
            panic!("录制任务 panic");
        });

        tokio::time::timeout(
            Duration::from_secs(1),
            supervise_recording(Arc::clone(&monitor), room.clone(), recording),
        )
        .await
        .expect("panic 后应立刻复位，不应等满 stop 的 30 秒");

        assert!(matches!(
            *room
                .downloader_status
                .read()
                .unwrap_or_else(|error| error.into_inner()),
            WorkerStatus::Idle
        ));
        assert!(monitor.next("a").await.is_some(), "恢复后应重新排队");
    }

    /// 未开播的检测结束就归还下载池槽位，不带着它睡过检测间隔（默认 30 s）：
    /// 只剩一个空闲槽位时，每个平台的监控循环都还能轮到检测
    #[tokio::test]
    async fn an_offline_probe_returns_the_download_slot_before_sleeping() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        let (uploader, _) = async_channel::bounded(1);
        let monitor = Arc::new(Monitor::new(uploader, Arc::new(Slots::new(1)), pool));
        let (probed_tx, mut probed) = mpsc::unbounded_channel();
        for name in ["a", "b"] {
            monitor
                .add_plugin(Arc::new(offline_platform(name, probed_tx.clone())))
                .await;
        }
        monitor.add(worker(1, "https://a.example/1")).await.unwrap();
        monitor.add(worker(2, "https://b.example/2")).await.unwrap();

        let mut seen = HashSet::new();
        while seen.len() < 2 {
            let url = tokio::time::timeout(Duration::from_secs(5), probed.recv())
                .await
                .expect("两个平台都应在一个检测间隔内轮到检测")
                .unwrap();
            seen.insert(url);
        }
    }

    /// 检测期间被暂停（界面暂停、Fleet 节点启动时恢复暂停状态）的房间，检测报开播也不开录
    #[tokio::test]
    async fn a_room_paused_during_its_live_check_does_not_start_recording() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        let (uploader, _) = async_channel::bounded(1);
        let monitor = Arc::new(Monitor::new(
            uploader,
            Arc::new(Slots::new(1)),
            pool.clone(),
        ));
        let (probing, mut probed) = mpsc::unbounded_channel();
        let gate = Arc::new(tokio::sync::Notify::new());
        monitor
            .add_plugin(Arc::new(GatedPlatform {
                probing,
                gate: gate.clone(),
            }))
            .await;
        // 场次记录挂在直播间行上：没有这一行，开场次失败，看不出有没有开录
        sqlx::query("INSERT INTO livestreamers (id, url, remark) VALUES (1, ?, 'gated')")
            .bind("https://gated.example/1")
            .execute(&pool)
            .await
            .unwrap();
        let room = worker(1, "https://gated.example/1");
        monitor.add(room.clone()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), probed.recv())
            .await
            .expect("房间应当开始检测")
            .unwrap();

        // 与 `toggle_pause` 对检测中（Pending）房间的做法一致
        room.change_status(Stage::Download, WorkerStatus::Pause)
            .await;
        monitor.make_waker(room.id()).await;
        gate.notify_one();
        tokio::time::sleep(Duration::from_millis(300)).await;

        assert!(matches!(
            *room
                .downloader_status
                .read()
                .unwrap_or_else(|error| error.into_inner()),
            WorkerStatus::Pause
        ));
        let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM stream_sessions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(sessions, 0, "没有开场次，也就没有开录");
        assert!(probed.try_recv().is_err(), "暂停的房间不再被检测");
    }

    /// 每次检测都报开播的平台，数检测次数
    struct AlwaysLive {
        probes: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl LivePlugin for AlwaysLive {
        fn name(&self) -> &'static str {
            "always"
        }

        fn matches(&self, url: &str) -> bool {
            url.starts_with("https://always.example/")
        }

        async fn check_stream(&self, request: LiveRequest) -> LiveResult<LiveStatus> {
            self.probes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let stream = serde_json::from_value(serde_json::json!({
                "name": "always", "url": request.url, "title": "t", "date": "2026-01-01T00:00:00Z",
                "live_cover_url": "", "raw_stream_url": "http://127.0.0.1:9/x.flv", "platform": "always",
                "stream_headers": {}, "suffix": "flv", "danmaku": null, "downloader_hint": "StreamGears",
                "runtime_options": null,
            }))
            .unwrap();
            Ok(LiveStatus::Live { stream })
        }
    }

    /// 开播了但建场次记录失败（磁盘满、直播间行已被删）：等下一个检测间隔再检测。
    /// 立刻重新检测的话，只剩这一个房间时会零间隔地反复请求平台接口。
    #[tokio::test]
    async fn a_failed_session_insert_waits_for_the_next_check() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        // 不插直播间行：场次记录挂在它上面，开场次必然失败
        let (uploader, _) = async_channel::bounded(1);
        let monitor = Arc::new(Monitor::new(uploader, Arc::new(Slots::new(1)), pool));
        let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        monitor
            .add_plugin(Arc::new(AlwaysLive {
                probes: probes.clone(),
            }))
            .await;
        monitor
            .add(worker(1, "https://always.example/1"))
            .await
            .unwrap();

        let probed = || probes.load(std::sync::atomic::Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(5), async {
            while probed() == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("房间应当开始检测");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(probed(), 1, "建场次失败后应等一个检测间隔（30 s）再检测");
    }

    /// A pause can return after its stop timeout while the old task is still in a
    /// platform recheck. Its eventual completion must not overwrite a new task.
    #[tokio::test]
    async fn finishing_a_stopped_recording_does_not_replace_its_resumed_task() {
        use crate::server::core::download_manager::DownloadManager;
        use crate::server::core::downloader::DownloaderType;
        use crate::server::services::streamers::toggle_pause;
        use axum::body::{Body, Bytes};
        use axum::http::StatusCode;
        use axum::routing::get;
        use biliup::downloader::live::LiveStream;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Notify;

        struct RecheckingPlatform {
            first: LiveStream,
            resumed: LiveStream,
            calls: AtomicUsize,
            rechecking: mpsc::UnboundedSender<()>,
            release_old: Arc<Notify>,
        }

        #[async_trait]
        impl LivePlugin for RecheckingPlatform {
            fn name(&self) -> &'static str {
                "resume-gated"
            }
            fn matches(&self, url: &str) -> bool {
                url.starts_with("https://resume-gated.example/")
            }
            async fn check_stream(&self, _: LiveRequest) -> LiveResult<LiveStatus> {
                match self.calls.fetch_add(1, Ordering::SeqCst) {
                    0 => Ok(LiveStatus::Live {
                        stream: Box::new(self.first.clone()),
                    }),
                    1 => {
                        self.rechecking.send(()).unwrap();
                        self.release_old.notified().await;
                        Ok(LiveStatus::Offline)
                    }
                    _ => Ok(LiveStatus::Live {
                        stream: Box::new(self.resumed.clone()),
                    }),
                }
            }
        }

        let _role = crate::server::fleet::ha::test_guard().await;
        let dir = tempfile::tempdir().unwrap();
        let pool = ConnectionManager::new_pool(dir.path().join("data.sqlite3").to_str().unwrap())
            .await
            .unwrap();
        let (resumed_tx, mut resumed_rx) = mpsc::unbounded_channel();
        let release_resumed = Arc::new(Notify::new());
        let finish_response = release_resumed.clone();
        let app = axum::Router::new()
            .route("/first.flv", get(|| async { StatusCode::NOT_FOUND }))
            .route(
                "/resumed.flv",
                get(move || {
                    resumed_tx.send(()).unwrap();
                    let finish_response = finish_response.clone();
                    async move {
                        Body::from_stream(futures::stream::once(async move {
                            finish_response.notified().await;
                            Ok::<Bytes, std::io::Error>(Bytes::new())
                        }))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let cdn = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let room_url = "https://resume-gated.example/1";
        sqlx::query("INSERT INTO livestreamers (id, url, remark) VALUES (1, ?, 'resume-gated')")
            .bind(room_url)
            .execute(&pool)
            .await
            .unwrap();
        let make_stream = |path: &str| -> LiveStream {
            serde_json::from_value(serde_json::json!({
                "name": "resume-gated", "url": room_url, "title": "t", "date": "2026-01-01T00:00:00Z",
                "live_cover_url": "", "raw_stream_url": format!("http://{address}/{path}.flv"), "platform": "resume-gated",
                "stream_headers": {}, "suffix": "flv", "danmaku": null, "downloader_hint": "StreamGears", "runtime_options": null
            })).unwrap()
        };
        let (rechecking_tx, mut rechecking_rx) = mpsc::unbounded_channel();
        let release_old = Arc::new(Notify::new());
        let config = Config {
            downloader: Some(DownloaderType::Mesio),
            event_loop_interval: 3600,
            ..Config::default()
        };
        let managers = Arc::new(DownloadManager::new(
            config.pool1_size,
            config.pool2_size,
            pool,
        ));
        let plugin = Arc::new(RecheckingPlatform {
            first: make_stream("first"),
            resumed: make_stream("resumed"),
            calls: AtomicUsize::new(0),
            rechecking: rechecking_tx,
            release_old: release_old.clone(),
        });
        managers.add_plugin(plugin.clone()).await;
        let mut streamer = worker(1, room_url).live_streamer.clone();
        streamer.filename_prefix = Some(
            dir.path()
                .join("resume-gated%Y-%m-%dT%H_%M_%S")
                .to_string_lossy()
                .into_owned(),
        );
        managers
            .add_room(Worker::new(
                streamer,
                None,
                Arc::new(RwLock::new(config)),
                Default::default(),
            ))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), rechecking_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let room = managers.get_room_by_id(1).await.unwrap();
        let old_task = match &*room.downloader_status.read().unwrap() {
            WorkerStatus::Working(task) => task.clone(),
            other => panic!("old recording should be rechecking while Working, got {other:?}"),
        };
        // SQLite runs on background threads and does not follow Tokio's clock.
        // Settle its initialization before advancing only the stop timeout.
        tokio::time::timeout(Duration::from_secs(5), old_task.settle_recorder())
            .await
            .expect("old recorder initialization should finish before advancing time");

        // Use the production pause API and its real stop timeout. Do not resume
        // until that API has returned, matching sequential browser operations.
        let pausing = tokio::spawn({
            let managers = managers.clone();
            async move { toggle_pause(&managers, 1).await.unwrap() }
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while !matches!(
                *room
                    .downloader_status
                    .read()
                    .unwrap_or_else(|error| error.into_inner()),
                WorkerStatus::Pause
            ) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("pause API should publish Pause before waiting for stop");
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(31)).await;
        pausing.await.unwrap();
        tokio::time::resume();
        assert!(matches!(
            *room
                .downloader_status
                .read()
                .unwrap_or_else(|error| error.into_inner()),
            WorkerStatus::Pause
        ));

        toggle_pause(&managers, 1).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), resumed_rx.recv())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "explicit resume should start its HTTP request: status={:?}, probes={}, occupied={}",
                    *room.downloader_status.read().unwrap_or_else(|error| error.into_inner()),
                    plugin.calls.load(Ordering::SeqCst),
                    managers.download_pool_occupied(),
                )
            })
            .expect("the resumed HTTP handler should report its request");
        let resumed_task = match &*room.downloader_status.read().unwrap() {
            WorkerStatus::Working(task) => task.clone(),
            other => panic!("resumed recording should be Working, got {other:?}"),
        };
        assert!(!Arc::ptr_eq(&old_task, &resumed_task));
        assert_eq!(
            managers.download_pool_occupied(),
            2,
            "both workflows are still alive"
        );

        release_old.notify_one();
        tokio::time::timeout(Duration::from_secs(10), old_task.stop())
            .await
            .unwrap()
            .unwrap();
        let after_old_finished = room.downloader_status.read().unwrap().clone();
        let kept_resumed_task = matches!(&after_old_finished, WorkerStatus::Working(task) if Arc::ptr_eq(task, &resumed_task));
        let stopping_resumed = tokio::spawn(async move { resumed_task.stop().await });
        tokio::task::yield_now().await;
        release_resumed.notify_one();
        tokio::time::timeout(Duration::from_secs(10), stopping_resumed)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        managers.del_room(1).await;
        cdn.abort();
        assert!(
            kept_resumed_task,
            "old workflow overwrote the resumed task: {after_old_finished:?}"
        );
    }

    /// M12：同 id 的房间重复添加只留一份，不重复入队、不返回重复 URL。
    #[test]
    fn adding_the_same_room_twice_keeps_a_single_entry() {
        let mut actor = rooms_actor();
        let room = worker(1, "https://a.example/1");
        let plugin = actor.add(room.clone()).expect("首次添加应返回插件");
        let again = actor.add(room.clone()).expect("重复添加应返回已绑定的插件");
        assert!(Arc::ptr_eq(&plugin, &again));
        assert_eq!(actor.get_all().len(), 1);
        assert_eq!(
            actor.platform_urls("a"),
            vec!["https://a.example/1".to_string()]
        );
        // 队列里只有一份：取一次后就没有了
        assert!(actor.next("a").is_some());
        assert!(actor.next("a").is_none());
    }

    /// M10：显式 shutdown 停掉 Actor，之后再加房间拿不到回复；
    /// Drop 不再 spawn、不 panic，在没有运行时上下文的线程里 drop 也安全。
    #[tokio::test]
    async fn monitor_shutdown_stops_the_actor_and_drop_stays_safe() {
        let dir = tempfile::tempdir().unwrap();
        let pool = ConnectionManager::new_pool(dir.path().join("data.sqlite3").to_str().unwrap())
            .await
            .unwrap();
        let (up_tx, _up_rx) = async_channel::bounded(16);
        let monitor = Arc::new(Monitor::new(up_tx, Arc::new(Slots::new(1)), pool));
        let (probed, _) = mpsc::unbounded_channel();
        monitor
            .add_plugin(Arc::new(OfflinePlatform {
                name: "a",
                probed,
                panic_on_matches: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            }))
            .await;
        monitor.shutdown().await;
        assert!(
            matches!(
                monitor.add(worker(1, "https://a.example/1")).await,
                Err(AddRoomError::ActorUnavailable)
            ),
            "Actor 已退出，再加房间应拿不到回复"
        );
        // 最后一个 Arc 在没有 Tokio 运行时上下文的线程里 drop：Drop 里
        // 不能有 tokio::spawn / await，否则这里会 panic。
        let monitor = Arc::try_unwrap(monitor).expect("测试里不应再有别的 Arc 持有 Monitor");
        std::thread::spawn(move || drop(monitor))
            .join()
            .expect("在非运行时线程里 drop Monitor 不应 panic");
    }

    /// I6：`check_stream` 挂死时 60 秒超时，下载槽位归还、房间放回队列重新检测。
    #[tokio::test]
    async fn a_hung_live_check_times_out_and_frees_the_download_slot() {
        use crate::server::core::download_manager::DownloadManager;

        let dir = tempfile::tempdir().unwrap();
        let pool = ConnectionManager::new_pool(dir.path().join("data.sqlite3").to_str().unwrap())
            .await
            .unwrap();
        let managers = Arc::new(DownloadManager::new(1, 1, pool));
        let (probed_tx, mut probed) = mpsc::unbounded_channel();
        managers
            .add_plugin(Arc::new(StuckCheckPlatform { probed: probed_tx }))
            .await;
        let streamer = worker(1, "https://stuck-check.example/1")
            .live_streamer
            .clone();
        managers
            .add_room(Worker::new(
                streamer,
                None,
                Arc::new(RwLock::new(Config::default())),
                Default::default(),
            ))
            .await
            .unwrap();
        // 等第一次检测真正卡进 check_stream（已占槽位）
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), probed.recv())
                .await
                .unwrap(),
            Some("https://stuck-check.example/1".to_string())
        );
        assert_eq!(managers.download_pool_occupied(), 1);
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(61)).await;
        // advance 只推进时钟、唤醒到期的定时器，不保证后台监控任务已经跑完
        // 超时分支（drop 槽位）——让它几个调度轮次；槽位真泄漏时循环跑完
        // 仍为 1，断言一样会失败。
        for _ in 0..10 {
            if managers.download_pool_occupied() == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            managers.download_pool_occupied(),
            0,
            "检测超时后下载槽位必须归还，不能永久泄漏"
        );
        // 房间已放回队列：再过一个检测间隔会重新轮到检测
        tokio::time::advance(Duration::from_secs(31)).await;
        let mut reprobed = None;
        for _ in 0..10 {
            if let Ok(url) = probed.try_recv() {
                reprobed = Some(url);
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            reprobed,
            Some("https://stuck-check.example/1".to_string()),
            "超时后房间应放回队列、下一轮重新检测"
        );
        tokio::time::resume();
    }

    /// I6：`batch_check` 挂死时 60 秒超时并回退逐间检测，而不是冻结整平台。
    #[tokio::test]
    async fn a_hung_batch_check_times_out_and_falls_back_to_per_room_checks() {
        let dir = tempfile::tempdir().unwrap();
        let pool = ConnectionManager::new_pool(dir.path().join("data.sqlite3").to_str().unwrap())
            .await
            .unwrap();
        let (up_tx, _up_rx) = async_channel::bounded(16);
        let monitor = Arc::new(Monitor::new(up_tx, Arc::new(Slots::new(1)), pool));
        let plugin: Arc<dyn LivePlugin + Send + Sync> = Arc::new(StuckBatchPlatform);
        monitor.add_plugin(plugin.clone()).await;
        let room = worker(1, "https://stuck-batch.example/1");
        let _ = monitor.add(room.clone()).await;
        tokio::time::pause();
        let verdict = tokio::spawn({
            let monitor = monitor.clone();
            let plugin = plugin.clone();
            async move {
                monitor
                    .batch_verdict("stuck-batch", &plugin, &room, 30)
                    .await
            }
        });
        tokio::time::advance(Duration::from_secs(61)).await;
        assert!(
            matches!(verdict.await.unwrap(), BatchVerdict::Fallback),
            "批量检测超时应回退逐间检测"
        );
        tokio::time::resume();
    }

    // ===== 查询失败：可见状态 / 有界退避 / 绝不当成下播 =====

    use crate::server::core::live_capability::{ProbeFaultKind, backoff_multiplier};

    /// 造一个「一个房间 + 一个可切换错误/成功的插件」的监控器，直接调 `check_next_room`，
    /// 不睡真实时间：退避结论看返回值，状态结论看 `Worker`。
    async fn flaky_monitor(
        platform: &'static str,
        error: Option<&'static str>,
    ) -> (
        Arc<Monitor>,
        Arc<Worker>,
        Arc<FlakyPlatform>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        let (uploader, _) = async_channel::bounded(1);
        let monitor = Arc::new(Monitor::new(uploader, Arc::new(Slots::new(4)), pool));
        let (plugin, _probed) = FlakyPlatform::new(platform, error);
        let plugin = Arc::new(plugin);
        monitor.add_plugin(plugin.clone()).await;
        let room = worker(1, &format!("https://{platform}.example/room-42"));
        monitor.add(room.clone()).await.unwrap();
        (monitor, room, plugin, dir)
    }

    /// 直接驱动探测循环直到累计失败达到 `want` 次，返回自己观察到的等待时长。
    ///
    /// `monitor.add()` 会同时启动后台监控任务，它和这里共用同一个房间与同一个失败计数器：
    /// 谁抢到这一轮都走完全相同的 `check_next_room`。所以这里断言的是一组与调度无关的
    /// 不变量（总数、上限、至少退过一次），而不是某一轮的先后顺序。
    /// 精确的 1x→2x→4x→8x 倍率表由 `live_capability` 的纯函数测试确定性覆盖。
    async fn drive_until_failures(
        monitor: &Arc<Monitor>,
        room: &Arc<Worker>,
        platform: &'static str,
        plugin: &Arc<FlakyPlatform>,
        want: u32,
    ) -> Vec<u64> {
        let mut seen = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while room.probe_failures() < want && std::time::Instant::now() < deadline {
            if let Some(wait) = monitor.check_next_room(platform, plugin.clone()).await {
                seen.push(wait.as_secs());
            }
            tokio::task::yield_now().await;
        }
        seen
    }

    /// 抖音这类「平台能力不可用」的失败：必须变成用户可见状态（连续次数 + 原因 + 建议），
    /// 有界退避（封顶 8x interval），并且**绝不**被当成下播（不动暂停、不建场次）。
    #[tokio::test]
    async fn a_capability_unavailable_probe_is_visible_and_backs_off_without_declaring_offline() {
        let (monitor, room, plugin, _dir) = flaky_monitor(
            "Douyin",
            Some(
                "抖音解析能力不可用：本地风控签名(ABogus)与随机指纹生成已因合规移除；当前无合法公开/授权替代链，不能伪造请求成功。请配置官方授权凭证或改用受支持平台。",
            ),
        )
        .await;
        let seen = drive_until_failures(&monitor, &room, "Douyin", &plugin, 5).await;

        assert_eq!(room.probe_failures(), 5, "每次失败都要计数");
        // 退避确实生效（观察到比 1x 更长的等待），且封顶在 8x interval（30 * 8 = 240）
        assert!(
            seen.iter().any(|wait| *wait > 30),
            "连续失败必须退避，实际观察到 {seen:?}"
        );
        assert!(
            seen.iter().all(|wait| *wait <= 30 * 8),
            "退避必须有上限（≤ 8x interval），实际观察到 {seen:?}"
        );
        let fault = room.probe_fault().expect("失败必须带可见原因");
        assert_eq!(fault.kind, ProbeFaultKind::CapabilityUnavailable);
        assert!(fault.message.contains("抖音直播"), "{}", fault.message);
        assert!(
            fault
                .hint
                .as_deref()
                .is_some_and(|hint| hint.contains("B 站")),
            "能力不可用必须给出可执行建议：{:?}",
            fault.hint
        );
        assert!(room.probe_since_ms().is_some(), "失败时间要能被界面显示");
        // 查询失败不是下播：房间仍在监控（Idle），没有被暂停，也没有建任何场次。
        assert!(matches!(
            *room
                .downloader_status
                .read()
                .unwrap_or_else(|error| error.into_inner()),
            WorkerStatus::Idle
        ));
        let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM stream_sessions")
            .fetch_one(&monitor.pool)
            .await
            .unwrap();
        assert_eq!(sessions, 0, "查询失败绝不能建场次（既不录也不判下播）");
    }

    /// 成功一次（哪怕结论是「未开播」）就清零失败计数与退避，界面回到正常状态。
    #[tokio::test]
    async fn a_successful_probe_clears_the_failure_state_and_the_backoff() {
        let (monitor, room, plugin, _dir) = flaky_monitor("Bilibili", Some("网络不可达")).await;
        drive_until_failures(&monitor, &room, "Bilibili", &plugin, 3).await;
        assert!(room.probe_failures() >= 3, "失败应被累计");
        assert!(
            backoff_multiplier(room.probe_failures()) > 1,
            "退避应已生效"
        );

        // 切到「探测成功但未开播」：这是权威的未开播结论，必须清掉失败状态。
        *plugin.error.write().unwrap() = None;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut last_wait = None;
        while room.probe_failures() > 0 && std::time::Instant::now() < deadline {
            if let Some(wait) = monitor.check_next_room("Bilibili", plugin.clone()).await {
                last_wait = Some(wait.as_secs());
            }
            tokio::task::yield_now().await;
        }
        // 未开播是「查询成功」：失败状态必须整体清空（这条与调度无关）
        assert_eq!(room.probe_failures(), 0, "成功后失败计数必须归零");
        assert!(room.probe_fault().is_none());
        assert!(room.probe_since_ms().is_none());
        // 自己驱动到的那一轮应回到 1x interval（30 s）；被后台任务抢走时不作要求
        if let Some(wait) = last_wait {
            assert_eq!(wait, 30, "成功后应回到 1x interval，而不是继续退避");
        }
    }

    /// 瞬时失败与能力不可用都要退避，但性质不同（界面文案与处理方式不同）。
    #[tokio::test]
    async fn transient_errors_are_classified_apart_from_capability_limits() {
        let (monitor, room, plugin, _dir) =
            flaky_monitor("Huya", Some("error sending request")).await;
        let seen = drive_until_failures(&monitor, &room, "Huya", &plugin, 1).await;
        assert!(
            seen.iter().all(|wait| *wait <= 30 * 8),
            "瞬时失败同样受 8x 上限约束：{seen:?}"
        );
        let fault = room.probe_fault().unwrap();
        assert_eq!(fault.kind, ProbeFaultKind::Transient);
        assert!(fault.message.contains("查询失败"), "{}", fault.message);
        assert!(!fault.message.contains("下播"), "文案不得把失败说成下播");
    }
}
