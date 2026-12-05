//! 直播间最近有效封面 / 主播头像接口。
//!
//! - 封面每场直播都可能换：服务端以直播间页面地址作 Referer 去取（页面直连图片 CDN 会被
//!   B 站等按站外 Referer 拒绝），保存到本地并定期刷新，离线时继续返回最近有效图片。
//! - 头像几乎不变：开播时下载一次存到 `data/avatar/`，这里直接读本地文件；
//!   本地还没有（或地址变了）时现场下载一次再返回。
//!
//! 只按已注册主播 id 获取缓存或公共房间元数据，不接受任意代理 URL。
//! 路由注册在 `router()` 里，`--auth` 时与 `/v1/streamers` 同一道登录校验。

use crate::server::common::live_image::{AvatarStore, LiveImage, avatar_store, cover_store};
use crate::server::common::room_metadata::refresh_room_cover;
use crate::server::core::download_manager::DownloadManager;
use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::server::infrastructure::context::{Worker, WorkerStatus};
use axum::Extension;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use std::sync::Arc;
use std::time::Duration;
use tracing::warn;

use crate::server::app::{DesktopAccess, DesktopAccessInfo};

/// `GET /v1/streamers/{id}/cover`：读取最近有效封面；录制时优先刷新为本场封面。
///
/// N6：带令牌的请求才有「刷新/首次拉取」权限；免令牌的 `<img>` 请求只读本地缓存，
/// 未命中直接 404。否则本机任意页面都能用这个豁免接口反复触发服务端出站请求。
pub async fn get_live_cover(
    State(managers): State<Arc<DownloadManager>>,
    State(pool): State<ConnectionPool>,
    access: Option<Extension<DesktopAccessInfo>>,
    Path(id): Path<i64>,
) -> Response {
    let may_fetch = may_refresh_remote(access.as_deref());
    let worker = managers.get_room_by_id(id).await;
    let room_url = match worker.as_deref() {
        Some(worker) => Some(worker.live_streamer.url.clone()),
        None => sqlx::query_scalar::<_, String>("SELECT url FROM livestreamers WHERE id = ?")
            .bind(id)
            .fetch_optional(&pool)
            .await
            .unwrap_or_default(),
    };
    let Some(room_url) = room_url else {
        return (StatusCode::NOT_FOUND, "直播间不存在").into_response();
    };
    if may_fetch {
        let live_cover = resolve_target(worker.as_deref(), LiveImage::Cover)
            .ok()
            .map(|(url, _)| url);
        if cover_store().load(id).await.is_some() {
            // 已有图片立即返回；CDN超时不会延迟旧图，失败时后台刷新保留旧文件。
            tokio::spawn({
                let pool = pool.clone();
                let room_url = room_url.clone();
                async move {
                    refresh_room_cover(&pool, id, &room_url, live_cover.as_deref()).await;
                }
            });
        } else {
            // 新房间首次访问也主动获取元数据；并发请求由刷新注册表合并。
            let _ = tokio::time::timeout(
                Duration::from_secs(20),
                refresh_room_cover(&pool, id, &room_url, live_cover.as_deref()),
            )
            .await;
        }
    }
    if let Some(stored) = cover_store().load(id).await {
        return match cover_store().read_thumbnail(id, &stored).await {
            Ok(image) => image_response(&image.content_type, image.body, "private, max-age=300"),
            Err(error) => {
                warn!(id, error = %error, "读取本地直播间封面失败");
                (StatusCode::INTERNAL_SERVER_ERROR, "读取本地直播间封面失败").into_response()
            }
        };
    }
    (StatusCode::NOT_FOUND, "该直播间没有可用的封面").into_response()
}

/// N6：这次请求能不能向平台 CDN 发起出站拉取。
///
/// 只有带着桌面令牌（或服务器部署根本没挂令牌层）才允许；豁免的 `<img>` 请求只能读缓存。
fn may_refresh_remote(access: Option<&DesktopAccessInfo>) -> bool {
    match access {
        // 没挂令牌层（CLI / 服务器部署）：保持原有行为，由账号鉴权负责。
        None => true,
        Some(DesktopAccessInfo(DesktopAccess::Authorized)) => true,
        Some(DesktopAccessInfo(DesktopAccess::PublicAsset)) => false,
    }
}

