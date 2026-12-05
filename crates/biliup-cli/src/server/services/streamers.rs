use crate::server::core::download_manager::DownloadManager;
use crate::server::core::live::live_request_with;
use crate::server::core::live_capability;
use crate::server::core::monitor::AddRoomError;
use crate::server::errors::{AppError, AppResult};
use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::server::infrastructure::context::{Stage, WorkerStatus};
use crate::server::infrastructure::models::live_streamer::{InsertLiveStreamer, LiveStreamer};
use crate::server::infrastructure::repositories::{del_streamer, get_streamer, get_upload_config};
use crate::server::infrastructure::service_register::ServiceRegister;
use biliup::downloader::live::UrlResolution;
use error_stack::{Report, ResultExt};
use ormlite::{Insert, Model};
use std::time::Duration;
use tracing::{error, info, warn};

/// 地址规范化最多等这么久。分享链解析是联网请求，不能把「新增直播间」卡住。
const RESOLVE_URL_TIMEOUT: Duration = Duration::from_secs(10);

/// 新增主播失败的原因
#[derive(Debug)]
pub enum AddStreamerError {
    /// 没有插件支持这个直播间地址。主播已经写入数据库，只是没有加入监控
    UnsupportedUrl,
    /// 地址本身不可用（如分享链接只对应一次直播、已经失效），附带给用户看的原因
    InvalidUrl(String),
    /// 这个直播间已经在列表里了（livestreamers.url 唯一约束）。
    /// 必须给用户可执行的提示，而不是把它当成 500「Unknown Error」。
    Duplicate(String),
    /// 落库或调度出错
    Internal(Report<AppError>),
}

/// 是否是 `livestreamers.url` 的唯一约束冲突。
///
/// sqlx 把 SQLite 的错误码放在下划线里（扩展码 2067 = UNIQUE），
/// 这里既认错误码也认文案，避免不同驱动版本下漏判。
fn is_unique_violation(error: &ormlite::Error) -> bool {
    let text = error.to_string().to_ascii_lowercase();
    if text.contains("unique constraint failed") {
        return true;
    }
    let ormlite::Error::SqlxError(sqlx_error) = error else {
        return false;
    };
    matches!(
        sqlx_error.as_database_error().and_then(|db| db.code()),
        Some(code) if code == "2067" || code == "1555"
    )
}

impl From<Report<AppError>> for AddStreamerError {
    fn from(report: Report<AppError>) -> Self {
        AddStreamerError::Internal(report)
    }
}

/// 后端与前端 window.open 使用同一受控 scheme 规则。
/// 只放行 http/https；wxchannel-stream 仅用于视频号原始流这类真实内部业务。
/// 大小写 scheme 合法；编码绕过、空格/控制字符、javascript/data/file 等一律拒绝。
fn is_allowed_stream_url(url: &str) -> bool {
    if url.is_empty() || url.trim() != url {
        return false;
    }
    if url.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return false;
    }
    let Some(pos) = url.find("://") else {
        return false;
    };
    let scheme = &url[..pos];
    if scheme.is_empty()
        || scheme
            .chars()
            .any(|ch| !ch.is_ascii_alphanumeric() && ch != '+' && ch != '-' && ch != '.')
    {
        return false;
    }
    let lower = scheme.to_ascii_lowercase();
    lower == "http" || lower == "https" || lower == "wxchannel-stream"
}

/// 把平台分享出来的易失地址换成可长期复用的地址（如抖音分享短链 → 直播间地址）。
/// 联网失败或超时都保留原地址，只有插件明确判定「链接不可用」才拒绝新增。
pub(crate) async fn canonicalize_url(
    services: &ServiceRegister,
    url: &str,
    name: &str,
) -> UrlResolution {
    // 直接调 API 的入口也必须先过 scheme 白名单，不给恶意协议进入插件链的机会。
    if !is_allowed_stream_url(url) {
        return UrlResolution::Rejected(
            "地址 scheme 不受支持，只接受 http/https 或内部 wxchannel-stream".to_string(),
        );
    }
    let Some(plugin) = services.managers.plugin_for(url).await else {
        return UrlResolution::Keep;
    };
    let request = {
        let config = services
            .config
            .read()
            .unwrap_or_else(|error| error.into_inner());
        live_request_with(
            &config,
            services.client.client.clone(),
            url.to_string(),
            name.to_string(),
        )
    };
    match tokio::time::timeout(RESOLVE_URL_TIMEOUT, plugin.resolve_url(request)).await {
        Ok(Ok(resolution)) => resolution,
        Ok(Err(err)) => {
            warn!(url, error = %err, "直播间地址规范化失败，保留原地址");
            UrlResolution::Keep
        }
        Err(_) => {
            warn!(url, "直播间地址规范化超时，保留原地址");
            UrlResolution::Keep
        }
    }
}

/// 新增主播并加入监控
pub async fn add_streamer(
    services: &ServiceRegister,
    mut streamer: InsertLiveStreamer,
) -> Result<LiveStreamer, AddStreamerError> {
    match canonicalize_url(services, &streamer.url, &streamer.remark).await {
        UrlResolution::Keep => {}
        UrlResolution::Canonical(url) => {
            info!(from = %streamer.url, to = %url, "直播间地址已规范化");
            streamer.url = url;
        }
        UrlResolution::Rejected(reason) => return Err(AddStreamerError::InvalidUrl(reason)),
    }
    let url = &streamer.url.clone();
    let live_streamers = match streamer.insert(&services.pool).await {
        Ok(row) => row,
        // 唯一约束冲突 = 这个直播间已在列表里：给明确 409，不要落到 500「Unknown Error」。
        Err(error) if is_unique_violation(&error) => {
            return Err(AddStreamerError::Duplicate(format!(
                "这个直播间已经在列表里了：{url}"
            )));
        }
        Err(error) => {
            return Err(AddStreamerError::Internal(
                Report::new(error).change_context(AppError::Unknown),
            ));
        }
    };
    let upload_config = get_upload_config(&services.pool, live_streamers.id).await?;
    if let Err(error) = services
        .managers
        .add_room(services.worker(live_streamers.clone(), upload_config))
        .await
    {
        // 加入监控失败就回滚刚插入的 DB 行，不留脏行：否则下次启动导入读到
        // 这一行又会失败，一个不支持的房间把整个服务砖掉（自锁链）。
        if let Err(rollback) = del_streamer(&services.pool, live_streamers.id).await {
            error!(id = live_streamers.id, %rollback, "新增主播加入监控失败，回滚 DB 行也失败");
        } else {
            info!(
                id = live_streamers.id,
                url = url,
                "新增主播加入监控失败，已回滚 DB 行"
            );
        }
        return Err(match error {
            AddRoomError::UnsupportedUrl(_) => AddStreamerError::UnsupportedUrl,
            other => AddStreamerError::Internal(other.into()),
        });
    };

    // 平台能力是提前声明好的：探测必然失败的平台（如抖音，本地风控签名已按合规移除）
    // 仍然允许加入监控（用户可能后补授权或换平台），但不能静默成功——否则用户只会看到
    // 一个永远是「未开播」的房间。这里先落一条能定位原因与建议的日志；房间的可见状态由
    // 监控循环第一轮探测写进 `Worker`，列表接口再报成「查询失败」并带原因。
    if let Some(plugin) = services.managers.plugin_for(url).await {
        let capability = live_capability::capability_of(plugin.name());
        if capability.blocks_probe() {
            warn!(
                url = url,
                id = live_streamers.id,
                platform = plugin.name(),
                capability = capability.code(),
                detail = capability.detail(),
                "直播间已加入监控，但该平台的开播探测当前不可用（合规限制），列表会显示「查询失败」"
            );
        }
    }

    info!(url = url, "successfully inserted new live streamers");
    Ok(live_streamers)
}

