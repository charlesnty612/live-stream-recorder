use crate::server::common::upload::UActor;
use crate::server::common::upload_observation::UploadObservations;
use crate::server::core::monitor::{AddRoomError, Monitor};
use crate::server::core::slots::Slots;
use crate::server::errors::{AppError, AppResult};
use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::server::infrastructure::context::{Stage, Worker, WorkerStatus};
use async_channel::unbounded;
use biliup::downloader::live::LivePlugin;
use error_stack::ResultExt;
use std::sync::Arc;
use tokio::task::JoinHandle;
use tracing::{error, info};

/// 下载管理器
/// 负责管理特定平台的下载任务，包括监控器和插件
pub struct DownloadManager {
    /// 下载插件
    // plugins: Vec<Arc<dyn LivePlugin + Send + Sync>>,
    rooms_handle: Arc<Monitor>,
    pool: ConnectionPool,

    /// 下载池（pool1_size）：同时录制的直播间上限，由 Monitor 在检测开播前占用。
    download_slots: Arc<Slots>,
    /// 上传池（pool2_size）：同时进行的上传流程上限，由上传Actor在处理每条消息前占用。
    upload_slots: Arc<Slots>,
    /// 上传Actor任务句柄
    u_kill: JoinHandle<()>,
    observations: Arc<UploadObservations>,
}

/// 持久化主播的录制暂停状态，供手动暂停与视频号一次性流过期自动暂停共用。
pub(crate) async fn persist_pause(pool: &ConnectionPool, id: i64, paused: bool) -> AppResult<()> {
    sqlx::query("UPDATE livestreamers SET recording_paused = ? WHERE id = ?")
        .bind(paused)
        .bind(id)
        .execute(pool)
        .await
        .change_context(AppError::Custom("保存录制暂停状态失败".into()))?;
    Ok(())
}

impl DownloadManager {
    /// 创建新的下载管理器实例
    ///
    /// # 参数
    /// * `pool1_size` - 下载池容量
    /// * `pool2_size` - 上传池容量
    /// * `pool` - 数据库连接池
    pub fn new(pool1_size: u32, pool2_size: u32, pool: ConnectionPool) -> Self {
        let observations = UploadObservations::new(pool.clone());
        // 创建消息通道
        // BUG-29：全局上传通道改为无界。原先 bounded(16) + force_send 会在积压超过
        // 16 路时挤掉队头消息，导致被挤掉主播的整场投稿永不触发后处理/Webhook。
        // async-channel 2.x 的 unbounded() 返回同一 Sender/Receiver 类型，force_send
        // 在无界队列上永不淘汰消息；积压告警由房间级 backlog_ticker 负责。
        let (up_tx, up_rx) = unbounded();
        let download_slots = Arc::new(Slots::new(pool1_size as usize));
        let upload_slots = Arc::new(Slots::new(pool2_size as usize));

        let rooms_handle = Arc::new(Monitor::new(up_tx, download_slots.clone(), pool.clone()));
        // 创建上传Actor
        let u_actor = UActor::new(up_rx, upload_slots.clone());
        let u_kill = tokio::spawn(u_actor.run());

        Self {
            rooms_handle,
            pool,
            download_slots,
            upload_slots,
            u_kill,
            observations,
        }
    }

    /// BUG-29 回归用：转发到 Monitor，暴露全局上传通道容量（无界为 None）。
    #[cfg(test)]
    pub(crate) fn uploader_capacity(&self) -> Option<usize> {
        self.rooms_handle.uploader_capacity()
    }

    /// 按新配置调整下载池 / 上传池容量，立即生效。
    ///
    /// 调小不会打断正在进行的录制和上传，占用数降到新容量以下后才会开始新的任务。
    pub fn resize_pools(&self, pool1_size: u32, pool2_size: u32) {
        self.download_slots.resize(pool1_size as usize);
        self.upload_slots.resize(pool2_size as usize);
    }

    #[cfg(test)]
    pub(crate) fn set_probe_gate(&self, gate: Arc<tokio::sync::Semaphore>) {
        self.rooms_handle.set_probe_gate(gate);
    }