/// `GET /v1/streamers/{id}/avatar`：主播头像，读 `data/avatar/` 里的本地文件。
///
/// 正在录制且本地还没有这个地址的头像时，现场下载一次落盘；下载失败退回旧文件。
/// 不在录制时只读本地，没有就 404。
///
/// N6：与封面一致，只有带令牌（或根本没挂令牌层）的请求才允许出站下载；免令牌的
/// `<img>` 请求只读本地缓存，未命中直接 404，避免本机任意页面拿豁免接口刷上游 CDN。
pub async fn get_live_avatar(
    State(managers): State<Arc<DownloadManager>>,
    access: Option<Extension<DesktopAccessInfo>>,
    Path(id): Path<i64>,
) -> Response {
    get_live_avatar_with_store(&managers, access.as_deref(), id, avatar_store()).await
}

/// [`get_live_avatar`] 的实体：store 由调用方传入，生产用全局 [`avatar_store`]，
/// 测试用临时目录 + 计数上游的 store，避免读写真实 `data/avatar/`（Q-E4）。
async fn get_live_avatar_with_store(
    managers: &DownloadManager,
    access: Option<&DesktopAccessInfo>,
    id: i64,
    store: &AvatarStore,
) -> Response {
    let may_fetch = may_refresh_remote(access);
    let Some(worker) = managers.get_room_by_id(id).await else {
        return (StatusCode::NOT_FOUND, "直播间不存在").into_response();
    };
    serve_avatar(&worker, store, may_fetch).await
}

/// 渲染头像。`may_fetch = false` 时只 `load()` 已有文件，绝不 `ensure()`（会出站下载并落盘）。
async fn serve_avatar(worker: &Worker, store: &AvatarStore, may_fetch: bool) -> Response {
    let id = worker.live_streamer.id;
    let stored = if !may_fetch {
        store.load(id).await
    } else {
        match resolve_target(Some(worker), LiveImage::Avatar) {
            Ok((url, referer)) => match store.ensure(id, &url, &referer).await {
                Ok(stored) => Some(stored),
                Err(reason) => {
                    warn!(id, url, reason, "下载主播头像失败，尝试用本地旧文件");
                    store.load(id).await
                }
            },
            Err(_) => store.load(id).await,
        }
    };
    let Some(stored) = stored else {
        return (StatusCode::NOT_FOUND, "该直播间没有可用的头像").into_response();
    };
    match store.read_thumbnail(id, &stored).await {
        Ok(image) => image_response(&image.content_type, image.body, "private, max-age=3600"),
        Err(e) => {
            warn!(id, error = %e, "读取本地头像失败");
            (StatusCode::INTERNAL_SERVER_ERROR, "读取本地头像失败").into_response()
        }
    }
}

/// 从正在录制的 worker 里取出图片地址，以及请求它时要带的 Referer（直播间页面地址）。
fn resolve_target(
    worker: Option<&Worker>,
    kind: LiveImage,
) -> Result<(String, String), (StatusCode, String)> {
    let Some(worker) = worker else {
        return Err((StatusCode::NOT_FOUND, "直播间不存在".to_string()));
    };
    let media = match &*worker.downloader_status.read().unwrap() {
        WorkerStatus::Working(task) => task.live_media(),
        _ => return Err((StatusCode::NOT_FOUND, "直播间未在录制".to_string())),
    };
    let url = match kind {
        LiveImage::Cover => media.cover_url,
        LiveImage::Avatar => media.avatar_url,
    };
    let Some(url) = url.filter(|url| url.starts_with("http://") || url.starts_with("https://"))
    else {
        return Err((
            StatusCode::NOT_FOUND,
            format!("该直播间没有可用的{}", kind.label()),
        ));
    };
    Ok((url, worker.live_streamer.url.clone()))
}

