use crate::server::common::live_image::{spawn_avatar_download, spawn_cover_download};
use crate::server::common::recording_policy;
use crate::server::common::sync::SyncSession;
use crate::server::common::throughput::{RateMeter, Sampler};
use crate::server::common::upload::UploaderMessage;
use crate::server::common::util::FileValidator;
use crate::server::core::downloader::cover_downloader;
use crate::server::core::downloader::ws_expire::resolve_ws_expire_override;
use crate::server::core::downloader::{
    DanmakuClient, DownloadStatus, DownloaderRuntime, SegmentEvent, SegmentInfo,
};
use crate::server::core::live::{danmaku_client, downloader_runtime, live_request};
use crate::server::core::monitor::Monitor;
use crate::server::errors::{AppError, AppResult};
use crate::server::fleet::ha::UnitOutput;
use crate::server::infrastructure::context::{Context, Stage};
use crate::server::infrastructure::models::hook_step::process;
use crate::server::infrastructure::models::live_streamer::ffmpeg_args;
use crate::server::workbench::index;
use crate::server::workbench::recorder::{
    ClosedSegment, RecorderHandle, SessionRecorder, SessionTarget,
};
use crate::server::workbench::retention::Retention;
use async_channel::Sender;
use biliup::downloader::live::{LivePlugin, LiveStatus, LiveStream, strip_ws_expire_override};
use biliup::downloader::preview::PreviewHub;
use danmaku_client::DanmakuEvent;
use error_stack::{Report, ResultExt};
use futures::FutureExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, Notify, broadcast};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

// Configuration and retry policy
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub max_attempts: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl RetryPolicy {
    pub fn exponential(max_attempts: u32) -> Self {
        Self {
            max_attempts,
            base_delay: Duration::from_millis(100),
            max_delay: Duration::from_secs(30),
        }
    }
}

/// 分段事件处理器
pub struct SegmentEventProcessor {
    channel: Option<Sender<SegmentInfo>>,
    uploader: Sender<UploaderMessage>,
    ctx: Context,
    file_validator: FileValidator,
    output: UnitOutput,
    sent: Arc<AtomicUsize>,
    processing_failed: Arc<AtomicBool>,
    processing: Vec<tokio::task::JoinHandle<()>>,
    last_processing: Option<futures::future::Shared<futures::future::BoxFuture<'static, ()>>>,
    /// 积压告警的节流状态（见 [`warn_upload_backlog`]）。
    backlog_warn: Arc<BacklogWarnState>,
    /// 积压重报的墙钟任务（M15）：没有新分段也要按 10 分钟节奏亮出来。
    backlog_ticker: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for SegmentEventProcessor {
    fn drop(&mut self) {
        if let Some(ticker) = self.backlog_ticker.take() {
            ticker.abort();
        }
    }
}

impl SegmentEventProcessor {
    /// 创建处理器
    pub fn new(uploader: Sender<UploaderMessage>, ctx: Context) -> Self {
        Self {
            channel: None,
            uploader,
            file_validator: FileValidator::new(
                ctx.config().filtering_threshold * 1000 * 1000,
                true,
            )
            .with_retention(Retention::without_delay(ctx.pool().clone())),
            ctx,
            output: UnitOutput::default(),
            sent: Arc::new(AtomicUsize::new(0)),
            processing_failed: Arc::new(AtomicBool::new(false)),
            processing: Vec::new(),
            last_processing: None,
            backlog_warn: Arc::new(BacklogWarnState::default()),
            backlog_ticker: None,
        }
    }

    /// 录完的分段数与交给投稿流程的分段数
    pub fn output(&self) -> UnitOutput {
        UnitOutput {
            seen: self.output.seen,
            sent: self.sent.load(Ordering::Acquire),
        }
    }

    /// Finish checks before session hooks/automatic clips inspect completed
    /// recordings. The bounded drain keeps a failed recording local and marks
    /// the session so downloaded hooks are not run against an unchecked file.
    pub(crate) async fn finish_processing(&mut self) -> bool {
        let finish = async {
            for task in self.processing.drain(..) {
                if let Err(e) = task.await {
                    error!(error = %e, "录制分段音频检查任务异常退出，保留原片");
                    self.processing_failed.store(true, Ordering::Release);
                }
            }
        };
        if tokio::time::timeout(Duration::from_secs(120), finish)
            .await
            .is_err()
        {
            error!("等待已结束分段的音频检查超过 120 秒，取消尚未完成的检查并保留原片");
            for task in &self.processing {
                task.abort();
            }
            for task in self.processing.drain(..) {
                let _ = task.await;
            }
            self.processing_failed.store(true, Ordering::Release);
        }
        !self.processing_failed.load(Ordering::Acquire)
    }

    /// 这个分段交给 [`Self::process`] 后会不会被过滤删除。
    pub fn will_discard(&self, path: &Path) -> bool {
        self.file_validator.will_delete(path)
    }

    /// 处理分段事件。`settled`：录制器处理完这次关段（过滤删除要等它）。
    pub fn process(
        &mut self,
        mut event: SegmentInfo,
        settled: impl Future<Output = ()> + Send + 'static,
    ) -> AppResult<()> {
        self.output.seen += 1;
        // 验证文件有效性
        let settled = settled.boxed().shared();
        let protected =
            crate::server::common::processing::masking::masking_required(
                &self.ctx.config(),
                &self.ctx.live_streamer().override_cfg,
            ) || crate::server::common::processing::requires_masking(
                self.ctx
                    .live_streamer()
                    .segment_processor
                    .as_deref()
                    .unwrap_or_default(),
            ) || crate::server::common::processing::masking::is_unmasked(&event.prev_file_path);
        // A filtered segment can still be kept by a marker/retention pin. Check
        // its audio before retention decides whether to retain or delete it.
        let filtered = !protected && self.file_validator.will_delete(&event.prev_file_path);
        self.file_validator
            .validate_without_size(&event.prev_file_path)?;
        if protected || self.ctx.live_streamer().segment_processor.as_ref().is_some_and(|steps| steps.iter().any(|s| matches!(s, crate::server::infrastructure::models::hook_step::HookStep::Render { .. }))) {
            event.ready = Some(crate::server::core::downloader::SegmentReady(
                settled.clone(),
            ));
        }

        if filtered {
            self.spawn_audio_check(event, settled, None);
            return Ok(());
        }

        // 上一轮 process_with_upload 可能因上传失败提前返回，UActor 已 drop rx，
        // 这里挂着的 tx 是死的；丢弃后下面会重建一条新的管道。
        if let Some(tx) = &self.channel
            && tx.is_closed()
        {
            warn!(
                url = self.ctx.live_streamer().url,
                "upload channel closed by uploader, reopening"
            );
            self.channel = None;
            // 旧通道已死，跟着它跑的 ticker 也没有意义了。
            if let Some(ticker) = self.backlog_ticker.take() {
                ticker.abort();
            }
        }

        let tx = match &self.channel {
            None => {
                // 不设上限：投稿流程可能整场都轮不到上传槽位（槽位由别的房间整场占着），
                // 有界通道满了 `force_send` 会挤掉最早的分段，那一段就再也不会投稿或后处理
                let (tx, rx) = async_channel::unbounded();

                // 发送到上传器
                let res = self
                    .uploader
                    .force_send(UploaderMessage::segment_event(rx.clone(), self.ctx.clone()))
                    .change_context(AppError::Custom("Failed to send to uploader".to_string()))?;
                if let Some(prev) = res {
                    warn!(SegmentEvent = ?prev, "replace an existing message in the channel");
                }

                // M15：积压重报不能只靠分段到达驱动——上传停滞时往往也没有新分段。
                // 墙钟 ticker 与分段路径共用同一个节流状态，不会双报。
                self.backlog_ticker = Some(spawn_backlog_warner(
                    self.backlog_warn.clone(),
                    tx.clone(),
                    self.ctx.live_streamer().url.clone(),
                    BACKLOG_WARN_TICK,
                ));

                self.channel = Some(tx.clone());
                tx
            }
            Some(tx) => tx.clone(),
        };
        if protected {
            tx.force_send(event)
                .change_context(AppError::Custom("Failed to send to buffer".to_string()))?;
            self.sent.fetch_add(1, Ordering::Release);
            // 通道是无界的（有界会挤掉分段），代价是上传长时间停滞时队列与内存一起涨。
            // 到阈值就把积压亮出来，别等内存耗尽才发现。
            warn_upload_backlog(&self.backlog_warn, &tx, &self.ctx.live_streamer().url);
        } else {
            // Independent of the uploader's login/slot availability, and off
            // the downloader's synchronous segment callback.
            self.spawn_audio_check(event, settled, Some(tx));
        }

        Ok(())
    }