    /// 下载池当前容量
    pub fn download_pool_size(&self) -> usize {
        self.download_slots.capacity()
    }

    /// 上传池当前容量
    pub fn upload_pool_size(&self) -> usize {
        self.upload_slots.capacity()
    }

    /// 下载池当前占用
    pub fn download_pool_occupied(&self) -> usize {
        self.download_slots.occupied()
    }

    /// 上传池当前占用
    pub fn upload_pool_occupied(&self) -> usize {
        self.upload_slots.occupied()
    }

    /// 上传池本身：一主一备的备机录完后才投的场次也占它的槽位
    pub(crate) fn upload_slots(&self) -> Arc<Slots> {
        self.upload_slots.clone()
    }
    pub(crate) fn upload_observations(&self) -> Arc<UploadObservations> {
        self.observations.clone()
    }

    pub async fn add_plugin(&self, plugin: Arc<dyn LivePlugin + Send + Sync>) {
        let name = plugin.name().to_string();
        self.rooms_handle.add_plugin(plugin).await;
        info!("Added plugin[{}]", name);
    }

    /// 把房间加入监控。三种失败用 [`AddRoomError`] 区分开，不再统一报成
    /// "not supported url"：DB 读失败是 DB 的问题，URL 不支持是插件的问题，
    /// Actor 未响应是 Actor 的问题。
    pub async fn add_room(&self, worker: Worker) -> Result<(), AddRoomError> {
        // 在加入检测队列之前恢复暂停，避免重启时短暂开录。
        match sqlx::query_scalar::<_, bool>(
            "SELECT recording_paused FROM livestreamers WHERE id = ?",
        )
        .bind(worker.id())
        .fetch_optional(&self.pool)
        .await
        {
            Ok(Some(true)) => {
                worker
                    .change_status(Stage::Download, WorkerStatus::Pause)
                    .await
            }
            Ok(_) => {}
            Err(error) => {
                error!(id = worker.id(), %error, "读取录制暂停状态失败，未加入监控");
                return Err(AddRoomError::Database(format!(
                    "读取 livestreamers.recording_paused 失败：{error}"
                )));
            }
        }
        let arc = Arc::new(worker);
        self.rooms_handle.add(arc.clone()).await?;
        Ok(())
    }

    pub(crate) async fn persist_pause(&self, id: i64, paused: bool) -> AppResult<()> {
        self::persist_pause(&self.pool, id, paused).await
    }

    pub async fn del_room(&self, id: i64) {
        self.rooms_handle.del(id).await
    }

    pub async fn get_rooms(&self) -> Vec<Arc<Worker>> {
        self.rooms_handle.get_all().await
    }

    /// 移出工作队列
    pub async fn make_waker(&self, id: i64) {
        self.rooms_handle.make_waker(id).await
    }

    pub async fn wake_waker(&self, id: i64) {
        self.rooms_handle.wake_waker(id).await;
    }

    /// 手动恢复时优先检测该房间，并立即唤醒平台监控循环。
    pub async fn resume_room(&self, id: i64) {
        self.rooms_handle.resume_room(id).await;
    }

    pub async fn get_room_by_id(&self, id: i64) -> Option<Arc<Worker>> {
        self.rooms_handle
            .get_all()
            .await
            .iter()
            .find(|worker| worker.id() == id)
            .cloned()
    }

    /// 按房间 URL 找到对应的平台插件。
    pub async fn plugin_for(&self, url: &str) -> Option<Arc<dyn LivePlugin + Send + Sync>> {
        self.rooms_handle.plugin_for(url).await
    }