/// 图片的类型来自上游（通用插件的封面是任意网页给的缩略图，可能是带脚本的 SVG），却从本站的源发出：
/// 用 CSP `sandbox` 与 `nosniff` 保证直接打开这个地址时脚本跑不起来，`<img>` 里显示不受影响。
const IMAGE_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; sandbox";

fn image_response(content_type: &str, body: Bytes, cache_control: &'static str) -> Response {
    let mut response = body.into_response();
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(content_type) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(IMAGE_CSP),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::common::download::DownloadTask;
    use crate::server::common::live_image::{ImageFetchPolicy, fetch_image};
    use crate::server::config::Config;
    use crate::server::core::downloader::{DownloaderRuntime, DownloaderType};
    use crate::server::infrastructure::connection_pool::ConnectionManager;
    use crate::server::infrastructure::context::Stage;
    use crate::server::infrastructure::models::live_streamer::LiveStreamer;
    use async_trait::async_trait;
    use axum::body::to_bytes;
    use axum::routing::get;
    use axum::{Router, http::HeaderMap};
    use biliup::downloader::live::{
        DownloaderHint, LivePlugin, LiveRequest, LiveResult, LiveStatus, LiveStream,
    };
    use std::collections::HashMap;
    use std::sync::{Mutex, RwLock};

    /// 只为让 `DownloadManager::add_room` 接受房间地址；检测门在测试里已关，不会被探测。
    struct FixturePlatform;

    #[async_trait]
    impl LivePlugin for FixturePlatform {
        fn name(&self) -> &'static str {
            "fixture"
        }

        fn matches(&self, url: &str) -> bool {
            url.starts_with("https://fixture.example/")
        }

        async fn check_stream(&self, _: LiveRequest) -> LiveResult<LiveStatus> {
            Ok(LiveStatus::Offline)
        }
    }

    fn streamer(url: &str) -> LiveStreamer {
        streamer_with_id(7, url)
    }

    fn streamer_with_id(id: i64, url: &str) -> LiveStreamer {
        LiveStreamer {
            id,
            url: url.to_string(),
            remark: "x".to_string(),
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

    fn live_stream(cover: &str, avatar: Option<&str>) -> LiveStream {
        LiveStream {
            name: "n".into(),
            url: "https://live.bilibili.com/1".into(),
            title: "t".into(),
            date: chrono::Utc::now(),
            live_cover_url: cover.into(),
            avatar_url: avatar.map(str::to_string),
            raw_stream_url: "https://cdn.example/live.flv".into(),
            platform: "bilibili".into(),
            stream_headers: HashMap::new(),
            suffix: "flv".into(),
            danmaku: None,
            downloader_hint: DownloaderHint::StreamGears,
            runtime_options: None,
        }
    }

    fn idle_worker() -> Worker {
        Worker::new(
            streamer("https://live.bilibili.com/1"),
            None,
            Arc::new(RwLock::new(Config::default())),
            Default::default(),
        )
    }

    async fn working_worker(cover: &str, avatar: Option<&str>) -> Worker {
        working_worker_with(streamer("https://live.bilibili.com/1"), cover, avatar).await
    }

    async fn working_worker_with(
        live_streamer: LiveStreamer,
        cover: &str,
        avatar: Option<&str>,
    ) -> Worker {
        let worker = Worker::new(
            live_streamer,
            None,
            Arc::new(RwLock::new(Config::default())),
            Default::default(),
        );
        let stream = live_stream(cover, avatar);
        let task = DownloadTask::new(
            DownloaderRuntime::from_type(DownloaderType::StreamGears),
            &stream,
        );
        worker
            .change_status(Stage::Download, WorkerStatus::Working(Arc::new(task)))
            .await;
        worker
    }

    /// N6：只有带令牌（或根本没挂令牌层）的请求才允许出站刷新；豁免的图片请求只读缓存。
    #[test]
    fn remote_refresh_is_denied_for_token_exempt_asset_requests() {
        assert!(may_refresh_remote(None), "没挂令牌层的部署保持原行为");
        assert!(may_refresh_remote(Some(&DesktopAccessInfo(
            DesktopAccess::Authorized
        ))));
        assert!(
            !may_refresh_remote(Some(&DesktopAccessInfo(DesktopAccess::PublicAsset))),
            "免令牌的 img 请求不能触发上游拉取"
        );
    }

    #[tokio::test]
    async fn only_a_recording_room_with_a_url_resolves_to_a_target() {
        assert_eq!(
            resolve_target(None, LiveImage::Cover)
                .err()
                .map(|(status, _)| status),
            Some(StatusCode::NOT_FOUND)
        );
        assert_eq!(
            resolve_target(Some(&idle_worker()), LiveImage::Cover)
                .err()
                .map(|(status, _)| status),
            Some(StatusCode::NOT_FOUND)
        );

        let working = working_worker("https://i0.hdslb.com/cover.jpg", None).await;
        assert_eq!(
            resolve_target(Some(&working), LiveImage::Cover).unwrap(),
            (
                "https://i0.hdslb.com/cover.jpg".to_string(),
                "https://live.bilibili.com/1".to_string()
            )
        );
        // 没有头像 -> 404，而不是去请求一个空地址
        assert_eq!(
            resolve_target(Some(&working), LiveImage::Avatar)
                .err()
                .map(|(status, _)| status),
            Some(StatusCode::NOT_FOUND)
        );
        // 非 http(s) 地址不代理
        let odd = working_worker("data:image/png;base64,AAAA", None).await;
        assert_eq!(
            resolve_target(Some(&odd), LiveImage::Cover)
                .err()
                .map(|(status, _)| status),
            Some(StatusCode::NOT_FOUND)
        );
    }

    #[tokio::test]
    async fn cover_proxy_fetches_with_the_room_page_as_referer_and_caches_by_url() {
        let seen: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
        let app = Router::new().route(
            "/cover.jpg",
            get({
                let seen = seen.clone();
                move |headers: HeaderMap| {
                    let seen = seen.clone();
                    async move {
                        seen.lock().unwrap().push(
                            headers
                                .get(header::REFERER)
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string),
                        );
                        // 上游没标 content-type，靠文件头识别
                        Bytes::from_static(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10])
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let store = AvatarStore::for_test(dir.path(), LiveImage::Cover);
        let url = format!("http://{addr}/cover.jpg");
        let referer = "https://live.bilibili.com/1";
        let first = store.ensure(7, &url, referer).await.unwrap();
        assert_eq!(first.content_type, "image/jpeg");
        let body = Bytes::from(tokio::fs::read(store.image_path(&first)).await.unwrap());
        assert_eq!(body.len(), 6);
        let second = store.ensure(7, &url, referer).await.unwrap();
        assert_eq!(second, first);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![Some(referer.to_string())],
            "第二次应命中缓存，上游只被请求一次，且带直播间页面作 Referer"
        );

        let response = image_response(&first.content_type, body.clone(), "private, max-age=300");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/jpeg"
        );
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "private, max-age=300"
        );
        assert_eq!(
            to_bytes(response.into_body(), usize::MAX).await.unwrap(),
            body
        );
    }

    /// 封面 / 头像的类型来自上游（通用插件的封面是任意网页给的缩略图），可能是带脚本的 SVG。
    /// 它们从 biliup 自己的源发出：直接打开这个地址时不能让里面的脚本拿着当前登录态跑起来。
    #[test]
    fn proxied_images_cannot_run_scripts_on_our_origin() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>"#;
        let response = image_response(
            "image/svg+xml",
            Bytes::from_static(svg),
            "private, max-age=300",
        );
        let headers = response.headers();
        let csp = headers
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(csp.contains("sandbox"), "{csp:?}");
        assert!(csp.contains("default-src 'none'"), "{csp:?}");
        assert_eq!(
            headers.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
            "nosniff"
        );
    }

    #[tokio::test]
    async fn non_image_upstream_responses_are_not_forwarded() {
        let app = Router::new()
            .route("/html", get(|| async { "<html>403</html>" }))
            .route(
                "/missing",
                get(|| async { (StatusCode::FORBIDDEN, "denied") }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        // 本地测试服务器必然监听回环，用测试策略放行；生产策略只允许公网地址。
        let policy = ImageFetchPolicy::allow_loopback();
        let err = fetch_image(
            &policy,
            &format!("http://{addr}/html"),
            "https://live.bilibili.com/1",
        )
        .await
        .unwrap_err();
        assert!(err.contains("不是图片"), "{err}");
        let err = fetch_image(
            &policy,
            &format!("http://{addr}/missing"),
            "https://live.bilibili.com/1",
        )
        .await
        .unwrap_err();
        assert!(err.contains("403"), "{err}");
    }

    /// 头像接口：录制中首次请求会现场下载落盘；之后（包括不在录制时）直接读本地文件
    #[tokio::test]
    async fn avatar_endpoint_downloads_once_then_serves_the_local_file() {
        let hits = Arc::new(Mutex::new(0usize));
        let app = Router::new().route(
            "/face.png",
            get({
                let hits = hits.clone();
                move || {
                    let hits = hits.clone();
                    async move {
                        *hits.lock().unwrap() += 1;
                        (
                            [("content-type", "image/png")],
                            Bytes::from_static(&[
                                0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1,
                            ]),
                        )
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let store = AvatarStore::for_test(dir.path(), LiveImage::Avatar);
        let url = format!("http://{addr}/face.png");
        let working = working_worker("", Some(&url)).await;

        let response = serve_avatar(&working, &store, true).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/png"
        );
        assert_eq!(
            to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .len(),
            9
        );
        assert_eq!(*hits.lock().unwrap(), 1);

        // 第二次：命中本地文件，上游不再被请求；即使房间已不在录制也能读到
        let again = serve_avatar(&working, &store, true).await;
        let offline = serve_avatar(&idle_worker(), &store, true).await;
        assert_eq!(again.status(), StatusCode::OK);
        assert_eq!(
            offline.status(),
            StatusCode::OK,
            "本地已有文件时不在录制也能读到"
        );
        assert_eq!(*hits.lock().unwrap(), 1, "第二次不该再请求上游");
        assert!(dir.path().join("7.png").is_file());
        assert!(dir.path().join("7.json").is_file());
    }

    /// N6：免令牌的 `<img>` 请求（`may_fetch = false`）只读本地缓存。
    /// 本地没有时直接 404，一次上游请求都不能发；本地有时照常返回且不刷新。
    #[tokio::test]
    async fn public_asset_avatar_never_triggers_an_upstream_fetch() {
        let hits = Arc::new(Mutex::new(0usize));
        let app = Router::new().route(
            "/face.png",
            get({
                let hits = hits.clone();
                move || {
                    let hits = hits.clone();
                    async move {
                        *hits.lock().unwrap() += 1;
                        (
                            [("content-type", "image/png")],
                            Bytes::from_static(&[
                                0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1,
                            ]),
                        )
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let store = AvatarStore::for_test(dir.path(), LiveImage::Avatar);
        let url = format!("http://{addr}/face.png");
        let working = working_worker("", Some(&url)).await;

        // 缓存里没有：只读，不下载，404。
        let missing = serve_avatar(&working, &store, false).await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        assert_eq!(*hits.lock().unwrap(), 0, "免令牌请求不能触发上游拉取");
        assert!(!dir.path().join("7.png").exists());

        // 缓存里已有（由录制流程落盘）：照常返回，且不因地址未变而重新下载。
        store
            .ensure(7, &url, "https://live.bilibili.com/1")
            .await
            .unwrap();
        *hits.lock().unwrap() = 0;
        let served = serve_avatar(&working, &store, false).await;
        assert_eq!(served.status(), StatusCode::OK);
        assert_eq!(*hits.lock().unwrap(), 0, "本地命中时不该再请求上游");

        // 地址变了也一样：免令牌请求不刷新旧头像。
        let changed = working_worker("", Some("http://127.0.0.1:1/other.png")).await;
        let stale = serve_avatar(&changed, &store, false).await;
        assert_eq!(stale.status(), StatusCode::OK, "地址变化时仍返回旧文件");
        assert_eq!(*hits.lock().unwrap(), 0);
    }

    /// N6：handler 层——免令牌（`PublicAsset`）且本地没有头像时必须 404，且一次上游请求都不发。
    /// 这里走真实的 handler 实体（含 `get_room_by_id` 查表），但注入临时目录 store，
    /// 不再依赖「某个 id 大概没落盘到真实 `data/avatar/`」（Q-E4）。
    ///
    /// 对照组用带令牌的同一个请求：它真的下载并落盘，证明「0 次上游请求」是豁免判断的结果，
    /// 而不是地址根本不可达；同时断言它只在 tempdir 落盘、命中数恰为 1。
    #[tokio::test]
    async fn avatar_handler_public_asset_never_fetches_and_authorized_lands_in_injected_store() {
        const ID: i64 = 987_654_321;
        let hits = Arc::new(Mutex::new(0usize));
        let app = Router::new().route(
            "/face.png",
            get({
                let hits = hits.clone();
                move || {
                    let hits = hits.clone();
                    async move {
                        *hits.lock().unwrap() += 1;
                        (
                            [("content-type", "image/png")],
                            Bytes::from_static(&[
                                0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1,
                            ]),
                        )
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        // 注入的头像 store 指向独立临时目录；数据库放另一个目录，便于精确判断头像是否落盘。
        let store_dir = tempfile::tempdir().unwrap();
        let store = AvatarStore::for_test(store_dir.path(), LiveImage::Avatar);
        let db_dir = tempfile::tempdir().unwrap();
        let pool =
            ConnectionManager::new_pool(db_dir.path().join("data.sqlite3").to_str().unwrap())
                .await
                .unwrap();
        let managers = Arc::new(DownloadManager::new(1, 1, pool));
        // 检测门先关上：监控循环不抢跑，Worker 状态在断言期间稳定。
        managers.set_probe_gate(Arc::new(tokio::sync::Semaphore::new(0)));
        managers.add_plugin(Arc::new(FixturePlatform)).await;
        let worker = working_worker_with(
            streamer_with_id(ID, "https://fixture.example/avatar"),
            "",
            Some(&format!("http://{addr}/face.png")),
        )
        .await;
        managers.add_room(worker).await.unwrap();

        // 1) PublicAsset 未命中：只读本地缓存，404，零上游请求，临时目录无任何写入。
        let public = get_live_avatar_with_store(
            &managers,
            Some(&DesktopAccessInfo(DesktopAccess::PublicAsset)),
            ID,
            &store,
        )
        .await;
        assert_eq!(public.status(), StatusCode::NOT_FOUND);
        assert_eq!(*hits.lock().unwrap(), 0, "免令牌请求不能触发上游拉取");
        assert_eq!(
            std::fs::read_dir(store_dir.path()).unwrap().count(),
            0,
            "免令牌未命中不能落盘"
        );

        // 2) Authorized 未命中：真的请求上游一次，且只在注入的 tempdir 落盘。
        let authorized = get_live_avatar_with_store(
            &managers,
            Some(&DesktopAccessInfo(DesktopAccess::Authorized)),
            ID,
            &store,
        )
        .await;
        assert_eq!(authorized.status(), StatusCode::OK, "带令牌应能下载到图片");
        assert_eq!(*hits.lock().unwrap(), 1, "带令牌的请求会尝试上游拉取");
        assert!(
            store_dir.path().join(format!("{ID}.png")).is_file(),
            "图片只应落在注入的临时目录"
        );
        assert!(store_dir.path().join(format!("{ID}.json")).is_file());
        assert!(store.load(ID).await.is_some());
    }
}