    fn spawn_audio_check(
        &mut self,
        event: SegmentInfo,
        settled: futures::future::Shared<futures::future::BoxFuture<'static, ()>>,
        output: Option<Sender<SegmentInfo>>,
    ) {
        // Preserve recording order even if recorder barriers settle together.
        let previous = self.last_processing.take();
        let (completion, completed) = tokio::sync::oneshot::channel::<()>();
        self.last_processing = Some(
            async move {
                let _ = completed.await;
            }
            .boxed()
            .shared(),
        );
        self.processing.retain(|task| !task.is_finished());
        let ctx = self.ctx.clone();
        let failed = self.processing_failed.clone();
        let sent = self.sent.clone();
        let backlog_warn = self.backlog_warn.clone();
        self.processing.push(tokio::spawn(async move {
            if let Some(previous) = previous {
                previous.await;
            }
            settled.await;
            if let Err(e) =
                crate::server::common::upload::prepare_segment_audio(&ctx, &event.prev_file_path)
                    .await
            {
                failed.store(true, Ordering::Release);
                error!(file = ?event.prev_file_path, error = %e,
                    "分段音频检查或修复失败，保留原片并阻止投稿和后处理");
                let _ = completion.send(());
                return;
            }
            if let Some(output) = output {
                if output.send(event).await.is_ok() {
                    sent.fetch_add(1, Ordering::Release);
                    // 普通分段走的是这条路径，积压告警不能只覆盖 protected 分支。
                    warn_upload_backlog(&backlog_warn, &output, &ctx.live_streamer().url);
                } else {
                    failed.store(true, Ordering::Release);
                    warn!("分段音频检查已完成，但投稿管道关闭，保留检查后的本地录像");
                }
            } else if sole_session_content(&ctx, &event.prev_file_path).await {
                // 碎片过滤只能丢弃「本场还有别的内容」的分段。
                // 若这是本场唯一产出的录像，删掉就等于整场什么都没留下——
                // 本地录屏工具的默认行为不能是「录完即删」，用户没要求清理就不能清。
                info!(
                    file = ?event.prev_file_path,
                    "分段小于碎片过滤阈值，但这是本场唯一内容，保留不删"
                );
            } else {
                let paths = crate::server::common::upload::segment_paths(&event);
                let refs: Vec<_> = paths.iter().map(std::path::PathBuf::as_path).collect();
                let retention = Retention::without_delay(ctx.pool().clone());
                if let Err(e) = crate::server::workbench::retention::remove(&retention, &refs).await
                {
                    failed.store(true, Ordering::Release);
                    error!(file = ?event.prev_file_path, error = %e,
                    "音频检查完成后碎片过滤失败，保留录像并跳过后处理");
                }
            }
            let _ = completion.send(());
        }));
    }
}

/// 这条分段是不是它所在场次**唯一**保留的内容。
///
/// 碎片过滤（小于 `filtering_threshold` 的文件）本意是丢弃断流残片，但只看单文件
/// 大小无法区分「残片」与「整场就录了这么点」：短直播、低码率、刚开播几秒就下播都会
/// 只产出一条小文件，直接删掉等于整场录制凭空消失。删除前问一次本场是否还有别的
/// 内容，没有就保留。
///
/// 查询失败时按「不是唯一」返回——与保留策略里「数据库出错时保留文件」相反，
/// 这里返回 false 会让调用方走原有删除分支，但那条分支里的 `retention::remove`
/// 自己会因为查不到记录而拒删并返回错误，最终文件仍然保留。
async fn sole_session_content(ctx: &Context, path: &std::path::Path) -> bool {
    let path = path.to_string_lossy().into_owned();
    let row: Option<(i64, i64)> = sqlx::query_as(
        "SELECT session_id, id FROM segments WHERE path = ?
         AND state IN ('recording', 'finished', 'missing', 'pending_delete')
         ORDER BY id DESC LIMIT 1",
    )
    .bind(&path)
    .fetch_optional(ctx.pool())
    .await
    .ok()
    .flatten();
    let Some((session_id, seg_id)) = row else {
        return false;
    };
    let others: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM segments WHERE session_id = ? AND id <> ?
         AND state IN ('recording', 'finished', 'missing', 'pending_delete')",
    )
    .bind(session_id)
    .bind(seg_id)
    .fetch_one(ctx.pool())
    .await
    .unwrap_or(1);
    others == 0
}

/// 正在录制的直播间的主播名、封面与头像地址，供界面透出。
///
/// 只放在内存里，随下载任务消亡；每次 `check_stream` 拿到新的流信息就刷新一遍。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveMedia {
    pub streamer_name: Option<String>,
    pub cover_url: Option<String>,
    pub avatar_url: Option<String>,
}

/// 正在录制的那一路流的来源：平台名与 CDN 直链。供浏览器直连模式（`preview_transport = direct`）
/// 判定能力、下发直链；随每次 `check_stream` 刷新（换直链 / 重试后是新的）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveSource {
    pub platform: String,
    pub url: String,
    /// 拉这条直链所需的请求头（Referer / UA 等）。转播要把它们原样交给 FFmpeg，
    /// 部分平台（抖音、虎牙）少了 Referer 会直接 403。
    pub headers: std::collections::HashMap<String, String>,
}

impl LiveSource {
    pub fn from_stream(stream: &LiveStream) -> Self {
        Self {
            platform: stream.platform.clone(),
            url: stream.raw_stream_url.clone(),
            headers: stream.stream_headers.clone(),
        }
    }
}

impl LiveMedia {
    pub fn from_stream(stream: &LiveStream) -> Self {
        let non_empty = |s: &str| (!s.trim().is_empty()).then(|| s.to_string());
        Self {
            streamer_name: non_empty(&stream.name),
            cover_url: non_empty(&stream.live_cover_url),
            avatar_url: stream.avatar_url.as_deref().and_then(non_empty),
        }
    }
}

/// 每路直播同时允许的预览连接数（固定槽位；满了新打开的预览挤掉最早的一条，自动重连的返回 429）。
///
/// 与前端监视器的默认同屏路数无关：监视器每路占其对应直播间的一个连接。
pub const PREVIEW_MAX_SUBSCRIBERS_PER_ROOM: usize = 4;

/// 单场录制允许积压多少个待上传分段后开始告警。通道本身仍然无界（见 `SegmentEventProcessor::process`），
/// 这里只负责在内存被吃光之前把「上传停滞」亮到日志里。
const UPLOAD_BACKLOG_WARN: usize = 200;

/// 积压告警的节流判断：按“跨越水位”而不是“恰好等于阈值”判断。
///
/// 旧实现是“先 `send` 再读 `tx.len()`，长度恰好等于 200/300/400 才告警”：
/// `send` 与 `len()` 之间上传端可能已消费掉分段，恰好顶到阈值的这一次就可能
/// 被漏掉，之后没有新分段到来就永远没人知道。改成：积压超过上次已告警的水位
/// 就告警（每多 100 段自然跨越一次，不会刷屏）；积压回落到阈值以下后清零，
/// 下一次重新越过再告警；积压一直停在阈值以上、没有新分段时，每 10 分钟重报一次。
fn should_warn_upload_backlog(
    backlog: usize,
    warned_level: usize,
    warned_at: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    if backlog < UPLOAD_BACKLOG_WARN {
        return false;
    }
    if backlog > warned_level {
        return true;
    }
    warned_at.is_some_and(|at| now.duration_since(at) >= UPLOAD_BACKLOG_REWARN_AFTER)
}

/// 积压告警超过阈值后多久没新提醒就重报一次（仍超阈值、无新分段时也亮出来）。
const UPLOAD_BACKLOG_REWARN_AFTER: Duration = Duration::from_secs(10 * 60);

/// 墙钟 ticker 的检查间隔（M15）：比 10 分钟的重报窗口细，保证到点就能报出来，
/// 又不会让空闲房间产生无意义的日志。
const BACKLOG_WARN_TICK: Duration = Duration::from_secs(60);

/// 积压告警的节流状态，随 [`SegmentEventProcessor`] 走，场次结束即丢弃。
///
/// 水位与时间必须在同一把锁里，`warn_upload_backlog` 的判断与记录才能整体原子：
/// 以前分开放 `AtomicUsize` + `Mutex<Option<Instant>>`，最坏情况是把新水位配上旧
/// 时间（或反过来），水位已经推进到 300、时间还是上一轮告警的，后面的重报窗口
/// 就跟着错位。
#[derive(Debug, Default)]
struct BacklogWarnState {
    warned: std::sync::Mutex<Warned>,
}

/// 受 [`BacklogWarnState`] 保护的告警水位与时间。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Warned {
    /// 上次告警时的积压段数；积压回落到阈值以下后清零。
    level: usize,
    /// 上次告警的时间。
    at: Option<std::time::Instant>,
}

/// 启动墙钟重报任务（M15）。间隔可注入，便于测试用短 tick 验证行为。
fn spawn_backlog_warner(
    state: Arc<BacklogWarnState>,
    tx: Sender<SegmentInfo>,
    url: String,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        // 落后时只补一次：重报节奏按墙钟走，不补发一串陈旧的告警。
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            warn_upload_backlog(&state, &tx, &url);
        }
    })
}

/// 两条入队路径（受保护分段与普通分段）和墙钟 ticker 共用：积压到阈值就打一条 warn。
///
/// 判断与「记录本次告警」在同一把锁里完成，否则分段路径和 ticker 同时越过阈值时
/// 会各打一条。积压回落到阈值以下时同时清掉水位与时间，下一轮重新越过才算新告警。
fn warn_upload_backlog(state: &BacklogWarnState, tx: &Sender<SegmentInfo>, url: &str) {
    let Some(backlog) = record_backlog_warn(state, tx.len(), std::time::Instant::now()) else {
        return;
    };
    warn!(
        url,
        backlog, "投稿队列积压：上传已停滞，分段会一直留在内存里"
    );
}

/// [`warn_upload_backlog`] 的判定 + 记录部分：返回 `Some(积压段数)` 表示这次该打日志。
///
/// 水位与时间在**同一把锁**里读改写，所以同一水位 / 同一时刻的并发判定会被这把锁串行化，
/// 不会各打一条；回落时两者也不会只清一半。但不同 backlog 水位的并发调用仍可能各自告警——
/// 水位上升就告警是设计（代表停滞在加重），不是重复告警。抽出来是为了让测试能直接驱动它，
/// 不必依赖日志捕获。
fn record_backlog_warn(
    state: &BacklogWarnState,
    backlog: usize,
    now: std::time::Instant,
) -> Option<usize> {
    let mut warned = state
        .warned
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if backlog < UPLOAD_BACKLOG_WARN {
        *warned = Warned::default();
        return None;
    }
    if !should_warn_upload_backlog(backlog, warned.level, warned.at, now) {
        return None;
    }
    *warned = Warned {
        level: backlog,
        at: Some(now),
    };
    Some(backlog)
}

/// 下载任务
pub struct DownloadTask {
    token: CancellationToken,
    /// 录制工作流终态信号：一次 cancel 唤醒所有等待者，后续 waiter 立即通过。
    /// 取代原 Notify::notify_one（permit 只唤醒一个，重复/并发 stop 会卡满 30s）。
    done: CancellationToken,
    downloader: DownloaderRuntime,
    sync_session: Option<Arc<Mutex<SyncSession>>>,
    /// 写盘速率表；各下载器拿它的计数器句柄累加，采样任务随 `execute` 启停。
    meter: Arc<RateMeter>,
    media: std::sync::RwLock<LiveMedia>,
    /// 当前拉的那条直链与平台名，随 `check_stream` 刷新
    source: std::sync::RwLock<LiveSource>,
    /// 直播预览 hub，寿命与本任务相同：跨分段、跨断流重试都是同一个。
    preview: PreviewHub,
    /// 实时弹幕广播：弹幕客户端每解出一条就 `send` 一份给预览播放器；
    /// 平台没有弹幕实现（`stream.danmaku` 为 None）时为 `None`。
    danmaku_tx: Option<broadcast::Sender<DanmakuEvent>>,
    /// 追加 `expire=0` 的网宿直链探测通过、下载器却一个字节没拿到就失败过：
    /// 本任务余下的拉流不再追加，直接用原直链（stream-gears 有自己的首连兜底，不受影响）。
    ws_expire_rejected: AtomicBool,
    audio_processing_failed: Arc<AtomicBool>,
    #[cfg(test)]
    recorder_handle: std::sync::RwLock<Option<RecorderHandle>>,
}

/// 每路实时弹幕广播的槽位数；掉队的订阅者跳过丢掉的那几条继续收，不断开。
pub const DANMAKU_BROADCAST_CAPACITY: usize = 256;