    /// 磁盘水位触发后暂停正在录制的房间（可恢复），返回被暂停的房间 id。
    ///
    /// 只动 `Working` 状态的房间；已暂停 / 空闲 / 正在检测的不动。`change_status`
    /// 到 `Pause` 会停掉底层下载任务并关闭场次，房间不再进检测队列。
    /// 注意：这里不持久化 `recording_paused`——这是水位引起的临时暂停，
    /// 空间恢复后由清理任务调 [`Self::resume_rooms`] 恢复；持久化会让它在
    /// 重启后仍是用户级暂停，语义就错了。
    pub async fn pause_working_rooms(&self) -> Vec<i64> {
        let mut paused = Vec::new();
        for worker in self.rooms_handle.get_all().await {
            let is_working = matches!(
                *worker
                    .downloader_status
                    .read()
                    .unwrap_or_else(|error| error.into_inner()),
                WorkerStatus::Working(_)
            );
            if is_working {
                worker
                    .change_status(Stage::Download, WorkerStatus::Pause)
                    .await;
                paused.push(worker.id());
            }
        }
        paused
    }

    /// 恢复水位暂停的房间：只恢复仍处 `Pause` 状态的（用户手动恢复过的不重复动）。
    pub async fn resume_rooms(&self, ids: &[i64]) {
        for &id in ids {
            let Some(worker) = self.rooms_handle.get_worker(id).await else {
                continue;
            };
            let is_paused = matches!(
                *worker
                    .downloader_status
                    .read()
                    .unwrap_or_else(|error| error.into_inner()),
                WorkerStatus::Pause
            );
            if is_paused {
                worker
                    .change_status(Stage::Download, WorkerStatus::Idle)
                    .await;
                self.rooms_handle.resume_room(id).await;
            }
        }
    }

    pub async fn cleanup(&self) {
        let workers = self.rooms_handle.get_all().await;
        // 并发停止所有录制，而不是一个一个等：单个 DownloadTask::stop 最多等 30 秒，
        // 串行处理会让「房间数 × 30 秒」的关机时间远超桌面壳的等待上限。
        // 整体再设一个上限，个别卡住的下载留给进程退出时收尾。
        let stops = workers.iter().map(|worker| async {
            worker
                .change_status(Stage::Download, WorkerStatus::Idle)
                .await;
        });
        let all = futures::future::join_all(stops);
        if tokio::time::timeout(std::time::Duration::from_secs(20), all)
            .await
            .is_err()
        {
            error!("停止全部录制超过 20 秒，剩余任务随进程退出");
        }
        // 录制停完再停监控与 Actor：`Monitor::shutdown` 发 Shutdown 并等 Actor
        // 退出（5 秒上限），`Drop` 只做 abort 兜底。
        self.rooms_handle.shutdown().await;
        info!("Cleanup complete");
    }
}

impl Drop for DownloadManager {
    fn drop(&mut self) {
        // 上传Actor的在途上传任务在它的 JoinSet 里，随它一起取消
        self.u_kill.abort();
        info!("exit download manager");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::common::download::DownloadTask;
    use crate::server::config::Config;
    use crate::server::core::downloader::mesio::Mesio;
    use crate::server::infrastructure::connection_pool::ConnectionManager;
    use crate::server::infrastructure::context::Worker;
    use crate::server::infrastructure::models::live_streamer::LiveStreamer;
    use async_trait::async_trait;
    use biliup::downloader::live::{LivePlugin, LiveRequest, LiveResult, LiveStatus};
    use std::sync::RwLock;
    use std::time::Duration;
    use tokio::sync::Semaphore;

    /// BUG-29: 全局上传通道必须是无界（capacity=None）。把 DownloadManager::new
    /// 的 unbounded() 换回 bounded(16) 时本测试变红——真正守住生产那一行。
    #[tokio::test]
    async fn bug29_global_upload_channel_is_unbounded() {
        let dir = tempfile::tempdir().unwrap();
        let pool = ConnectionManager::new_pool(dir.path().join("data.sqlite3").to_str().unwrap())
            .await
            .unwrap();
        let managers = DownloadManager::new(1, 1, pool);
        assert_eq!(
            managers.uploader_capacity(),
            None,
            "全局上传通道必须无界，否则 force_send 积压时会挤掉整场投稿"
        );
    }

    /// 从不返回开播的平台：房间加进来后只会被检测，不会真的开始录制。
    struct OfflinePlatform;

    #[async_trait]
    impl LivePlugin for OfflinePlatform {
        fn name(&self) -> &'static str {
            "pause-test"
        }

        fn matches(&self, url: &str) -> bool {
            url.starts_with("https://pause.example/")
        }

        async fn check_stream(&self, _request: LiveRequest) -> LiveResult<LiveStatus> {
            Ok(LiveStatus::Offline)
        }
    }