/// 整体覆盖保存主播，并用新设置重建它的监控。暂停状态独立于表单保存，重建时恢复。
pub async fn update_streamer(
    services: &ServiceRegister,
    mut streamer: LiveStreamer,
) -> AppResult<LiveStreamer> {
    // BUG-08：与 add_streamer 一致，写库前必须过 scheme 白名单校验，
    // 否则可绕过 canonicalize_url 把 javascript:/file: 等非流地址写进库并交给下载器。
    match canonicalize_url(services, &streamer.url, &streamer.remark).await {
        UrlResolution::Keep => {}
        UrlResolution::Canonical(url) => {
            streamer.url = url;
        }
        UrlResolution::Rejected(reason) => {
            return Err(Report::new(AppError::Custom(format!(
                "主播地址不受支持: {reason}"
            ))));
        }
    }
    if services.managers.plugin_for(&streamer.url).await.is_none() {
        return Err(AddRoomError::UnsupportedUrl(streamer.url).into());
    }
    let id = streamer.id;
    let previous = get_streamer(&services.pool, id).await.ok();
    let previous_upload_config = get_upload_config(&services.pool, id).await.ok().flatten();
    let streamer = streamer
        .update_all_fields(&services.pool)
        .await
        .change_context(AppError::Unknown)?;

    let paused = services
        .managers
        .get_room_by_id(id)
        .await
        .is_some_and(|worker| {
            matches!(
                *worker
                    .downloader_status
                    .read()
                    .unwrap_or_else(|error| error.into_inner()),
                WorkerStatus::Pause
            )
        });
    let upload_config = match get_upload_config(&services.pool, id).await {
        Ok(cfg) => cfg,
        Err(err) => {
            if let Some(prev) = previous {
                if let Err(rollback) = prev.update_all_fields(&services.pool).await {
                    error!(id, %rollback, "读取上传配置失败后回滚主播 DB 行失败");
                }
            }
            return Err(err);
        }
    };
    services.managers.del_room(id).await;

    let worker = services.worker(streamer.clone(), upload_config);
    if paused {
        worker
            .change_status(Stage::Download, WorkerStatus::Pause)
            .await;
    }
    if let Err(err) = services.managers.add_room(worker).await {
        // BUG-08：新监控注册失败时回滚数据库并恢复旧房间监控与旧上传配置，避免库与内存分叉。
        if let Some(prev) = previous {
            match prev.update_all_fields(&services.pool).await {
                Ok(restored) => {
                    let prev_worker = services.worker(restored, previous_upload_config);
                    if paused {
                        prev_worker
                            .change_status(Stage::Download, WorkerStatus::Pause)
                            .await;
                    }
                    if let Err(restore_err) = services.managers.add_room(prev_worker).await {
                        error!(id, %restore_err, "更新主播失败后恢复旧房间监控失败");
                    }
                }
                Err(rollback_err) => {
                    error!(id, %rollback_err, "更新主播失败后回滚主播 DB 行失败");
                }
            }
        }
        return Err(err.into());
    }

    info!(id = id, paused, "successfully update live streamers");
    Ok(streamer)
}

/// 停止监控并删除主播，返回删掉的主播
pub async fn delete_streamer(
    pool: &ConnectionPool,
    managers: &DownloadManager,
    id: i64,
) -> AppResult<LiveStreamer> {
    managers.del_room(id).await;

    let live_streamers = del_streamer(pool, id).await?;
    info!(id = live_streamers.id, url = %live_streamers.url, "successfully deleted live streamer");
    Ok(live_streamers)
}