/// 录制工作流结束时（正常返回或 panic 展开）通知 [`DownloadTask::stop`]：
/// 没有它，panic 路径会跳过收尾的通知，`stop()` 要等满 30 秒超时，
/// supervisor 复位房间也跟着延迟。
/// 用 CancellationToken 的广播 cancel：多个并发/重复 `stop()` 都能被同一次
/// 完成信号唤醒，不存在 notify_one 只放一个 permit 的遗漏。
pub(crate) struct CompletionGuard(CancellationToken);

impl Drop for CompletionGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl DownloadTask {
    /// 覆盖录制工作流的完成通知，见 [`CompletionGuard`]。
    pub(crate) fn completion_guard(&self) -> CompletionGuard {
        CompletionGuard(self.done.clone())
    }

    pub fn new(downloader: DownloaderRuntime, stream: &LiveStream) -> Self {
        let sync_session = matches!(&downloader, DownloaderRuntime::Sync(_))
            .then(|| Arc::new(Mutex::new(SyncSession::default())));
        let preview = preview_hub_for(&downloader);
        let danmaku_tx = stream
            .danmaku
            .as_ref()
            .map(|_| broadcast::channel(DANMAKU_BROADCAST_CAPACITY).0);
        Self {
            token: CancellationToken::new(),
            done: CancellationToken::new(),
            downloader,
            sync_session,
            meter: Arc::new(RateMeter::new()),
            media: std::sync::RwLock::new(LiveMedia::from_stream(stream)),
            source: std::sync::RwLock::new(LiveSource::from_stream(stream)),
            preview,
            danmaku_tx,
            ws_expire_rejected: AtomicBool::new(false),
            audio_processing_failed: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            recorder_handle: Default::default(),
        }
    }

    #[cfg(test)]
    pub(crate) async fn settle_recorder(&self) {
        let handle = self
            .recorder_handle
            .read()
            .unwrap()
            .clone()
            .expect("the recording should already have started its recorder");
        handle.settled().await;
    }