    fn streamer(id: i64, url: &str) -> LiveStreamer {
        LiveStreamer {
            id,
            url: url.to_string(),
            remark: "pause-test".to_string(),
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

    /// 一个“正在录制”的任务：只用来占住 `Working` 状态，不跑真实拉流。
    /// `stop()` 要等 `done_notify`，测试里用暂停时钟快进 30 秒超时。
    fn recording_task() -> Arc<crate::server::common::download::DownloadTask> {
        let stream = serde_json::from_value(serde_json::json!({
            "name": "a", "url": "https://pause.example/1", "title": "t", "date": "2026-01-01T00:00:00Z",
            "live_cover_url": "", "raw_stream_url": "http://127.0.0.1:9/x.flv", "platform": "a",
            "stream_headers": {}, "suffix": "flv", "danmaku": null, "downloader_hint": "StreamGears",
            "runtime_options": null,
        }))
        .unwrap();
        Arc::new(DownloadTask::new(
            crate::server::core::downloader::DownloaderRuntime::Mesio(Mesio::new()),
            &stream,
        ))
    }

    /// I5(2)：水位触发后暂停当前录制（可恢复）——只停 Working 的房间，
    /// 恢复后回到 Idle 并重新进检测队列；暂停不持久化 `recording_paused`。
    #[tokio::test]
    async fn watermark_pause_stops_working_rooms_and_resume_brings_them_back() {
        let dir = tempfile::tempdir().unwrap();
        let pool = ConnectionManager::new_pool(dir.path().join("data.sqlite3").to_str().unwrap())
            .await
            .unwrap();
        let managers = Arc::new(DownloadManager::new(1, 1, pool.clone()));
        // 检测门先关上：监控循环不抢跑，状态断言期间房间不会被重新检测。
        let gate = Arc::new(Semaphore::new(0));
        managers.set_probe_gate(gate);
        managers.add_plugin(Arc::new(OfflinePlatform)).await;
        sqlx::query(
            "INSERT INTO livestreamers (id, url, remark) VALUES (1, 'https://pause.example/1', 'pause-test')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let worker = Worker::new(
            streamer(1, "https://pause.example/1"),
            None,
            Arc::new(RwLock::new(Config::default())),
            Default::default(),
        );
        managers.add_room(worker).await.unwrap();
        let room = managers.get_room_by_id(1).await.unwrap();
        *room
            .downloader_status
            .write()
            .unwrap_or_else(|error| error.into_inner()) = WorkerStatus::Working(recording_task());

        // 未跑过 execute 的任务收不到完成通知：stop 的 30 秒等待用暂停时钟快进。
        tokio::time::pause();
        let pausing = tokio::spawn({
            let managers = managers.clone();
            async move { managers.pause_working_rooms().await }
        });
        tokio::time::advance(Duration::from_secs(31)).await;
        let paused = pausing.await.unwrap();
        tokio::time::resume();
        assert_eq!(paused, vec![1]);
        assert!(matches!(
            *room
                .downloader_status
                .read()
                .unwrap_or_else(|error| error.into_inner()),
            WorkerStatus::Pause
        ));
        assert!(
            !sqlx::query_scalar::<_, bool>(
                "SELECT recording_paused FROM livestreamers WHERE id = 1"
            )
            .fetch_one(&pool)
            .await
            .unwrap(),
            "水位暂停是临时的，不能持久化成用户级暂停"
        );

        managers.resume_rooms(&paused).await;
        assert!(matches!(
            *room
                .downloader_status
                .read()
                .unwrap_or_else(|error| error.into_inner()),
            WorkerStatus::Idle
        ));
        // 再恢复一次也不应重复动（仍是 Idle，不是又进一轮暂停/恢复）。
        managers.resume_rooms(&paused).await;
        assert!(matches!(
            *room
                .downloader_status
                .read()
                .unwrap_or_else(|error| error.into_inner()),
            WorkerStatus::Idle
        ));
    }
}