/// 暂停或恢复主播的监控：暂停中的恢复，其他状态（包括正在录制）一律暂停。
/// 主播不在监控里时什么也不做。
pub async fn toggle_pause(managers: &DownloadManager, id: i64) -> AppResult<()> {
    let worker = managers.get_room_by_id(id).await;
    if let Some(w) = worker {
        let _control = w.recording_control.lock().await;
        let worker_status = w
            .downloader_status
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        managers
            .persist_pause(id, !matches!(worker_status, WorkerStatus::Pause))
            .await?;
        match worker_status {
            WorkerStatus::Pause => {
                w.change_status(Stage::Download, WorkerStatus::Idle).await;
                managers.resume_room(id).await;
                info!(url=?&w.live_streamer.url, "successfully start live streamers");
            }
            WorkerStatus::Working(_) | WorkerStatus::Pending | WorkerStatus::Idle => {
                w.change_status(Stage::Download, WorkerStatus::Pause).await;
                managers.make_waker(id).await;
                info!(url=?&w.live_streamer.url, "successfully pause live streamers");
            }
        };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::common::system_stats::SystemMonitor;
    use crate::server::config::Config;
    use crate::server::infrastructure::connection_pool::ConnectionManager;
    use crate::server::infrastructure::context::Worker;
    use crate::server::workbench::clips::export::ClipExports;
    use crate::server::workbench::clips::publish::queue::{BiliBackend, ClipPublisher};
    use async_trait::async_trait;
    use biliup::client::StatelessClient;
    use biliup::downloader::live::{LivePlugin, LiveRequest, LiveResult, LiveStatus};
    use std::sync::{Arc, RwLock};
    use std::time::Duration;
    use tokio::sync::{Semaphore, mpsc};
    use tracing_subscriber::EnvFilter;
    use tracing_subscriber::reload;

    /// 只认 `https://stuck.example/` 的平台；检测时把房间地址报给测试，然后一直不返回，
    /// 房间停在「检测中」，状态不会被监控循环改动
    struct StuckPlatform {
        probed: mpsc::UnboundedSender<String>,
    }

    #[async_trait]
    impl LivePlugin for StuckPlatform {
        fn name(&self) -> &'static str {
            "stuck"
        }

        fn matches(&self, url: &str) -> bool {
            url.starts_with("https://stuck.example/")
        }

        async fn check_stream(&self, request: LiveRequest) -> LiveResult<LiveStatus> {
            let _ = self.probed.send(request.url);
            std::future::pending().await
        }
    }

    /// 可编排的插件替身：按 `mode` 返回未开播 / 开播 / 错误，其余行为与真实插件一致
    /// （同一个 `check_stream` 入口、同样的 `LiveStatus` / `LiveError` 形状）。
    #[derive(Clone)]
    enum Mode {
        Offline,
        /// 开播：带上这一场的直链地址（测试里指向本机「连上就不发数据」的监听）
        Live(String),
        Error(String),
    }

    struct ScriptedPlatform {
        url_prefix: &'static str,
        mode: Arc<std::sync::RwLock<Mode>>,
        probed: mpsc::UnboundedSender<String>,
    }

    #[async_trait]
    impl LivePlugin for ScriptedPlatform {
        fn name(&self) -> &'static str {
            // 生产实参形状：插件名首字母大写，能力表按它判定
            "Douyin"
        }

        fn matches(&self, url: &str) -> bool {
            url.starts_with(self.url_prefix)
        }

        async fn check_stream(&self, request: LiveRequest) -> LiveResult<LiveStatus> {
            let _ = self.probed.send(request.url.clone());
            let mode = self
                .mode
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            match mode {
                Mode::Offline => Ok(LiveStatus::Offline),
                Mode::Error(message) => Err(biliup::downloader::live::LiveError::custom(message)),
                Mode::Live(raw_stream_url) => {
                    // 与真实插件返回的流结构同形：录制任务会真的被建起来（场次落库、状态变
                    // Working），不是靠断言假装的。
                    let stream = serde_json::from_value(serde_json::json!({
                        "name": "别人家的主播",
                        "url": request.url,
                        "title": "他人直播间",
                        "date": "2026-11-30T08:00:00Z",
                        "live_cover_url": "",
                        "raw_stream_url": raw_stream_url,
                        "platform": "Douyin",
                        "stream_headers": {},
                        "suffix": "flv",
                        "danmaku": null,
                        "downloader_hint": "StreamGears",
                        "runtime_options": null,
                    }))
                    .unwrap();
                    Ok(LiveStatus::Live { stream })
                }
            }
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        services: ServiceRegister,
        probed: mpsc::UnboundedReceiver<String>,
        probe_gate: Option<Arc<Semaphore>>,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            if let Some(gate) = &self.probe_gate {
                gate.close();
            }
        }
    }

    /// 只装了 [`StuckPlatform`] 的服务，不会向任何真实平台发请求
    async fn fixture() -> Fixture {
        fixture_with_probe_gate(None).await
    }

    async fn fixture_with_probe_gate(probe_gate: Option<Arc<Semaphore>>) -> Fixture {
        let (probed_tx, probed) = mpsc::unbounded_channel();
        fixture_with_plugin(
            Arc::new(StuckPlatform { probed: probed_tx }),
            probed,
            probe_gate,
        )
        .await
    }

    /// 用指定插件搭一套真实依赖：sqlite 真库 + 真迁移 + 真 DownloadManager / Monitor。
    /// 插件是唯一替身，其余（入库、入监控、探测循环、场次写入）全部走生产代码。
    async fn fixture_with_plugin(
        plugin: Arc<dyn LivePlugin + Send + Sync>,
        probed: mpsc::UnboundedReceiver<String>,
        probe_gate: Option<Arc<Semaphore>>,
    ) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        let config = Config::default();
        let managers = DownloadManager::new(config.pool1_size, config.pool2_size, pool.clone());
        if let Some(gate) = &probe_gate {
            managers.set_probe_gate(gate.clone());
        }
        managers.add_plugin(plugin).await;
        let (_layer, log_handle) = reload::Layer::new(EnvFilter::new("info"));
        let config = Arc::new(RwLock::new(config));
        let client = StatelessClient::default();
        let clips = Arc::new(ClipExports::new(pool.clone(), dir.path().join("clips")));
        let publisher = Arc::new(ClipPublisher::new(
            pool.clone(),
            clips.clone(),
            Arc::new(BiliBackend::new(config.clone(), client.clone())),
        ));
        let managers = Arc::new(managers);
        let relay = Arc::new(crate::server::api::relay::RelayService::new(
            managers.clone(),
        ));
        let services = ServiceRegister {
            upload_observations: managers.upload_observations(),
            room_cover_refresh: None,
            relay,
            renders: Arc::new(crate::server::workbench::renders::RenderJobs::new(
                pool.clone(),
                dir.path().join("renders"),
            )),
            douyu_keeper: crate::server::services::douyu_keeper::DouyuCookieKeeper::new(
                pool.clone(),
                config.clone(),
            ),
            clips,
            publisher,
            pool,
            managers,
            config,
            client,
            log_handle,
            system: SystemMonitor::spawn(),
        };
        Fixture {
            _dir: dir,
            services,
            probed,
            probe_gate,
        }
    }

    fn insert(url: &str) -> InsertLiveStreamer {
        serde_json::from_value(serde_json::json!({ "url": url, "remark": "原备注" })).unwrap()
    }

    async fn saved(pool: &ConnectionPool, id: i64) -> Option<LiveStreamer> {
        LiveStreamer::select()
            .where_("id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await
            .unwrap()
    }

    async fn saved_pause(pool: &ConnectionPool, id: i64) -> bool {
        sqlx::query_scalar("SELECT recording_paused FROM livestreamers WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn restart(f: &mut Fixture) {
        let pool =
            ConnectionManager::new_pool(f._dir.path().join("data.sqlite3").to_str().unwrap())
                .await
                .unwrap();
        let managers = DownloadManager::new(1, 1, pool.clone());
        f.probe_gate.as_ref().unwrap().close();
        let gate = Arc::new(Semaphore::new(0));
        managers.set_probe_gate(gate.clone());
        f.probe_gate = Some(gate);
        let (probed_tx, probed) = mpsc::unbounded_channel();
        managers
            .add_plugin(Arc::new(StuckPlatform { probed: probed_tx }))
            .await;
        f.services.managers = Arc::new(managers);
        f.services.pool = pool;
        f.probed = probed;
        for streamer in LiveStreamer::select()
            .fetch_all(&f.services.pool)
            .await
            .unwrap()
        {
            f.services
                .managers
                .add_room(f.services.worker(streamer, None))
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn pause_and_resume_survive_restart_without_affecting_other_rooms() {
        let gate = Arc::new(Semaphore::new(0));
        let mut f = fixture_with_probe_gate(Some(gate.clone())).await;
        let first = add_streamer(&f.services, insert("https://stuck.example/1"))
            .await
            .unwrap();
        let other = add_streamer(&f.services, insert("https://stuck.example/2"))
            .await
            .unwrap();
        assert!(!saved_pause(&f.services.pool, first.id).await);
        toggle_pause(&f.services.managers, first.id).await.unwrap();
        assert!(saved_pause(&f.services.pool, first.id).await);
        assert!(!saved_pause(&f.services.pool, other.id).await);

        restart(&mut f).await;
        let room = f.services.managers.get_room_by_id(first.id).await.unwrap();
        assert!(matches!(
            *room.downloader_status.read().unwrap(),
            WorkerStatus::Pause
        ));
        // Only the unpaused room may enter the first check after restart.
        f.probe_gate.as_ref().unwrap().add_permits(1);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), f.probed.recv())
                .await
                .unwrap(),
            Some(other.url)
        );
        assert!(matches!(
            *room.downloader_status.read().unwrap(),
            WorkerStatus::Pause
        ));

        toggle_pause(&f.services.managers, first.id).await.unwrap();
        assert!(!saved_pause(&f.services.pool, first.id).await);
        restart(&mut f).await;
        let room = f.services.managers.get_room_by_id(first.id).await.unwrap();
        assert!(matches!(
            *room.downloader_status.read().unwrap(),
            WorkerStatus::Idle
        ));
    }

    #[tokio::test]
    async fn a_failed_pause_save_keeps_the_runtime_state_unchanged() {
        let mut f = fixture_with_probe_gate(Some(Arc::new(Semaphore::new(0)))).await;
        let row = add_streamer(&f.services, insert("https://stuck.example/1"))
            .await
            .unwrap();
        let room = f.services.managers.get_room_by_id(row.id).await.unwrap();
        sqlx::query("ALTER TABLE livestreamers DROP COLUMN recording_paused")
            .execute(&f.services.pool)
            .await
            .unwrap();
        assert!(toggle_pause(&f.services.managers, row.id).await.is_err());
        assert!(matches!(
            *room.downloader_status.read().unwrap(),
            WorkerStatus::Idle
        ));
        assert!(f.probed.try_recv().is_err());
    }

    #[tokio::test]
    async fn adding_a_streamer_saves_it_and_starts_monitoring() {
        let mut f = fixture().await;
        let added = add_streamer(&f.services, insert("https://stuck.example/1"))
            .await
            .expect("支持的地址应添加成功");

        assert_eq!(
            saved(&f.services.pool, added.id).await.unwrap().url,
            "https://stuck.example/1"
        );
        let room = f.services.managers.get_room_by_id(added.id).await;
        assert_eq!(room.unwrap().live_streamer.url, "https://stuck.example/1");
        let probed = tokio::time::timeout(Duration::from_secs(5), f.probed.recv())
            .await
            .expect("新房间应很快轮到检测");
        assert_eq!(probed.as_deref(), Some("https://stuck.example/1"));
    }

    /// 没有插件支持的地址报 `UnsupportedUrl`；刚插入的 DB 行要回滚，不留脏行，
    /// 否则下次启动导入读到它又会失败、整个服务起不来。
    #[tokio::test]
    async fn an_unsupported_url_is_rejected_and_rolled_back() {
        let f = fixture().await;
        let result = add_streamer(&f.services, insert("https://unknown.example/1")).await;

        assert!(
            matches!(result, Err(AddStreamerError::UnsupportedUrl)),
            "{result:?}"
        );
        let rows = LiveStreamer::select()
            .fetch_all(&f.services.pool)
            .await
            .unwrap();
        assert!(
            rows.is_empty(),
            "加入监控失败时刚插入的 DB 行必须回滚，否则下次启动会被脏行砖掉"
        );
        assert!(f.services.managers.get_rooms().await.is_empty());
    }

    /// `add_room` 把三种失败区分开：不支持的地址与 DB 读失败不能再报成同一个错。
    #[tokio::test]
    async fn add_room_tells_unsupported_urls_apart_from_database_failures() {
        use crate::server::core::monitor::AddRoomError;

        fn streamer(id: i64, url: &str) -> LiveStreamer {
            LiveStreamer {
                id,
                url: url.to_string(),
                remark: "test".to_string(),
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
            }
        }

        let f = fixture().await;
        let err = f
            .services
            .managers
            .add_room(
                f.services
                    .worker(streamer(99, "https://unknown.example/9"), None),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, AddRoomError::UnsupportedUrl(_)), "{err:?}");

        // DB 读失败是另一回事：删掉 recording_paused 列，再加一个支持的地址
        sqlx::query("ALTER TABLE livestreamers DROP COLUMN recording_paused")
            .execute(&f.services.pool)
            .await
            .unwrap();
        let err = f
            .services
            .managers
            .add_room(
                f.services
                    .worker(streamer(100, "https://stuck.example/9"), None),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, AddRoomError::Database(_)), "{err:?}");
    }

    #[tokio::test]
    async fn updating_a_streamer_rebuilds_its_room_with_the_new_settings() {
        let f = fixture().await;
        let added = add_streamer(&f.services, insert("https://stuck.example/1"))
            .await
            .unwrap();

        let edited = LiveStreamer {
            remark: "新备注".to_string(),
            ..added.clone()
        };
        let updated = update_streamer(&f.services, edited).await.unwrap();

        assert_eq!(updated.remark, "新备注");
        assert_eq!(
            saved(&f.services.pool, added.id).await.unwrap().remark,
            "新备注"
        );
        let rooms = f.services.managers.get_rooms().await;
        assert_eq!(rooms.len(), 1);
        assert_eq!(rooms[0].live_streamer.remark, "新备注");
    }

    /// BUG-08：update 不能绕过 add 的 URL scheme 白名单校验。
    #[tokio::test]
    async fn updating_streamer_rejects_disallowed_url_scheme() {
        let f = fixture().await;
        let added = add_streamer(&f.services, insert("https://stuck.example/1"))
            .await
            .unwrap();
        let edited = LiveStreamer {
            url: "javascript:alert(1)".to_string(),
            ..added.clone()
        };
        assert!(update_streamer(&f.services, edited).await.is_err());
        assert_eq!(
            saved(&f.services.pool, added.id).await.unwrap().url,
            added.url
        );
    }

    /// BUG-08：更新为不支持的 URL 时必须在动库/删房前拦截，保留原 DB 行、原房间监控及暂停状态。
    #[tokio::test]
    async fn updating_streamer_to_unsupported_url_keeps_db_and_monitor_intact() {
        let f = fixture().await;
        let added = add_streamer(&f.services, insert("https://stuck.example/1"))
            .await
            .unwrap();
        toggle_pause(&f.services.managers, added.id).await.unwrap();

        let edited = LiveStreamer {
            url: "https://unsupported.example/1".to_string(),
            remark: "改坏".to_string(),
            ..added.clone()
        };
        assert!(update_streamer(&f.services, edited).await.is_err());

        let db_row = saved(&f.services.pool, added.id).await.unwrap();
        assert_eq!(db_row.url, added.url);
        assert_eq!(db_row.remark, added.remark);

        let room = f.services.managers.get_room_by_id(added.id).await.unwrap();
        assert_eq!(room.live_streamer.url, added.url);
        assert_eq!(room.live_streamer.remark, added.remark);
        assert!(matches!(
            *room.downloader_status.read().unwrap(),
            WorkerStatus::Pause
        ));
    }

    /// 保存设置不能清掉暂停状态，改个备注后仍保持暂停。
    #[tokio::test]
    async fn updating_a_paused_streamer_keeps_it_paused() {
        let probe_gate = Arc::new(Semaphore::new(0));
        let mut f = fixture_with_probe_gate(Some(probe_gate.clone())).await;
        let added = add_streamer(&f.services, insert("https://stuck.example/1"))
            .await
            .unwrap();
        probe_gate.add_permits(1);
        tokio::time::timeout(Duration::from_secs(5), f.probed.recv())
            .await
            .expect("新房间应很快轮到检测");
        let managers = &f.services.managers;
        toggle_pause(managers, added.id).await.unwrap();

        let edited = LiveStreamer {
            remark: "新备注".to_string(),
            ..added.clone()
        };
        update_streamer(&f.services, edited).await.unwrap();

        let room = managers.get_room_by_id(added.id).await.unwrap();
        assert_eq!(room.live_streamer.remark, "新备注");
        assert!(saved_pause(&f.services.pool, added.id).await);
        let status = || room.downloader_status.read().unwrap().clone();
        assert!(
            matches!(status(), WorkerStatus::Pause),
            "重建后仍应暂停，实际是 {:?}",
            status()
        );
        // 恢复照常可用
        toggle_pause(managers, added.id).await.unwrap();
        assert!(matches!(status(), WorkerStatus::Idle));
        probe_gate.add_permits(1);
        let restarted = tokio::time::timeout(Duration::from_secs(5), f.probed.recv())
            .await
            .expect("恢复应重新开始检测");
        assert_eq!(restarted.as_deref(), Some(added.url.as_str()));
        assert!(matches!(status(), WorkerStatus::Pending));
    }

    #[tokio::test]
    async fn deleting_a_streamer_stops_monitoring_and_removes_it() {
        let f = fixture().await;
        let added = add_streamer(&f.services, insert("https://stuck.example/1"))
            .await
            .unwrap();

        let deleted = delete_streamer(&f.services.pool, &f.services.managers, added.id)
            .await
            .unwrap();

        assert_eq!(deleted.id, added.id);
        assert!(saved(&f.services.pool, added.id).await.is_none());
        assert!(f.services.managers.get_rooms().await.is_empty());
        assert!(
            delete_streamer(&f.services.pool, &f.services.managers, added.id)
                .await
                .is_err(),
            "删除不存在的主播应报错"
        );
    }

    #[tokio::test]
    async fn toggling_pause_alternates_between_paused_and_idle() {
        let probe_gate = Arc::new(Semaphore::new(0));
        let mut f = fixture_with_probe_gate(Some(probe_gate.clone())).await;
        let added = add_streamer(&f.services, insert("https://stuck.example/1"))
            .await
            .unwrap();
        probe_gate.add_permits(1);
        // 只放行首次检测；下一轮检测在 Idle 断言后才由测试放行。
        tokio::time::timeout(Duration::from_secs(5), f.probed.recv())
            .await
            .expect("新房间应很快轮到检测");
        let managers = &f.services.managers;
        let room = managers.get_room_by_id(added.id).await.unwrap();
        let status = || room.downloader_status.read().unwrap().clone();
        assert!(matches!(status(), WorkerStatus::Pending));

        toggle_pause(managers, added.id).await.unwrap();
        assert!(matches!(status(), WorkerStatus::Pause));

        toggle_pause(managers, added.id).await.unwrap();
        assert!(matches!(status(), WorkerStatus::Idle));
        probe_gate.add_permits(1);
        let restarted = tokio::time::timeout(Duration::from_secs(5), f.probed.recv())
            .await
            .expect("恢复应重新开始检测");
        assert_eq!(restarted.as_deref(), Some(added.url.as_str()));
        assert!(matches!(status(), WorkerStatus::Pending));

        toggle_pause(managers, added.id).await.unwrap();
        assert!(matches!(status(), WorkerStatus::Pause));

        // 不在监控里的主播什么也不做
        toggle_pause(managers, added.id + 1).await.unwrap();
    }

    // ------------------------------------------------ scheme 白名单

    #[test]
    fn allowed_stream_url_schemes() {
        for url in [
            "https://live.douyin.com/123",
            "http://example.com/live",
            "HTTPS://EXAMPLE.COM/LIVE",
            "wxchannel-stream://internal/stream",
        ] {
            assert!(is_allowed_stream_url(url), "应放行：{url}");
        }
    }

    #[test]
    fn disallowed_stream_url_schemes_and_bypasses() {
        for url in [
            "javascript:alert(1)",
            "data:text/html;base64,AA==",
            "file:///etc/passwd",
            "ftp://example.com/a",
            "http%3A%2F%2Fexample.com",
            " https://example.com",
            "https://example.com ",
            "https://example.com/a b",
            "https://example.com/a\u{0}b",
            "",
        ] {
            assert!(!is_allowed_stream_url(url), "应拒绝：{url:?}");
        }
    }

    #[tokio::test]
    async fn adding_a_streamer_with_javascript_scheme_is_rejected() {
        // 直接调 API 的路径也必须拒绝恶意 scheme，不能只靠前端弹窗校验。
        let f = fixture().await;
        let result = add_streamer(&f.services, insert("javascript:alert(1)")).await;
        assert!(matches!(result, Err(AddStreamerError::InvalidUrl(_))));
        assert!(f.services.managers.get_rooms().await.is_empty());
    }

    // ===== 穿层回归：他人公开直播间 → 入库 → 入监控 → 开播建录制任务 =====

    const STRANGER_ROOM: &str = "https://douyin.example/live/987654321";

    /// 一个「连上就不发数据」的本机 TCP 监听，替代平台 CDN 直链。
    /// 录制器连上后会停在读流状态，房间稳定保持 Working——这样「录制任务已建」和
    /// 「同一场不会重复建任务」都能被确定性地观察到，不依赖真实字节流。
    fn stalled_stream() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for socket in listener.incoming() {
                match socket {
                    // 连着但一个字节都不发：录制器读流阻塞，不会结束
                    Ok(socket) => held.push(socket),
                    Err(_) => break,
                }
            }
            drop(held);
        });
        format!("http://{addr}/live.flv")
    }

    async fn scripted_fixture(
        mode: Mode,
    ) -> (Fixture, Arc<std::sync::RwLock<Mode>>, Arc<ScriptedPlatform>) {
        let mode = Arc::new(std::sync::RwLock::new(mode));
        let (probed_tx, probed) = mpsc::unbounded_channel();
        let plugin = Arc::new(ScriptedPlatform {
            url_prefix: "https://douyin.example/",
            mode: mode.clone(),
            probed: probed_tx,
        });
        let f = fixture_with_plugin(plugin.clone(), probed, None).await;
        (f, mode, plugin)
    }

    /// 这个房间落了几条场次（`kind = 'source'`）。
    async fn sessions_of(pool: &ConnectionPool, streamer_id: i64) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM stream_sessions WHERE streamer_id = ? AND kind = 'source'",
        )
        .bind(streamer_id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    fn status_of(room: &Arc<Worker>) -> String {
        format!(
            "{:?}",
            room.downloader_status
                .read()
                .unwrap_or_else(|error| error.into_inner())
        )
    }

    /// 别人的公开直播间：匿名就能从「新增」走到「入监控」，未开播时不录。
    /// 这条用例钉住「只能录自己的直播间」这个误解：模型里没有 owner 概念，
    /// 也没有任何登录 / Cookie 前置条件。
    #[tokio::test]
    async fn a_strangers_public_room_is_added_and_monitored_without_any_owner_binding() {
        let (mut f, _mode, _plugin) = scripted_fixture(Mode::Offline).await;
        let added = add_streamer(&f.services, insert(STRANGER_ROOM))
            .await
            .expect("匿名可达平台的他人直播间应能新增");

        // 地址原样入库：没有「本人直播间」字段，也没有把 URL 换成本人身份相关的东西
        assert_eq!(
            saved(&f.services.pool, added.id).await.unwrap().url,
            STRANGER_ROOM
        );
        // 已加入监控（不是只写库）
        let room = f
            .services
            .managers
            .get_room_by_id(added.id)
            .await
            .expect("新增后应进入监控");
        assert_eq!(room.live_streamer.url, STRANGER_ROOM);
        // 第一轮探测确实打了这个房间
        let probed = tokio::time::timeout(Duration::from_secs(5), f.probed.recv())
            .await
            .expect("新房间应很快轮到检测");
        assert_eq!(probed.as_deref(), Some(STRANGER_ROOM));
        // 未开播 → 不建场次、不占录制
        assert_eq!(sessions_of(&f.services.pool, added.id).await, 0);
        assert_ne!(status_of(&room), "Working");
    }

    /// 开播 → 真的建出录制任务（场次落库 + 状态 Working），且同一场不会重复建任务。
    #[tokio::test]
    async fn a_live_probe_creates_one_real_recording_task_and_never_duplicates_it() {
        let raw_url = stalled_stream();
        let (f, _mode, _plugin) = scripted_fixture(Mode::Live(raw_url)).await;
        let added = add_streamer(&f.services, insert(STRANGER_ROOM))
            .await
            .unwrap();

        let pool = f.services.pool.clone();
        let id = added.id;
        let created = wait_until_sessions(&pool, id, 1, Duration::from_secs(20)).await;
        assert!(created, "开播后应真的建立一条场次（录制任务）");

        let room = f.services.managers.get_room_by_id(added.id).await.unwrap();
        assert_eq!(status_of(&room), "Working", "录制任务应持有这个房间");
        // 场次细节：属于这个主播、这一场、类型是原始流
        let (streamer_id, url): (i64, String) =
            sqlx::query_as("SELECT streamer_id, url FROM stream_sessions WHERE kind = 'source'")
                .fetch_one(&f.services.pool)
                .await
                .unwrap();
        assert_eq!(streamer_id, added.id);
        assert_eq!(url, STRANGER_ROOM);

        // 录制期间平台再怎么「开播」，都不能冒出第二个录制任务（Working 的房间不再被探测）
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert_eq!(
            sessions_of(&f.services.pool, added.id).await,
            1,
            "同一场不能重复建录制任务"
        );

        // 收尾：暂停这个房间会停掉正在跑的录制任务，别把「卡在 socket 上的录制」
        // 留给测试进程退出（否则测试二进制会挂着不退）。
        toggle_pause(&f.services.managers, added.id).await.unwrap();
        assert!(saved_pause(&f.services.pool, added.id).await);
    }

    /// 下播：不在录制中的房间探测到未开播，既不再建场次，也不会被暂停。
    #[tokio::test]
    async fn going_offline_creates_no_new_session_and_pauses_nothing() {
        // 直链指向必然连不上的端口：录制任务会真的建起来，然后很快自己收尾
        let (f, mode, _plugin) =
            scripted_fixture(Mode::Live("http://127.0.0.1:9/x.flv".into())).await;
        let added = add_streamer(&f.services, insert(STRANGER_ROOM))
            .await
            .unwrap();
        let pool = f.services.pool.clone();
        let id = added.id;
        assert!(
            wait_until_sessions(&pool, id, 1, Duration::from_secs(20)).await,
            "开播应建出一场"
        );

        // 下播/断流：这一场由录制流程收尾（ended_at 落库），监控不做任何「下播」判定
        assert!(
            wait_until_ended(&pool, id, Duration::from_secs(25)).await,
            "断流后这一场应被收尾（ended_at），而不是一直挂着"
        );

        *mode.write().unwrap() = Mode::Offline;
        // 未开播的结论只会让房间继续轮询：不新建场次、不改暂停态
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(sessions_of(&f.services.pool, added.id).await, 1);
        assert!(!saved_pause(&f.services.pool, added.id).await);
        let room = f.services.managers.get_room_by_id(added.id).await.unwrap();
        assert_ne!(status_of(&room), "Pause", "普通平台未开播不应自动暂停");
    }

    /// 查询失败（平台能力不可用）：可见失败状态 + 绝不判成下播 / 暂停 + 不建场次。
    #[tokio::test]
    async fn a_capability_unavailable_probe_is_visible_and_never_becomes_offline_or_paused() {
        let (mut f, _mode, _plugin) = scripted_fixture(Mode::Error(MESSAGE.to_string())).await;
        let added = add_streamer(&f.services, insert(STRANGER_ROOM))
            .await
            .unwrap();
        // 等一轮探测（第一轮立刻发生），确认失败被累计
        let _ = tokio::time::timeout(Duration::from_secs(5), f.probed.recv()).await;
        let room = f.services.managers.get_room_by_id(added.id).await.unwrap();
        assert!(
            wait_until_probe_failure(&room, Duration::from_secs(5)).await,
            "查询失败必须被记录成可见状态"
        );
        let fault = room.probe_fault().expect("失败必须带可见原因");
        assert!(fault.message.contains("能力不可用"), "{}", fault.message);
        assert!(fault.hint.is_some(), "受限平台必须给出可执行提示");
        // 失败不是下播：不暂停、不建场次、仍在监控
        assert_ne!(status_of(&room), "Pause");
        assert_eq!(sessions_of(&f.services.pool, added.id).await, 0);
        assert!(!saved_pause(&f.services.pool, added.id).await);
    }

    /// 手动暂停优先于自动循环：暂停后不再探测，失败状态也不把房间「救回」队列。
    #[tokio::test]
    async fn a_manual_pause_is_not_overridden_by_the_failing_probe_loop() {
        let (mut f, _mode, _plugin) = scripted_fixture(Mode::Error("网络不可达".to_string())).await;
        let added = add_streamer(&f.services, insert(STRANGER_ROOM))
            .await
            .unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), f.probed.recv()).await;
        toggle_pause(&f.services.managers, added.id).await.unwrap();
        assert!(saved_pause(&f.services.pool, added.id).await);

        // 暂停后不该再有任何探测（房间已移出队列）
        while f.probed.try_recv().is_ok() {}
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(f.probed.try_recv().is_err(), "暂停的房间不应继续被探测");
        let room = f.services.managers.get_room_by_id(added.id).await.unwrap();
        assert_eq!(status_of(&room), "Pause");
    }

    /// 重启后：库里配置（含每房间的检查间隔覆写）与监控都恢复。
    #[tokio::test]
    async fn a_restart_restores_the_saved_interval_override_and_monitoring() {
        let gate = Arc::new(Semaphore::new(0));
        let (probed_tx, probed) = mpsc::unbounded_channel();
        let plugin = Arc::new(ScriptedPlatform {
            url_prefix: "https://douyin.example/",
            mode: Arc::new(std::sync::RwLock::new(Mode::Offline)),
            probed: probed_tx,
        });
        let mut f = fixture_with_plugin(plugin, probed, Some(gate)).await;
        // 每房间检查间隔走已有的 override.event_loop_interval（不新增 DB 列）
        let payload: InsertLiveStreamer = serde_json::from_value(serde_json::json!({
            "url": STRANGER_ROOM,
            "remark": "别人的直播间",
            "override": { "event_loop_interval": 5 }
        }))
        .unwrap();
        let added = add_streamer(&f.services, payload).await.unwrap();
        let room = f.services.managers.get_room_by_id(added.id).await.unwrap();
        assert_eq!(room.get_config().event_loop_interval, 5, "覆写应立刻生效");

        // 模拟应用重启：停掉旧管理器（监控全停），用同一个数据库 + 同一张插件表重建，
        // 再像启动流程一样把库里所有直播间重新加入监控。
        f.services.managers.cleanup().await;
        let db = f._dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        let managers = DownloadManager::new(1, 1, pool.clone());
        let (probed_tx, probed) = mpsc::unbounded_channel();
        managers
            .add_plugin(Arc::new(ScriptedPlatform {
                url_prefix: "https://douyin.example/",
                mode: Arc::new(std::sync::RwLock::new(Mode::Offline)),
                probed: probed_tx,
            }))
            .await;
        for streamer in LiveStreamer::select().fetch_all(&pool).await.unwrap() {
            managers
                .add_room(f.services.worker(streamer, None))
                .await
                .unwrap();
        }
        f.services.managers = Arc::new(managers);
        f.services.pool = pool;
        f.probed = probed;
        let room = f
            .services
            .managers
            .get_room_by_id(added.id)
            .await
            .expect("重启后应恢复监控");
        assert_eq!(
            room.get_config().event_loop_interval,
            5,
            "重启后每房间检查间隔应仍然生效（持久化配置恢复）"
        );
        assert_eq!(
            saved(&f.services.pool, added.id).await.unwrap().url,
            STRANGER_ROOM
        );
    }

    /// 平台的真实报错文本（生产实参形状，取自 douyin.rs 的 `sign_query`）。
    const MESSAGE: &str = "抖音解析能力不可用：本地风控签名(ABogus)与随机指纹生成已因合规移除；当前无合法公开/授权替代链，不能伪造请求成功。请配置官方授权凭证或改用受支持平台。";

    async fn wait_until_sessions(
        pool: &ConnectionPool,
        id: i64,
        want: i64,
        timeout: Duration,
    ) -> bool {
        let started = std::time::Instant::now();
        while started.elapsed() < timeout {
            if sessions_of(pool, id).await >= want {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    /// 这一场是否已被收尾（`ended_at` 落库）。
    async fn wait_until_ended(pool: &ConnectionPool, id: i64, timeout: Duration) -> bool {
        let started = std::time::Instant::now();
        while started.elapsed() < timeout {
            let ended: Option<i64> = sqlx::query_scalar(
                "SELECT ended_at FROM stream_sessions WHERE streamer_id = ? AND kind = 'source'",
            )
            .bind(id)
            .fetch_optional(pool)
            .await
            .unwrap()
            .flatten();
            if ended.is_some() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    async fn wait_until_probe_failure(room: &Arc<Worker>, timeout: Duration) -> bool {
        let started = std::time::Instant::now();
        while started.elapsed() < timeout {
            if room.probe_failures() > 0 {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    /// 重复添加同一直播间：服务层给 `Duplicate`，HTTP 层映射 409，且**不新增**第二个监控/录制任务。
    ///
    /// 走的是真实依赖：临时 SQLite 真库 + 真迁移 + 真 DownloadManager/Monitor，只有插件是替身。
    /// 不用手工 curl 代替：curl 验的是「当时那个进程」，这里验的是「每次构建都重跑的代码路径」。
    #[tokio::test]
    async fn a_duplicate_room_is_rejected_and_maps_to_http_409_without_a_second_monitor() {
        use crate::server::api::access::Caller;
        use crate::server::api::endpoints::post_streamers_endpoint;
        use axum::Json;
        use axum::extract::State;

        let f = fixture().await;
        let url = "https://stuck.example/dup";

        // 第一次：入库 + 入监控
        let first = add_streamer(&f.services, insert(url))
            .await
            .expect("首次添加应成功");
        assert_eq!(
            f.services.managers.get_rooms().await.len(),
            1,
            "应只有 1 个监控任务"
        );

        // 第二次：真实唯一约束冲突 → 服务层 Duplicate
        let second = add_streamer(&f.services, insert(url)).await;
        match &second {
            Err(AddStreamerError::Duplicate(reason)) => {
                assert!(
                    reason.contains(url),
                    "提示里要带上是哪个直播间，实际：{reason}"
                );
            }
            other => panic!("重复添加必须报 Duplicate，实际：{other:?}"),
        }
        assert_eq!(
            f.services.managers.get_rooms().await.len(),
            1,
            "重复添加不得新增第二个监控任务"
        );
        let rooms_after_service = f.services.managers.get_rooms().await;
        assert_eq!(rooms_after_service[0].id(), first.id, "仍是原来那个房间");

        // 库中仍只有一行，且没有产生任何场次（未开录）
        let rows = LiveStreamer::select()
            .fetch_all(&f.services.pool)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "重复添加不得写入第二行");
        assert_eq!(sessions_of(&f.services.pool, first.id).await, 0);

        // 第三段：经真实 HTTP handler 穿过映射层，状态码必须是 409 而不是 500
        let response = post_streamers_endpoint(
            Caller::unrestricted(),
            State(f.services.clone()),
            Json(insert(url)),
        )
        .await;
        let response = response.expect_err("重复添加不应返回成功");
        assert_eq!(
            response.status(),
            axum::http::StatusCode::CONFLICT,
            "重复添加必须是 409，不能是 500「Unknown Error」"
        );
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(
            body.contains("已经在列表里"),
            "409 正文要给出可执行提示，实际：{body}"
        );

        // 穿过 HTTP 层之后依然没有第二个监控任务/场次
        assert_eq!(
            f.services.managers.get_rooms().await.len(),
            1,
            "HTTP 路径重复添加也不得新增监控任务"
        );
        assert_eq!(sessions_of(&f.services.pool, first.id).await, 0);
    }

    /// 非唯一约束的**真实数据库错误**必须留在 `Internal` → HTTP 500，不能被误判成 409。
    ///
    /// 做法：把表改走（真 sqlite 报 `no such table`），不 mock 错误类型。
    /// 这条是 `is_unique_violation` 的负向看守：它一旦「什么错都算唯一」，本用例变红。
    #[tokio::test]
    async fn a_non_unique_database_failure_stays_internal_and_maps_to_http_500() {
        use crate::server::api::access::Caller;
        use crate::server::api::endpoints::post_streamers_endpoint;
        use axum::Json;
        use axum::extract::State;

        let f = fixture().await;
        // 真实 DB 错误：表不存在（不是唯一约束）
        sqlx::query("ALTER TABLE livestreamers RENAME TO livestreamers_moved")
            .execute(&f.services.pool)
            .await
            .unwrap();

        let result = add_streamer(&f.services, insert("https://stuck.example/x")).await;
        assert!(
            matches!(result, Err(AddStreamerError::Internal(_))),
            "非唯一约束的库错误必须报 Internal，实际：{result:?}"
        );

        let response = post_streamers_endpoint(
            Caller::unrestricted(),
            State(f.services.clone()),
            Json(insert("https://stuck.example/x")),
        )
        .await;
        let response = response.expect_err("库错误不应返回成功");
        // 精确 500，不用 is_server_error()：后者会把 503/502 等一并放过，
        // 将来的退化成别的 5xx 就守不住了。这里要钉死「内部错误 = 500」。
        assert_eq!(
            response.status(),
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "真实库错误必须是精确 500（内部错误），既不能是 409，也不能是其它 5xx"
        );
        assert_eq!(
            f.services.managers.get_rooms().await.len(),
            0,
            "库错误不得新增监控任务"
        );
    }
}