    /// 当前正在录制的那条流的平台名与 CDN 直链。
    pub fn live_source(&self) -> LiveSource {
        self.source
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// 本任务的直播预览 hub。
    pub fn preview(&self) -> &PreviewHub {
        &self.preview
    }

    /// 这一路有没有弹幕客户端（平台实现了弹幕且该流带弹幕源）。
    pub fn danmaku_available(&self) -> bool {
        self.danmaku_tx.is_some()
    }

    /// 订阅实时弹幕；没有弹幕客户端的平台返回 `None`。
    pub fn subscribe_danmaku(&self) -> Option<broadcast::Receiver<DanmakuEvent>> {
        self.danmaku_tx.as_ref().map(|tx| tx.subscribe())
    }

    /// 最近一个滑动窗口内的写盘速率（字节/秒）。
    ///
    /// 边录边传与 yt-dlp 的字节不经过计数器，报告 `None` 而不是一个恒为 0 的假数。
    pub fn bytes_per_sec(&self) -> Option<u64> {
        match &self.downloader {
            DownloaderRuntime::Sync(_) | DownloaderRuntime::YtDlp(_) => None,
            _ => self.meter.bytes_per_sec(),
        }
    }

    /// 本任务的写盘速率表（测试里用来喂采样）。
    #[cfg(test)]
    pub(crate) fn rate_meter(&self) -> &RateMeter {
        &self.meter
    }

    /// 当前直播间的平台主播名、封面与头像地址。
    pub fn live_media(&self) -> LiveMedia {
        self.media
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn refresh_media(&self, ctx: &Context, stream: &LiveStream) {
        *self
            .source
            .write()
            .unwrap_or_else(|error| error.into_inner()) = LiveSource::from_stream(stream);
        let media = LiveMedia::from_stream(stream);
        let previous = self
            .media
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let changed = previous.avatar_url != media.avatar_url;
        let cover_changed = previous.cover_url != media.cover_url;
        if changed {
            spawn_avatar_download(
                ctx.live_streamer().id,
                media.avatar_url.clone(),
                ctx.live_streamer().url.clone(),
            );
        }
        if cover_changed {
            spawn_cover_download(
                ctx.live_streamer().id,
                media.cover_url.clone(),
                ctx.live_streamer().url.clone(),
            );
        }
        *self
            .media
            .write()
            .unwrap_or_else(|error| error.into_inner()) = media;
    }

    pub(self) async fn execute(
        self: &Arc<Self>,
        ctx: &Context,
        sender: Sender<UploaderMessage>,
        plugin: Arc<dyn LivePlugin + Send + Sync>,
        rooms_handle: Arc<Monitor>,
    ) -> AppResult<()> {
        // 无论正常返回还是 panic，`stop()` 都能立刻拿到完成通知。
        // panic 会跳过函数末尾的收尾，没有这个 guard 就要白等 30 秒超时。
        let _completion = self.completion_guard();
        // 速率采样任务与本次录制同寿命，句柄 drop 时随之停止
        let _sampler = Sampler::spawn(self.meter.clone());
        // 重试配置
        let mut retry_count = 0;
        let max_retries = 3; // 最大重试次数
        let base_delay = Duration::from_secs(2); // 基础延迟时间（2秒）
        let max_delay = Duration::from_secs(ctx.config().delay); // 最大延迟时间（60秒）
        let url = ctx.live_streamer().url.clone();
        let mut stream = ctx.live_stream().clone();
        let filename_prefix = ctx
            .live_streamer()
            .filename_prefix
            .clone()
            .or_else(|| ctx.config().filename_prefix.clone());
        // 切片工作台的场次 / 分段记录，与本次下载任务同寿命；下面提前返回时 drop 也会收尾。
        // 媒体字节经过本进程写盘的下载器边写边建关键帧索引，其余的关段后扫盘
        let live_index = matches!(
            self.downloader,
            DownloaderRuntime::StreamGears(_) | DownloaderRuntime::Mesio(_)
        )
        .then(index::live::spawn);
        let workbench = SessionRecorder::spawn(
            ctx.pool().clone(),
            SessionTarget {
                session_id: ctx.id(),
                streamer_id: ctx.live_streamer().id,
                bytes: match &self.downloader {
                    DownloaderRuntime::Sync(_) | DownloaderRuntime::YtDlp(_) => None,
                    _ => Some(self.meter.counter()),
                },
            },
            live_index,
        );
        #[cfg(test)]
        {
            *self.recorder_handle.write().unwrap() = Some(workbench.handle());
        }
        let danmaku_client = danmaku_client(
            stream.danmaku.as_ref(),
            filename_prefix.as_deref(),
            &stream.name,
            self.danmaku_tx.clone(),
        );
        // 启动弹幕客户端
        if let Some(ref client) = danmaku_client {
            // 启动弹幕下载逻辑
            info!("Starting danmaku client for stream: {}", url);
            // 弹幕是附带的：起不来（如插件接受、弹幕端不认的房间地址）也照常录像。
            // 用 `?` 直接返回会跳过下面的收尾，房间不再交回监控循环，直到重启都不会被检测
            if let Err(e) = client.download().await {
                error!(url = url, error = ?e, "弹幕客户端启动失败，本场只录像不录弹幕");
            }
        }

        if let Some(session) = &self.sync_session {
            let mut session = session.lock().await;
            session.set_recorder(workbench.handle());
            session.set_retention(Retention::after_upload(ctx.pool().clone(), &ctx.config()));
        }

        // 初始化组件
        let mut processor = SegmentEventProcessor::new(sender, ctx.clone());
        // 边录边传：记录已确认分 P 数，只有真正推进投稿才算“有进展”。
        // 否则持续性错误（如 cookie 失效、preupload 被拒）会在直播中零延迟热循环。
        let mut last_committed = match &self.sync_session {
            Some(session) => session.lock().await.committed_parts(),
            None => 0,
        };
        // 上一轮结束时已产出的分段数。yt-dlp 命中 --download-archive 时会以 exit 0
        // 直接跳过、一个文件都不产出，却仍返回 StreamEnded；只看状态会把这种
        // “什么都没下到”当成进展，于是 0 延迟无限重试同一个视频。
        let mut last_seen = processor.output().seen;
        crate::server::fleet::ha::unit_started(ctx);
        let result = loop {
            // 创建守卫确保清理
            // 创建事件处理器
            // 执行下载
            let bytes_before = self.meter.counter().total();
            let components = {
                let attempt = self.download(
                    &mut processor,
                    ctx.clone(),
                    danmaku_client.clone(),
                    &stream,
                    workbench.handle(),
                );
                // 一主一备模式 2：备机接手了主机断网期间中断过的这一段，停掉这次拉流（没有配对时不会就绪）
                let stop = crate::server::fleet::ha::stop_requested(ctx);
                tokio::pin!(attempt, stop);
                tokio::select! {
                    biased;
                    components = &mut attempt => components,
                    () = &mut stop => {
                        info!(url = url, "一主一备：备机已接手这个房间，主机停止这次拉流");
                        if let Err(e) = self.downloader.stop().await {
                            warn!(url = url, error = ?e, "停止拉流失败");
                        }
                        attempt.await
                    }
                }
            };
            if !matches!(self.downloader, DownloaderRuntime::StreamGears(_))
                && ws_expire_override_failed(
                    &stream.raw_stream_url,
                    &components,
                    self.meter.counter().total() > bytes_before,
                )
                && !self.ws_expire_rejected.swap(true, Ordering::Relaxed)
            {
                warn!(
                    url = url,
                    "追加 expire=0 的直链没拉到数据，本次录制余下的拉流改用原直链"
                );
            }

            // 失败原因只藏在结束时的 Debug 输出里会让用户以为下载器“什么都没做”
            // （典型：边录边传缺少上传模板、cookie 失效）。
            if let Err(e) = &components {
                error!(url = url, error = ?e, "下载流程出错");
            }
            crate::server::fleet::events::recording_finished(ctx, &components, &self.token);
            info!("initialize_components completed: {url}");

            if self.token.is_cancelled() {
                info!(url = url, "task is cancelled");
                break components;
            }
            // 磁盘满不是瞬态错误：退避重试只会反复创建分段与场次，继续往满盘上写。
            // 结束本场次，把房间交回监控循环；用户清理磁盘后由正常检测重新拉起。
            if is_disk_full_failure(&components) {
                error!(
                    url = url,
                    "磁盘空间不足，结束本次录制，等待清理磁盘后重新检测"
                );
                break components;
            }
            // Playlist/RSS discovery selects one video before constructing this
            // downloader. Finish that VOD session instead of reusing its frozen
            // URL for the next selected entry (and starving the upload queue).
            if matches!(&stream.runtime_options,
                Some(biliup::downloader::live::RuntimeOptions::YtDlp(options)) if !options.is_live)
                && matches!(&components, Ok(DownloadStatus::StreamEnded))
            {
                break components;
            }
            // 检查流状态。复检挂死时不能留在循环里等下一次复检：录制任务本身
            // 不退出，`stop()` 只等 30 秒就放弃，下载槽位会永久泄漏。
            // 超时后直接结束本场次，把房间交回监控循环。
            match tokio::time::timeout(
                crate::server::core::monitor::PLUGIN_CHECK_TIMEOUT,
                plugin.check_stream(live_request(ctx.worker())),
            )
            .await
            {
                Ok(Ok(LiveStatus::Live {
                    stream: next_stream,
                })) => {
                    stream = *next_stream;
                    self.refresh_media(ctx, &stream);
                    info!(
                        url = url,
                        "Stream is still live, preparing to retry. attempt: {}", retry_count
                    );
                    // 边录边传只有分 P 有实际推进才重置退避。管线的多数失败路径
                    // （空流、分段过小）返回 Ok(StreamEnded)，不能以 Ok/Err 判断；
                    // 否则拉流持续失败会零延迟重跑登录、preupload。
                    // 非边录边传：仅在分段成功或干净结束时立即续录；DownloadStatus::Error
                    // 必须走指数退避，避免仍在直播时 0ns 热循环（issue #1682）。
                    // 另外要求本轮真的产出了新分段：yt-dlp 被 archive 跳过时同样是
                    // StreamEnded，但没有任何文件落盘，必须按失败计数以结束循环。
                    let seen_now = processor.output().seen;
                    let produced = seen_now > last_seen;
                    last_seen = seen_now;
                    let progressed = match &self.sync_session {
                        Some(session) => {
                            let committed = session.lock().await.committed_parts();
                            let progressed = committed > last_committed;
                            last_committed = committed;
                            progressed
                        }
                        None => produced && download_attempt_progressed(&components),
                    };
                    if progressed {
                        retry_count = 0;
                    } else {
                        retry_count += 1;
                    }
                    // yt-dlp 一个文件都没产出却报 StreamEnded，说明这个列表里已经没有
                    // 可下载的新视频（archive 命中 / 格式不可用），继续重试只会空转，
                    // 把房间交回监控循环按 checker_sleep 再轮询。
                    if !produced
                        && matches!(self.downloader, DownloaderRuntime::YtDlp(_))
                        && matches!(&components, Ok(DownloadStatus::StreamEnded))
                    {
                        info!(url = url, "yt-dlp 无新内容可下载，结束本次轮询");
                        break components;
                    }
                }
                Ok(Ok(LiveStatus::Offline)) => {
                    retry_count += 1;
                    // 继续循环，重新执行下载
                    info!(url = url, "Stream went offline, stopping download");
                }
                Ok(Err(e)) => {
                    retry_count += 1;
                    // 继续循环，重新执行下载
                    warn!(
                        url = url,
                        "Failed to check stream status: {:?}, stopping download", e
                    );
                }
                Err(_) => {
                    error!(
                        url = url,
                        "开播复检超时（{} 秒），结束本场次，把房间交回监控循环",
                        crate::server::core::monitor::PLUGIN_CHECK_TIMEOUT.as_secs()
                    );
                    break components;
                }
            }

            // 复检开播期间被停止（暂停、删除房间、退出）：stop 时没有在跑的拉流可停，
            // 这里再开一次的话会一直录到分段结束甚至直播结束
            if self.token.is_cancelled() {
                info!(url = url, "task is cancelled");
                break components;
            }

            // 录制策略：条件已不成立就不再续录，把房间交回监控循环。
            // 少了这一步，下载器按边界收尾后循环会立刻重开一段，等于策略形同虚设。
            // 每轮都重新判定，对齐 Python 版每轮 `run()` 前重新调用 `should_record()`。
            //
            // 放在 check_stream 之后有两个原因：用得到刚刷新的房间标题；且能同时覆盖
            // 探测失败的分支——那条路径只加重试计数，否则会带着已失效的策略绕回去重录。
            if let Some(rejection) =
                recording_policy::reject_before_record(ctx.live_streamer(), &stream.title)
            {
                info!(url = url, reason = %rejection, "停止录制");
                break components;
            }

            if retry_count >= max_retries {
                warn!(
                    url = url,
                    "Maximum retry attempts ({}) reached, stopping", max_retries
                );
                break components;
            }

            info!(
                url = url,
                "preparing to retry. Attempt: {}/{}",
                retry_count + 1,
                max_retries
            );

            // 计算指数退避延迟: delay = base_delay * 2^retry_count（成功分段时为 0）
            let delay = retry_delay(retry_count, base_delay, max_delay);

            info!("Retrying download in {:?}...", delay);
            tokio::select! {
                () = self.token.cancelled() => {
                    info!(url = url, "task is cancelled");
                    break components;
                }
                () = tokio::time::sleep(delay) => {}
            }
            if crate::server::fleet::ha::yield_recording(ctx) {
                info!(url = url, "一主一备：备机已接手这个房间，主机不续录");
                break components;
            }
        };
        // 异步清理任务
        if let Some(client) = danmaku_client.clone()
            && let Err(e) = client.stop().await
        {
            error!("Error stopping danmaku client: {}", e);
        }
        let ended_at = chrono::Utc::now().timestamp();
        // 场次的 ended_at 要在房间交回监控循环之前写好，很快再开播时才能接上这一场
        if tokio::time::timeout(Duration::from_secs(30), workbench.finish())
            .await
            .is_err()
        {
            warn!(url = url, "切片工作台场次收尾超时，转入后台完成");
        }
        let checked = processor.finish_processing().await;
        ctx.download_end.finish(ended_at, checked);
        if !checked {
            self.audio_processing_failed.store(true, Ordering::Release);
            warn!(
                url = url,
                "部分录制分段音频检查失败；失败分段已保留且未进入投稿或后处理"
            );
        }
        if let Some(session) = &self.sync_session {
            if let Err(error) =
                crate::server::common::sync::finish_downloaded_session(session, ctx).await
            {
                error!(%error, "边录边传下载结束钩子失败，保留文件");
            }
        } else if processor.channel.is_none() && super::downloaded::configured(ctx) {
            // A session with no eligible segments still has one completion hook.
            let (tx, rx) = async_channel::unbounded();
            drop(tx);
            if let Err(error) = processor
                .uploader
                .send(UploaderMessage::segment_event(rx, ctx.clone()))
                .await
            {
                error!(%error, "下载结束钩子无法入队");
            }
        }
        crate::server::fleet::ha::unit_ended(ctx, processor.output());
        if crate::server::fleet::ha::auto_clip_allowed(ctx) {
            crate::server::auto_clip::runner::session_finished(
                ctx.pool(),
                &ctx.config(),
                ctx.live_streamer(),
                ctx.id(),
            );
        }
        // 清理资源
        // 确保状态更新和资源清理
        rooms_handle.wake_download(ctx.worker(), self).await;
        info!("Download task completed: {:?}", result);
        Ok(())
    }

    async fn download(
        &self,
        processor: &mut SegmentEventProcessor,
        ctx: Context,
        danmaku_client: Option<Arc<dyn DanmakuClient + Send + Sync>>,
        stream: &LiveStream,
        workbench: RecorderHandle,
    ) -> AppResult<DownloadStatus> {
        workbench.run_started();
        // 写盘前先看一眼剩余空间：磁盘满时 FLV 以前会把写盘失败伪装成 StreamEnded
        // 并 0 延迟重试（I1 已修），但没必要等它写到一半才发现。分段创建时
        // （`LifecycleFile::create`）还会再查一次，覆盖录制中途切段的情况。
        // 查询失败不拦录制；低于底线时由重试循环直接结束本次场次。
        // M16：边录边传的分段写在 sync_save_dir（未配置时是 temp 临时目录），
        // 探工作目录 "." 所在的盘没有意义，要探实际写盘的那块盘。
        let disk_probe_dir = if matches!(self.downloader, DownloaderRuntime::Sync(_)) {
            sync_probe_dir(&ctx.config())
        } else {
            PathBuf::from(".")
        };
        ensure_disk_space(&disk_probe_dir)?;
        // 获取配置和主播信息
        let streamer = ctx.live_streamer();
        let mut download_config = ctx.download_config(stream);
        if crate::server::common::processing::masking::masking_required(
            &ctx.config(),
            &streamer.override_cfg,
        ) || crate::server::common::processing::requires_masking(
            streamer.segment_processor.as_deref().unwrap_or_default(),
        ) {
            // Put a durable raw marker in the basename before any byte is written.
            // A crash/restart or later config change must not make a `.part` raw
            // recording eligible for HA recovery uploads.
            let prefix = download_config
                .recorder
                .filename_prefix
                .as_deref()
                .unwrap_or("{streamer}%Y-%m-%dT%H_%M_%S");
            download_config.recorder.filename_prefix = Some(format!("{prefix}.unmasked"));
        }
        // stream-gears 在自己的首连里处理网宿 403，其它下载器拉流前先探一次
        if !matches!(self.downloader, DownloaderRuntime::StreamGears(_)) {
            download_config.url = match strip_ws_expire_override(&download_config.url) {
                Some(original) if self.ws_expire_rejected.load(Ordering::Relaxed) => {
                    original.to_string()
                }
                _ => {
                    resolve_ws_expire_override(download_config.url, &download_config.headers).await
                }
            };
        }
        download_config.bytes_written = self.meter.counter();
        download_config.preview = self.preview.clone();
        download_config.index_tap = workbench.index_tap();
        if let crate::server::core::downloader::DownloaderRuntime::Sync(sync) = &self.downloader {
            if crate::server::common::processing::masking::masking_required(
                &ctx.config(),
                &streamer.override_cfg,
            ) || streamer.segment_processor.as_ref().is_some_and(|steps| {
                steps.iter().any(|s| {
                    matches!(
                        s,
                        crate::server::infrastructure::models::hook_step::HookStep::Render { .. }
                    )
                })
            }) {
                return Err(AppError::Custom(
                    "画面遮挡需要落盘处理，不能与边录边传同时启用；请选择 mesio、stream-gears 或 ffmpeg 下载器".into(),
                ).into());
            }
            info!(
                page_url = streamer.url,
                stream_url = download_config.url,
                platform = stream.platform,
                "开始边录边传，已解析流直链"
            );
            return crate::server::common::sync::run_sync_pipeline(
                sync,
                self.token.clone(),
                &ctx,
                download_config,
                self.sync_session
                    .clone()
                    .expect("sync downloader must have a sync session"),
            )
            .await;
        }

        // 执行下载
        // let hook = processor.create_hook(danmaku_client.clone());
        let hook = |event| {
            match event {
                SegmentEvent::Start { next_file_path } => {
                    workbench.opened(&next_file_path);
                }
                SegmentEvent::Segment(mut event) => {
                    let protect = crate::server::common::processing::masking::masking_required(
                        &ctx.config(),
                        &streamer.override_cfg,
                    ) || crate::server::common::processing::requires_masking(
                        streamer.segment_processor.as_deref().unwrap_or_default(),
                    );
                    // 分段时，获取到的是已下载的文件名
                    // 触发弹幕滚动保存
                    if let Some(ref client) = danmaku_client {
                        let danmaku_file_path = event.prev_file_path.with_extension("xml");
                        match client.rolling(&danmaku_file_path.display().to_string()) {
                            Ok(true) => event.danmaku_file_path = Some(danmaku_file_path),
                            Ok(false) => {}
                            Err(e) => error!("Danmaku rolling error: {}", e),
                        }
                    }
                    // Rename the actual closed file before enqueueing it. A failed
                    // processor/restart must never leave raw media at a normal
                    // uploadable filename. All disk downloaders share this hook.
                    let quarantined = if protect {
                        match crate::server::common::processing::masking::quarantine(
                            &event.prev_file_path,
                        ) {
                            Ok(path) => {
                                event.prev_file_path = path;
                                true
                            }
                            Err(e) => {
                                error!(path = ?event.prev_file_path, error = %e, "无法隔离未遮挡录像，本段停止投稿");
                                false
                            }
                        }
                    } else {
                        true
                    };
                    workbench.closed(
                        &event.prev_file_path,
                        ClosedSegment {
                            duration_ms: event
                                .duration_secs
                                .filter(|d| d.is_finite() && *d > 0.0)
                                .map(|d| (d * 1000.0).round() as u64),
                            bytes: event.size_bytes,
                            danmaku_path: event.danmaku_file_path.clone(),
                            discard: processor.will_discard(&event.prev_file_path),
                        },
                    );
                    // 异步处理事件
                    // let processor = processor.clone();
                    if quarantined && let Err(e) = processor.process(event, workbench.settled()) {
                        error!("Failed to process segment event: {}", e);
                    }
                }
            }
        };

        // 拉流前的探测（网宿 expire=0）期间可能已被停止：下载器还没启动，stop 停不到它
        if self.token.is_cancelled() {
            return Ok(DownloadStatus::StreamEnded);
        }

        info!(
            page_url = streamer.url,
            stream_url = download_config.url,
            platform = stream.platform,
            suffix = download_config.suffix,
            "开始下载，已解析流直链"
        );

        let result = self
            .downloader
            .download(Box::new(hook), download_config)
            .await
            .change_context(AppError::Custom("Failed to download segment".into()))?;

        // 处理结果
        info!(url=streamer.url,result=?result, "finished downloading");
        Ok(result)
    }

    pub(crate) async fn stop(&self) -> AppResult<()> {
        // 仅发出取消信号并更新状态
        // 如果底层下载函数不支持取消，这里不能真正中断正在进行的下载
        self.token.cancel();
        // “等任务退出”和“报告 stop 的错误”分开：`downloader.stop()` 出错也不能
        // 跳过 30 秒的完成等待，否则调用方已把状态改成 Idle/Pause，底层任务却还
        // 在跑，恢复后新旧两个写者会短暂共存、按同一文件名模板写盘。
        let stop_result = self.downloader.stop().await;
        // 清理设总时限：取消已传导到录制阶段，正常应很快退出；
        // 边录边传会继续把已录分段传完并投稿，可能远超 30 秒，让它在后台收尾即可，
        // 不能让 stop 无限挂起拖住整个 worker。
        if tokio::time::timeout(Duration::from_secs(30), self.done.cancelled())
            .await
            .is_err()
        {
            warn!("等待下载任务退出超时（30 秒），任务将在后台完成收尾，继续关闭流程");
        }
        stop_result
    }
}

/// 按下载器类型建预览 hub：媒体字节经过本进程写盘的（stream-gears / mesio）能旁路；
/// 子进程直接落盘的，以及边录边传，明确标为不可预览并给出原因，界面据此禁用按钮。
fn preview_hub_for(downloader: &DownloaderRuntime) -> PreviewHub {
    match downloader {
        DownloaderRuntime::StreamGears(_) | DownloaderRuntime::Mesio(_) => {
            PreviewHub::new(PREVIEW_MAX_SUBSCRIBERS_PER_ROOM)
        }
        DownloaderRuntime::Ffmpeg(_) => {
            PreviewHub::unavailable("ffmpeg 子进程直接写盘，媒体数据不经过 biliup，无法预览")
        }
        DownloaderRuntime::StreamLink(_) => {
            PreviewHub::unavailable("streamlink 子进程直接写盘，媒体数据不经过 biliup，无法预览")
        }
        DownloaderRuntime::YtDlp(_) => PreviewHub::unavailable(
            "yt-dlp / ytarchive 子进程直接写盘，媒体数据不经过 biliup，无法预览",
        ),
        DownloaderRuntime::Sync(_) => PreviewHub::unavailable("边录边传走投稿管线，不提供预览"),
    }
}

/// Whether a finished download attempt counts as progress for live-retry backoff.
///
/// Successful segment completion and a clean stream end may retry immediately
/// while the room is still live. Errors (and download `Err`s) must not reset the
/// counter — otherwise still-Live rooms spam `Retrying download in 0ns...`.
fn download_attempt_progressed(result: &AppResult<DownloadStatus>) -> bool {
    matches!(
        result,
        Ok(DownloadStatus::SegmentCompleted) | Ok(DownloadStatus::StreamEnded)
    )
}

/// 用追加 `expire=0` 的网宿直链拉流（探测已通过）却没写出任何字节就失败：
/// 说明网宿对下载器的请求与对 HEAD 探测的判断不一致，不能再信探测结果。
fn ws_expire_override_failed(
    stream_url: &str,
    result: &AppResult<DownloadStatus>,
    wrote_bytes: bool,
) -> bool {
    strip_ws_expire_override(stream_url).is_some()
        && !wrote_bytes
        && !download_attempt_progressed(result)
}

/// 边录边传写盘的目录：配了 `sync_save_dir` 就用它，未配置时是
/// `temp_dir/biliup-sync/worker-{id}`（见 `common::sync`），探父目录即可
/// （同盘）。与 [`crate::server::workbench::retention`] 的 sync 目录取法一致。
fn sync_probe_dir(config: &crate::server::config::Config) -> PathBuf {
    match &config.sync_save_dir {
        Some(dir) if !dir.trim().is_empty() => PathBuf::from(dir),
        _ => std::env::temp_dir().join("biliup-sync"),
    }
}

/// 开录前检查剩余空间。查询失败（权限、非本地盘等）不拦录制；
/// 低于硬底线时映射为可识别的 [`AppError::DiskFull`]：磁盘满不是网络抖动，
/// 重试循环据此直接结束本次场次，不再反复构造下载器、往满盘上写分段。
fn ensure_disk_space(dir: &Path) -> AppResult<()> {
    biliup::downloader::util::ensure_recording_space(dir).map_err(|error| {
        let message = error.to_string();
        if biliup::downloader::util::is_disk_full(&error) {
            Report::new(AppError::DiskFull(message))
        } else {
            Report::new(AppError::Custom(message))
        }
    })
}

/// 本次尝试是否因磁盘满失败。
///
/// 错误链里既可能是上层直接给出的 [`AppError::DiskFull`]，也可能是下载器
/// `change_context` 之后仍留在帧里的 `io::Error`（分段边界检查、`flush` 失败），
/// 所以两种都要认。
fn is_disk_full_failure(result: &AppResult<DownloadStatus>) -> bool {
    let Err(report) = result else {
        return false;
    };
    if matches!(
        report.downcast_ref::<AppError>(),
        Some(AppError::DiskFull(_))
    ) {
        return true;
    }
    report.frames().any(|frame| {
        frame
            .downcast_ref::<std::io::Error>()
            .is_some_and(biliup::downloader::util::is_disk_full)
            || frame
                .downcast_ref::<biliup::downloader::error::Error>()
                .and_then(biliup::downloader::error::Error::as_io_error)
                .is_some_and(biliup::downloader::util::is_disk_full)
    })
}

/// Exponential backoff delay for the current `retry_count`.
///
/// `retry_count == 0` means "immediate next segment" (Duration::ZERO). Non-zero
/// counts use `base_delay * 2^retry_count`, capped at `max_delay`.
fn retry_delay(retry_count: u32, base_delay: Duration, max_delay: Duration) -> Duration {
    if retry_count == 0 {
        Duration::ZERO
    } else {
        (base_delay.saturating_mul(2_u32.saturating_pow(retry_count))).min(max_delay)
    }
}

/// 按房间配置构造这一场录制用的下载器：下载插件、录制格式，以及只对 ffmpeg 生效的「ffmpeg参数」。
fn room_downloader_runtime(ctx: &Context) -> DownloaderRuntime {
    downloader_runtime(
        ctx.config().downloader,
        ctx.live_stream(),
        ctx.live_streamer().format.as_deref(),
        ctx.config().proxy.as_deref(),
    )
    .with_ffmpeg_args(ffmpeg_args(ctx.live_streamer().opt_args.as_ref()))
}

/// 启动完整下载流程。
///
/// 只能由 `Monitor` 在取得下载池槽位后调用；调用方必须把槽位移动到同一个任务中，
/// 并持有到本函数返回，保证 `pool1_size` 是下载并发的唯一限制。
pub async fn start_download_workflow(
    downloader: Arc<dyn LivePlugin + Send + Sync>,
    ctx: Context,
    sender: Sender<UploaderMessage>,
    rooms_handle: Arc<Monitor>,
    monitor_changes: tokio::sync::watch::Receiver<()>,
    resumed_session: bool,
) {
    let task = Arc::new(DownloadTask::new(
        room_downloader_runtime(&ctx),
        ctx.live_stream(),
    ));
    // 覆盖整个工作流（预处理、录制、收尾）：panic 也要让 `stop()` 立即返回，
    // 否则 supervisor 复位房间前会白等 30 秒。
    let _completion = task.completion_guard();
    if !ctx.worker().start_download(task.clone(), &monitor_changes) {
        if !resumed_session
            && let Err(e) = crate::server::workbench::store::close_session(
                ctx.pool(),
                ctx.id(),
                crate::server::workbench::recorder::now_ms(),
            )
            .await
        {
            error!(e = ?e, "关闭取消启动的场次失败");
        }
        return;
    }

    // 主播头像几乎不变：开播时下载一次存到 data/avatar/，地址没变就不再下载
    spawn_avatar_download(
        ctx.live_streamer().id,
        task.live_media().avatar_url,
        ctx.live_streamer().url.clone(),
    );
    spawn_cover_download(
        ctx.live_streamer().id,
        task.live_media().cover_url,
        ctx.live_streamer().url.clone(),
    );

    tokio::spawn({
        let streamer_info = ctx.streamer_info();
        let live_cover_url = streamer_info.live_cover_path.clone();
        let format_filename = ctx.recorder(streamer_info.clone()).format_filename();
        let client = ctx.stateless_client().client.clone();
        let enabled = ctx
            .config()
            .use_live_cover
            .map(|u| u && !live_cover_url.is_empty())
            .unwrap_or(false);
        async move {
            cover_downloader::download_cover_with(
                &live_cover_url,
                enabled,
                &format_filename,
                client,
            )
            .await
        }
    });

    process(&[], &ctx.live_streamer().preprocessor).await;

    let _ = task.execute(&ctx, sender, downloader, rooms_handle).await;

    if task.audio_processing_failed.load(Ordering::Acquire) {
        error!(
            url = ctx.live_streamer().url,
            "音频检查未能全部完成，跳过场次后处理"
        );
    }
    // The uploader runs the session hook once after all precise segment events
    // have arrived; sync sessions finish theirs in DownloadTask::execute.

    info!(
        "Download workflow completed {} => {:?}",
        ctx.live_streamer().url,
        ctx.status(Stage::Download)
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::errors::AppError;
    use error_stack::Report;

    /// 碎片过滤只能丢「本场还有别的内容」的分段：本场唯一内容必须判 true，否则会误删整场录像。
    #[tokio::test]
    async fn sole_session_content_guards_the_only_recording() {
        use crate::server::config::Config;
        use crate::server::infrastructure::connection_pool::ConnectionManager;
        use crate::server::infrastructure::context::Worker;
        use crate::server::infrastructure::models::live_streamer::LiveStreamer;
        use biliup::downloader::live::DownloaderHint;

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        let streamer = LiveStreamer {
            id: 1,
            url: "https://queue.example/1".to_string(),
            remark: "queue".to_string(),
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
        let worker = Arc::new(Worker::new(
            streamer,
            None,
            Arc::new(std::sync::RwLock::new(Config::default())),
            Default::default(),
        ));
        let stream = LiveStream {
            name: "queue".into(),
            url: "https://queue.example/1".into(),
            title: "t".into(),
            date: chrono::Utc::now(),
            live_cover_url: String::new(),
            avatar_url: None,
            raw_stream_url: "http://127.0.0.1:9/x.flv".into(),
            platform: "queue".into(),
            stream_headers: Default::default(),
            suffix: "flv".into(),
            danmaku: None,
            downloader_hint: DownloaderHint::StreamGears,
            runtime_options: None,
        };
        let ctx = Context::new(1, worker, pool, stream);

        // segments.session_id 有外键，先建两个场次
        for id in [1, 2] {
            sqlx::query("INSERT INTO stream_sessions(id,name,url,title,date,live_cover_path,started_at,ended_at,kind) VALUES(?,'queue','https://queue.example/1','t','2026-12-01','',0,0,'source')")
                .bind(id)
                .execute(ctx.pool()).await.unwrap();
        }

        // 场次 1：只有一条 finished 段（模拟碎片：end_ms=0）——是本场唯一内容
        let only = dir.path().join("only.flv");
        sqlx::query("INSERT INTO segments(session_id,path,container,state,start_ms,end_ms) VALUES(1,?,'flv','finished',0,0)")
            .bind(only.to_string_lossy().as_ref())
            .execute(ctx.pool()).await.unwrap();
        assert!(
            sole_session_content(&ctx, &only).await,
            "本场唯一内容必须保留"
        );

        // 同场再加一条段 → 不再是唯一，可走碎片过滤
        let other = dir.path().join("other.flv");
        sqlx::query("INSERT INTO segments(session_id,path,container,state,start_ms,end_ms) VALUES(1,?,'flv','finished',0,0)")
            .bind(other.to_string_lossy().as_ref())
            .execute(ctx.pool()).await.unwrap();
        assert!(
            !sole_session_content(&ctx, &only).await,
            "本场还有别的内容，不再是唯一"
        );

        // 查不到的路径 → false（交给原删除分支，retention::remove 会拒删）
        assert!(!sole_session_content(&ctx, dir.path().join("missing.flv").as_path()).await);

        // 只有 deleted 段 → false（deleted 不算有效内容）
        let deleted = dir.path().join("deleted.flv");
        sqlx::query("INSERT INTO segments(session_id,path,container,state,start_ms,end_ms) VALUES(2,?,'flv','deleted',0,0)")
            .bind(deleted.to_string_lossy().as_ref())
            .execute(ctx.pool()).await.unwrap();
        assert!(
            !sole_session_content(&ctx, &deleted).await,
            "deleted 段不算本场有效内容"
        );
    }

    /// 追加 `expire=0` 的绕过已移除，任何直链都不再是「待剥离的绕过直链」，
    /// 因此这条重试判定恒为 false（没有「追加过却拉不到数据」的情形需要重试）。
    #[test]
    fn ws_expire_override_never_reports_a_bypass_failure() {
        let with_extra_expire =
            "https://ws1a.douyucdn.cn/live/a.flv?wsAuth=a&expire=300&fcdn=ws&expire=0";
        let original = "https://ws1a.douyucdn.cn/live/a.flv?wsAuth=a&expire=300&fcdn=ws";
        let failed = Ok(DownloadStatus::Error("FFmpeg error: Some(8)".into()));
        let err: AppResult<DownloadStatus> = Err(Report::new(AppError::Unknown));

        for url in [with_extra_expire, original] {
            assert!(!ws_expire_override_failed(url, &failed, false));
            assert!(!ws_expire_override_failed(url, &err, false));
        }
    }

    #[test]
    fn segment_completed_and_stream_ended_count_as_progress() {
        assert!(download_attempt_progressed(&Ok(
            DownloadStatus::SegmentCompleted
        )));
        assert!(download_attempt_progressed(&Ok(
            DownloadStatus::StreamEnded
        )));
    }

    #[test]
    fn download_error_and_err_do_not_count_as_progress() {
        assert!(!download_attempt_progressed(&Ok(DownloadStatus::Error(
            "Streamlink error: Some(1)".into()
        ))));
        assert!(!download_attempt_progressed(&Ok(
            DownloadStatus::Downloading
        )));
        let err: AppResult<DownloadStatus> = Err(Report::new(AppError::Custom("boom".into())));
        assert!(!download_attempt_progressed(&err));
    }

    /// panic 时也要发出完成信号：`stop()` 依赖它，否则要等满 30 秒。
    #[tokio::test]
    async fn a_panicking_scope_still_signals_completion() {
        let done = CancellationToken::new();
        let guard = CompletionGuard(done.clone());
        let worker = tokio::spawn(async move {
            let _guard = guard;
            panic!("模拟模板格式化 panic");
        });
        assert!(worker.await.unwrap_err().is_panic());

        tokio::time::timeout(Duration::from_secs(1), done.cancelled())
            .await
            .expect("panic 时应由 Drop guard 发出完成信号");
    }

    /// BUG-52：完成信号是幂等广播。一次 drop guard（一次 cancel）必须同时唤醒
    /// 多个并发 `stop()` 等待者，并且之后的新 waiter 也立即通过——旧 Notify
    /// 的 notify_one 只留一个 permit，第二个等待者会卡满 30 秒。
    #[tokio::test]
    async fn completion_signal_wakes_all_waiters_and_is_idempotent() {
        let done = CancellationToken::new();
        let guard = CompletionGuard(done.clone());
        let waiter = |d: CancellationToken| tokio::spawn(async move { d.cancelled().await });
        let first = waiter(done.clone());
        let second = waiter(done.clone());

        // 只发一次完成信号（drop guard）
        drop(guard);

        tokio::time::timeout(Duration::from_secs(1), async {
            first.await.expect("第一个等待者应被唤醒");
            second.await.expect("第二个等待者应被同一次信号唤醒");
        })
        .await
        .expect("一次完成信号必须唤醒全部并发等待者");

        // 信号之后的新 waiter 也要立即通过（幂等，不依赖 permit 时序）
        tokio::time::timeout(Duration::from_secs(1), done.cancelled())
            .await
            .expect("完成信号之后的新 waiter 应立即看到终态");
    }

    /// 积压告警按“跨越水位”节流：超过上次已告警的水位就报，同一水位 10 分钟内不重复。
    #[test]
    fn upload_backlog_warnings_fire_when_crossing_a_new_level() {
        let now = std::time::Instant::now();
        let never = None;
        assert!(!should_warn_upload_backlog(0, 0, never, now));
        assert!(!should_warn_upload_backlog(199, 0, never, now));
        // 首次越过 200 告警一次
        assert!(should_warn_upload_backlog(200, 0, never, now));
        assert!(should_warn_upload_backlog(201, 200, Some(now), now));
        // 199↔200 振荡不再反复告警：没超过上次水位就不报
        assert!(!should_warn_upload_backlog(200, 200, Some(now), now));
        assert!(!should_warn_upload_backlog(250, 250, Some(now), now));
        // 积压继续涨到新水位再报
        assert!(should_warn_upload_backlog(300, 250, Some(now), now));
        // 停在同一水位、没有新分段时，10 分钟后重报一次
        assert!(!should_warn_upload_backlog(
            250,
            250,
            Some(now),
            now + Duration::from_secs(9 * 60)
        ));
        assert!(should_warn_upload_backlog(
            250,
            250,
            Some(now),
            now + Duration::from_secs(10 * 60 + 1)
        ));
        // 回落到阈值以下不告警（调用方清零水位，下次重新越过再报）
        assert!(!should_warn_upload_backlog(199, 200, Some(now), now));
    }

    /// M15：没有新分段时，墙钟 ticker 也必须把「仍积压」重报出来，且不刷屏。
    ///
    /// 用状态本身的变化做断言（`warned.at` 被 ticker 推进到新的 now），避免依赖日志捕获。
    #[tokio::test]
    async fn wall_clock_ticker_rewarns_when_no_new_segments_arrive() {
        let state = Arc::new(BacklogWarnState::default());
        let (tx, _rx) = async_channel::unbounded::<SegmentInfo>();
        // 先造出 200 段积压：ticker 之外的分段路径已经报过一次。
        for _ in 0..UPLOAD_BACKLOG_WARN {
            tx.send(placeholder_segment()).await.expect("通道可写");
        }
        warn_upload_backlog(&state, &tx, "test");
        let first = warned_snapshot(&state);
        assert!(first.at.is_some(), "首次越线必须告警");

        // 人为把「上次告警」推到 10 分钟前，模拟长时间停在同一水位。
        set_warned(
            &state,
            first.level,
            Some(std::time::Instant::now() - UPLOAD_BACKLOG_REWARN_AFTER - Duration::from_secs(1)),
        );

        // 启动短 ticker，不产生任何新分段：必须重报一次（warned_at 被刷新到 now 附近）。
        let ticker = spawn_backlog_warner(
            state.clone(),
            tx.clone(),
            "test".to_string(),
            Duration::from_millis(20),
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let refreshed = loop {
            let at = warned_snapshot(&state).at;
            if at.is_some_and(|at| {
                std::time::Instant::now().duration_since(at) < UPLOAD_BACKLOG_REWARN_AFTER
            }) {
                break true;
            }
            if std::time::Instant::now() > deadline {
                break false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        ticker.abort();
        assert!(refreshed, "墙钟 ticker 必须在没有新分段时重报");

        // 重报后立刻再跑多个 tick，不应继续刷屏：warned_at 不再前移。
        let stable = warned_snapshot(&state);
        for _ in 0..5 {
            warn_upload_backlog(&state, &tx, "test");
        }
        assert_eq!(
            warned_snapshot(&state),
            stable,
            "10 分钟窗口内不应重复告警，水位与时间都不动"
        );
    }

    /// 积压回落到阈值以下时，水位与时间一起清空，下一轮越过才算新告警。
    #[test]
    fn backlog_clearing_resets_both_level_and_timestamp() {
        let state = BacklogWarnState::default();
        let (tx, rx) = async_channel::unbounded::<SegmentInfo>();
        for _ in 0..UPLOAD_BACKLOG_WARN {
            tx.try_send(placeholder_segment()).expect("通道可写");
        }
        warn_upload_backlog(&state, &tx, "test");
        let warned = warned_snapshot(&state);
        assert!(warned.level >= UPLOAD_BACKLOG_WARN);
        assert!(warned.at.is_some());

        // 排空后调用一次：两处都该被清掉。用 receiver 把队列读空。
        while rx.try_recv().is_ok() {}
        warn_upload_backlog(&state, &tx, "test");
        assert_eq!(warned_snapshot(&state), Warned::default());
    }

    /// 水位与时间分开存时，并发下会出现「新水位 + 旧时间」或反过来。改成一把锁后
    /// 两个字段永远同进同退：并发调用里最多一次真的告警，记录必然成对更新。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_backlog_warnings_record_level_and_time_together() {
        let state = Arc::new(BacklogWarnState::default());
        let now = std::time::Instant::now();
        // 32 个任务同时对同一个水位判定：只有第一个能记下来。
        let winners: Vec<_> = (0..32)
            .map(|_| {
                let state = state.clone();
                tokio::spawn(async move { record_backlog_warn(&state, 500, now).is_some() })
            })
            .collect();
        let mut warned_times = 0;
        for winner in winners {
            if winner.await.unwrap() {
                warned_times += 1;
            }
        }
        assert_eq!(warned_times, 1, "同一水位同一时刻只能告警一次");
        assert_eq!(
            warned_snapshot(&state),
            Warned {
                level: 500,
                at: Some(now)
            }
        );

        // 并发地「回落」与「越线」：无论顺序如何，两个字段都不会停在半新半旧的状态。
        for _ in 0..50 {
            let low = {
                let state = state.clone();
                tokio::spawn(async move { record_backlog_warn(&state, 10, now) })
            };
            let high = {
                let state = state.clone();
                tokio::spawn(async move { record_backlog_warn(&state, 900, now) })
            };
            low.await.unwrap();
            high.await.unwrap();
            let warned = warned_snapshot(&state);
            assert!(
                warned == Warned::default()
                    || warned
                        == Warned {
                            level: 900,
                            at: Some(now)
                        },
                "水位与时间必须成对出现：{warned:?}"
            );
        }
    }

    /// 回落必须真的把水位带回去：旧实现先 `store(0)` 再锁时间，中间能被别的线程
    /// 读成「水位 0、时间还在」，于是 10 分钟窗口被整段跳过、立刻重报。
    #[test]
    fn falling_below_the_threshold_clears_the_rewarn_window() {
        let state = BacklogWarnState::default();
        let now = std::time::Instant::now();
        assert_eq!(record_backlog_warn(&state, 200, now), Some(200));
        // 窗口内同一水位不重报
        assert_eq!(record_backlog_warn(&state, 200, now), None);
        // 回落到阈值以下：清空
        assert_eq!(record_backlog_warn(&state, 199, now), None);
        assert_eq!(warned_snapshot(&state), Warned::default());
        // 重新越过立刻告警（不受上一轮 10 分钟窗口影响）
        assert_eq!(record_backlog_warn(&state, 200, now), Some(200));
        // 回落之后再涨到更高水位，水位与时间都是新的
        assert_eq!(
            warned_snapshot(&state),
            Warned {
                level: 200,
                at: Some(now)
            }
        );
        assert_eq!(record_backlog_warn(&state, 300, now), Some(300));
        assert_eq!(
            warned_snapshot(&state),
            Warned {
                level: 300,
                at: Some(now)
            }
        );
    }

    /// 停在同一水位超过重报窗口：只更新记录、不改变水位。
    #[test]
    fn rewarn_window_refreshes_time_without_moving_the_level() {
        let state = BacklogWarnState::default();
        let start = std::time::Instant::now();
        assert_eq!(record_backlog_warn(&state, 250, start), Some(250));
        let later = start + UPLOAD_BACKLOG_REWARN_AFTER + Duration::from_secs(1);
        assert_eq!(record_backlog_warn(&state, 250, later), Some(250));
        assert_eq!(
            warned_snapshot(&state),
            Warned {
                level: 250,
                at: Some(later)
            }
        );
        assert_eq!(record_backlog_warn(&state, 250, later), None);
    }

    /// 只读快照，供测试断言两字段的成对状态。
    fn warned_snapshot(state: &BacklogWarnState) -> Warned {
        *state
            .warned
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn set_warned(state: &BacklogWarnState, level: usize, at: Option<std::time::Instant>) {
        *state
            .warned
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Warned { level, at };
    }

    /// 测试用的占位分段：只关心 `tx.len()`，字段不参与判定。
    fn placeholder_segment() -> SegmentInfo {
        SegmentInfo::new(std::path::PathBuf::from("x.flv"), None, None, 0)
    }

    #[test]
    fn only_disk_full_failures_end_the_session_without_retrying() {
        let direct: AppResult<DownloadStatus> =
            Err(Report::new(AppError::DiskFull("只剩 1 MiB".into())));
        assert!(is_disk_full_failure(&direct));

        // 下载器 `change_context` 之后，io::Error 仍留在错误链里
        let nested: AppResult<DownloadStatus> =
            Err(Report::new(biliup::downloader::error::Error::IOError(
                std::io::Error::new(std::io::ErrorKind::StorageFull, "no space"),
            ))
            .change_context(AppError::Unknown));
        assert!(is_disk_full_failure(&nested));

        let stream_ended: AppResult<DownloadStatus> = Ok(DownloadStatus::StreamEnded);
        assert!(!is_disk_full_failure(&stream_ended));
        let unknown: AppResult<DownloadStatus> = Err(Report::new(AppError::Unknown));
        assert!(!is_disk_full_failure(&unknown));
    }

    #[test]
    fn retry_delay_is_zero_only_when_counter_reset() {
        let base = Duration::from_secs(2);
        let max = Duration::from_secs(60);
        assert_eq!(retry_delay(0, base, max), Duration::ZERO);
        assert_eq!(retry_delay(1, base, max), Duration::from_secs(4));
        assert_eq!(retry_delay(2, base, max), Duration::from_secs(8));
        assert_eq!(retry_delay(10, base, max), max);
    }

    /// 投稿流程暂时没在收（上传池被别的房间整场占着、或上传比录制慢）时，分段要排队等着，
    /// 不能被新分段挤掉：挤掉的分段既不投稿也不跑后处理，只留下一行 warn。
    #[tokio::test]
    async fn segments_queue_up_while_the_uploader_is_not_reading() {
        use crate::server::config::Config;
        use crate::server::infrastructure::connection_pool::ConnectionManager;
        use crate::server::infrastructure::context::Worker;
        use crate::server::infrastructure::models::live_streamer::LiveStreamer;
        use biliup::downloader::live::DownloaderHint;
        use std::path::PathBuf;

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        let config = Config {
            filtering_threshold: 0,
            ..Default::default()
        };
        let streamer = LiveStreamer {
            id: 1,
            url: "https://queue.example/1".to_string(),
            remark: "queue".to_string(),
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
        let worker = Arc::new(Worker::new(
            streamer,
            None,
            Arc::new(std::sync::RwLock::new(config)),
            Default::default(),
        ));
        let stream = LiveStream {
            name: "queue".into(),
            url: "https://queue.example/1".into(),
            title: "t".into(),
            date: chrono::Utc::now(),
            live_cover_url: String::new(),
            avatar_url: None,
            raw_stream_url: "http://127.0.0.1:9/x.flv".into(),
            platform: "queue".into(),
            stream_headers: Default::default(),
            suffix: "flv".into(),
            danmaku: None,
            downloader_hint: DownloaderHint::StreamGears,
            runtime_options: None,
        };
        let ctx = Context::new(1, worker, pool, stream);
        let (uploader, uploads) = async_channel::unbounded();
        let mut processor = SegmentEventProcessor::new(uploader, ctx);

        let mut recorded = Vec::new();
        for i in 0..40 {
            let path = dir.path().join(format!("seg-{i}.flv"));
            std::fs::write(&path, b"flv").unwrap();
            processor
                .process(SegmentInfo::new(path.clone(), None, None, i), async {})
                .unwrap();
            recorded.push(path);
        }
        assert!(processor.finish_processing().await);

        let (segments, _, _) = uploads.try_recv().unwrap().into_parts();
        let queued: Vec<PathBuf> = std::iter::from_fn(|| segments.try_recv().ok())
            .map(|segment| segment.prev_file_path)
            .collect();
        assert_eq!(queued, recorded, "每个录好的分段都要交给投稿流程");
    }

    /// #1559：开始录制时按房间构造的 ffmpeg 下载器要带上房间的「ffmpeg参数」（opt_args）
    #[tokio::test]
    async fn recording_with_ffmpeg_uses_the_rooms_ffmpeg_args() {
        use crate::server::config::Config;
        use crate::server::core::downloader::DownloaderType;
        use crate::server::infrastructure::connection_pool::ConnectionManager;
        use crate::server::infrastructure::context::Worker;
        use crate::server::infrastructure::models::live_streamer::LiveStreamer;
        use biliup::downloader::live::DownloaderHint;

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        let config = Config {
            downloader: Some(DownloaderType::Ffmpeg),
            ..Default::default()
        };
        let streamer = LiveStreamer {
            id: 1,
            url: "https://args.example/1".to_string(),
            remark: "args".to_string(),
            filename_prefix: None,
            time_range: None,
            upload_streamers_id: None,
            format: None,
            override_cfg: None,
            preprocessor: None,
            segment_processor: None,
            downloaded_processor: None,
            postprocessor: None,
            opt_args: Some(serde_json::json!(["-metadata", "comment=opt-args"])),
            excluded_keywords: None,
        };
        let worker = Arc::new(Worker::new(
            streamer,
            None,
            Arc::new(std::sync::RwLock::new(config)),
            Default::default(),
        ));
        let stream = LiveStream {
            name: "args".into(),
            url: "https://args.example/1".into(),
            title: "t".into(),
            date: chrono::Utc::now(),
            live_cover_url: String::new(),
            avatar_url: None,
            raw_stream_url: "http://127.0.0.1:9/x.flv".into(),
            platform: "args".into(),
            stream_headers: Default::default(),
            suffix: "flv".into(),
            danmaku: None,
            downloader_hint: DownloaderHint::StreamGears,
            runtime_options: None,
        };
        let ctx = Context::new(1, worker, pool, stream);

        let DownloaderRuntime::Ffmpeg(ffmpeg) = room_downloader_runtime(&ctx) else {
            panic!("下载插件选了 ffmpeg，应构造 ffmpeg 下载器");
        };
        assert_eq!(ffmpeg.extra_args, ["-metadata", "comment=opt-args"]);
    }

    /// 跑真实的 `DownloadTask::execute`：mesio 拉一个本地必然 404 的直链（首连即失败、不落盘），
    /// 续录前的开播复检由测试放行。
    mod execute {
        use super::*;
        use crate::server::config::Config;
        use crate::server::core::downloader::mesio::Mesio;
        use crate::server::core::slots::Slots;
        use crate::server::infrastructure::connection_pool::ConnectionManager;
        use crate::server::infrastructure::context::Worker;
        use crate::server::infrastructure::models::live_streamer::LiveStreamer;
        use async_trait::async_trait;
        use axum::Router;
        use axum::http::StatusCode;
        use axum::routing::get;
        use biliup::downloader::live::{DanmakuSource, DownloaderHint, LiveRequest, LiveResult};
        use std::collections::HashMap;
        use std::sync::atomic::AtomicUsize;
        use tokio::sync::mpsc;

        const ROOM: &str = "https://gated.example/1";

        /// 本地「CDN」：数拉流请求，一律 404
        async fn counting_cdn() -> (String, Arc<AtomicUsize>) {
            let hits = Arc::new(AtomicUsize::new(0));
            let counter = hits.clone();
            let app = Router::new().route(
                "/live.flv",
                get(move || {
                    counter.fetch_add(1, Ordering::SeqCst);
                    async { StatusCode::NOT_FOUND }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (format!("http://{addr}/live.flv"), hits)
        }

        /// 续录前的开播复检：先报给测试，等测试放行后报仍在直播
        struct GatedLive {
            stream: LiveStream,
            probing: mpsc::UnboundedSender<()>,
            gate: Arc<Notify>,
        }

        #[async_trait]
        impl LivePlugin for GatedLive {
            fn name(&self) -> &'static str {
                "gated"
            }

            fn matches(&self, url: &str) -> bool {
                url.starts_with("https://gated.example/")
            }

            async fn check_stream(&self, _request: LiveRequest) -> LiveResult<LiveStatus> {
                let _ = self.probing.send(());
                self.gate.notified().await;
                Ok(LiveStatus::Live {
                    stream: Box::new(self.stream.clone()),
                })
            }
        }

        struct Harness {
            task: Arc<DownloadTask>,
            run: tokio::task::JoinHandle<AppResult<()>>,
            probing: mpsc::UnboundedReceiver<()>,
            gate: Arc<Notify>,
            hits: Arc<AtomicUsize>,
            _dir: tempfile::TempDir,
        }

        /// `delay`：退避上限（秒），即 `Config::delay`
        async fn start(danmaku: Option<DanmakuSource>, delay: u64) -> Harness {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("data.sqlite3");
            let pool = ConnectionManager::new_pool(db.to_str().unwrap())
                .await
                .unwrap();
            sqlx::query("INSERT INTO livestreamers (id, url, remark) VALUES (1, ?, 'gated')")
                .bind(ROOM)
                .execute(&pool)
                .await
                .unwrap();
            let (stream_url, hits) = counting_cdn().await;
            let stream = LiveStream {
                name: "gated".into(),
                url: ROOM.into(),
                title: "t".into(),
                date: chrono::Utc::now(),
                live_cover_url: String::new(),
                avatar_url: None,
                raw_stream_url: stream_url,
                platform: "gated".into(),
                stream_headers: HashMap::new(),
                suffix: "flv".into(),
                danmaku,
                downloader_hint: DownloaderHint::StreamGears,
                runtime_options: None,
            };
            let session = crate::server::workbench::store::open_session(
                &pool,
                1,
                &crate::server::core::live::streamer_info(&stream),
                crate::server::workbench::recorder::now_ms(),
                0,
            )
            .await
            .unwrap();
            let config = Config {
                delay,
                ..Default::default()
            };
            let streamer = LiveStreamer {
                id: 1,
                url: ROOM.to_string(),
                remark: "gated".to_string(),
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
            let worker = Arc::new(Worker::new(
                streamer,
                None,
                Arc::new(std::sync::RwLock::new(config)),
                Default::default(),
            ));
            let ctx = Context::new(session.id, worker, pool.clone(), stream.clone());
            let (probing_tx, probing) = mpsc::unbounded_channel();
            let gate = Arc::new(Notify::new());
            let plugin = Arc::new(GatedLive {
                stream: stream.clone(),
                probing: probing_tx,
                gate: gate.clone(),
            });
            let (uploader, _) = async_channel::bounded(1);
            let monitor = Arc::new(Monitor::new(
                uploader.clone(),
                Arc::new(Slots::new(1)),
                pool,
            ));
            let task = Arc::new(DownloadTask::new(
                DownloaderRuntime::Mesio(Mesio::new()),
                &stream,
            ));
            let run = tokio::spawn({
                let task = task.clone();
                async move { task.execute(&ctx, uploader, plugin, monitor).await }
            });
            Harness {
                task,
                run,
                probing,
                gate,
                hits,
                _dir: dir,
            }
        }

        async fn first_recheck(h: &mut Harness) {
            let probed = tokio::time::timeout(Duration::from_secs(10), h.probing.recv()).await;
            assert!(
                matches!(probed, Ok(Some(()))),
                "拉流结束后应复检开播：{probed:?}"
            );
            assert_eq!(h.hits.load(Ordering::SeqCst), 1);
        }

        async fn stop(h: &Harness) -> tokio::task::JoinHandle<AppResult<()>> {
            let task = h.task.clone();
            let stop = tokio::spawn(async move { task.stop().await });
            tokio::time::timeout(Duration::from_secs(5), h.task.token.cancelled())
                .await
                .expect("stop 应立即取消任务");
            stop
        }

        async fn finished_within(h: Harness, limit: Duration) -> usize {
            tokio::time::timeout(limit, h.run)
                .await
                .expect("停止后下载任务应很快结束")
                .unwrap()
                .unwrap();
            h.hits.load(Ordering::SeqCst)
        }

        /// 停止发生在续录前的开播复检期间：复检报「仍在直播」后不能再开一次拉流。
        /// mesio / stream-gears 每次拉流换新令牌、ffmpeg 每次起新进程，stop 停不到这一次，
        /// 它会一直录到分段结束或直播结束，用户点的停止 / 暂停形同虚设。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn stopping_during_the_live_recheck_starts_no_further_download() {
            let _role = crate::server::fleet::ha::test_guard().await;
            let mut h = start(None, 1).await;
            first_recheck(&mut h).await;

            let stop = stop(&h).await;
            h.gate.notify_one();

            let hits = finished_within(h, Duration::from_secs(10)).await;
            stop.await.unwrap().unwrap();
            assert_eq!(hits, 1, "停止之后不应再拉流");
        }

        /// 停止发生在失败重试的退避等待期间：立即结束，不等退避睡完再拉一次流。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn stopping_during_the_retry_backoff_ends_the_task_at_once() {
            let _role = crate::server::fleet::ha::test_guard().await;
            // 第一次失败后退避 2s * 2 = 4s
            let mut h = start(None, 60).await;
            first_recheck(&mut h).await;
            h.gate.notify_one();
            tokio::time::sleep(Duration::from_millis(300)).await;

            let stop = stop(&h).await;
            let hits = finished_within(h, Duration::from_secs(2)).await;
            stop.await.unwrap().unwrap();
            assert_eq!(hits, 1, "停止之后不应再拉流");
        }

        /// 插件给了弹幕源、弹幕客户端却起不来（抖音插件接受 www.douyin.com 的房间地址，
        /// 弹幕端只认 live.douyin.com）：照常录像。不能让整个下载任务直接返回——那样既不录，
        /// 也不把房间交回监控循环，这个房间直到重启都不会再被检测。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_danmaku_client_that_fails_to_start_does_not_abort_the_recording() {
            let _role = crate::server::fleet::ha::test_guard().await;
            let danmaku = DanmakuSource {
                platform: "douyin".into(),
                url: "https://www.douyin.com/user/someone".into(),
                room_id: None,
                cookie: None,
                raw: false,
                detail: false,
                extra: HashMap::new(),
                movie_id: None,
                password: None,
            };
            let mut h = start(Some(danmaku), 1).await;
            first_recheck(&mut h).await;

            let stop = stop(&h).await;
            h.gate.notify_one();
            finished_within(h, Duration::from_secs(10)).await;
            stop.await.unwrap().unwrap();
        }
    }
}

#[cfg(test)]
mod sync_probe_tests {
    use super::sync_probe_dir;
    use crate::server::config::Config;

    /// M16：sync 模式开录前探的是实际写盘的目录，不是工作目录 "."。
    #[test]
    fn sync_probe_dir_uses_sync_save_dir_or_its_default_temp_dir() {
        let config = Config {
            sync_save_dir: Some("/srv/sync".to_string()),
            ..Config::default()
        };
        assert_eq!(sync_probe_dir(&config).to_string_lossy(), "/srv/sync");

        let config = Config::default();
        assert_eq!(
            sync_probe_dir(&config),
            std::env::temp_dir().join("biliup-sync")
        );
    }
}
