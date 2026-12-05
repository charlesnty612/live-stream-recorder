//! One real live video frame for the mosaic region editor. Active recordings are
//! decoded from their latest preview GOP, without opening a second CDN connection.
//! The request accepts a saved room id only: no input URL or local file path.

use crate::server::core::download_manager::DownloadManager;
use crate::server::core::live::live_request;
use crate::server::infrastructure::context::{Worker, WorkerStatus};
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use biliup::downloader::live::{LiveStatus, LiveStream, strip_ws_expire_override};
use biliup::downloader::preview::{PreviewFormat, PreviewHub, SubscribeError};
use bytes::Bytes;
use std::collections::HashSet;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::ChildStdin;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use url::Url;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(15);
const DECODE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_INPUT_BYTES: usize = 20 * 1024 * 1024;
const MAX_JPEG_BYTES: usize = 5 * 1024 * 1024;

static SLOTS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(2)));
static ROOMS: LazyLock<Mutex<HashSet<i64>>> = LazyLock::new(Mutex::default);

/// Do not queue frame requests or let multiple requests for the same room open
/// multiple short-lived connections when that room is not recording.
struct FramePermit {
    room: i64,
    _slot: OwnedSemaphorePermit,
}

impl FramePermit {
    fn acquire(room: i64) -> Result<Self, FrameError> {
        let slot = SLOTS
            .clone()
            .try_acquire_owned()
            .map_err(|_| FrameError::Busy)?;
        if !ROOMS.lock().unwrap().insert(room) {
            return Err(FrameError::Busy);
        }
        Ok(Self { room, _slot: slot })
    }
}

impl Drop for FramePermit {
    fn drop(&mut self) {
        ROOMS.lock().unwrap().remove(&self.room);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum FrameError {
    Missing,
    Offline,
    Busy,
    Unsupported,
    Pending,
    Timeout,
    NoFfmpeg,
    TooLarge,
    Failed,
}

impl FrameError {
    // Keep platform errors, request URLs, process diagnostics and credentials out
    // of both HTTP error responses and tracing. The input here is always pipe:0.
    fn response(self) -> Response {
        let (status, message) = match self {
            Self::Missing => (StatusCode::NOT_FOUND, "直播间不存在，请先保存直播间"),
            Self::Offline => (StatusCode::CONFLICT, "直播间尚未开播，无法获取当前画面"),
            Self::Busy => (
                StatusCode::TOO_MANY_REQUESTS,
                "正在获取直播画面，请稍后重试",
            ),
            Self::Unsupported => (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "当前流不支持取画面；录制中请使用 mesio 或 stream-gears 下载器，未录制的 HLS 流请先开始录制",
            ),
            Self::Pending => (
                StatusCode::SERVICE_UNAVAILABLE,
                "录制尚未提供关键帧或正在重连，请稍后刷新画面",
            ),
            Self::Timeout => (StatusCode::GATEWAY_TIMEOUT, "获取直播画面超时，请稍后重试"),
            Self::NoFfmpeg => (
                StatusCode::SERVICE_UNAVAILABLE,
                "获取直播画面需要 FFmpeg，请检查 FFmpeg 路径配置",
            ),
            Self::TooLarge => (
                StatusCode::SERVICE_UNAVAILABLE,
                "直播画面数据过大，无法取帧",
            ),
            Self::Failed => (
                StatusCode::SERVICE_UNAVAILABLE,
                "获取直播画面失败，请检查直播是否正常及 FFmpeg 是否支持该流的编码",
            ),
        };
        let mut response = (status, message).into_response();
        if matches!(
            status,
            StatusCode::SERVICE_UNAVAILABLE | StatusCode::TOO_MANY_REQUESTS
        ) {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("3"));
        }
        no_store(response)
    }
}

/// `GET /v1/streamers/{id}/mosaic-frame` -> JPEG; no cover fallback.
pub async fn get_mosaic_frame(
    State(managers): State<Arc<DownloadManager>>,
    Path(id): Path<i64>,
) -> Response {
    let result = tokio::time::timeout(REQUEST_TIMEOUT, async {
        let worker = managers
            .get_room_by_id(id)
            .await
            .ok_or(FrameError::Missing)?;
        let _permit = FramePermit::acquire(id)?;
        if let Some(hub) = recording_hub(&worker) {
            return frame_from_hub(&hub).await;
        }
        let plugin = managers
            .plugin_for(&worker.get_streamer().url)
            .await
            .ok_or(FrameError::Unsupported)?;
        let stream = match plugin.check_stream(live_request(&worker)).await {
            Ok(LiveStatus::Live { stream }) => stream,
            Ok(LiveStatus::Offline) => return Err(FrameError::Offline),
            Err(_) => return Err(FrameError::Failed),
        };
        // A monitor may have begun recording while we queried the platform.
        if let Some(hub) = recording_hub(&worker) {
            return frame_from_hub(&hub).await;
        }
        // 取帧地址逐跳校验公网 IP、固定 DNS，跨域时丢掉插件给的敏感头；
        // 凭证与画质仍走与录制同一条 live_request 路径解析。
        frame_from_secure_stream(&stream).await
    })
    .await
    .unwrap_or(Err(FrameError::Timeout));
    match result {
        Ok(jpeg) => {
            let mut response = jpeg.into_response();
            response
                .headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
            response.headers_mut().insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            no_store(response)
        }
        Err(error) => error.response(),
    }
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn recording_hub(worker: &Worker) -> Option<PreviewHub> {
    match &*worker.downloader_status.read().unwrap() {
        WorkerStatus::Working(task) => Some(task.preview().clone()),
        _ => None,
    }
}

async fn frame_from_hub(hub: &PreviewHub) -> Result<Vec<u8>, FrameError> {
    let subscription = hub
        .subscribe_for_decoder(SNAPSHOT_TIMEOUT)
        .await
        .map_err(|error| match error {
            SubscribeError::Unavailable(_) => FrameError::Unsupported,
            SubscribeError::NotAttached => FrameError::Pending,
            SubscribeError::Timeout => FrameError::Timeout,
            SubscribeError::TooManySubscribers(_) => FrameError::Busy,
        })?;
    let format = match subscription.format {
        PreviewFormat::Flv => "flv",
        PreviewFormat::MpegTs => "mpegts",
        PreviewFormat::Fmp4 => "mp4",
    };
    let snapshot = subscription.snapshot.clone();
    // A single snapshot is enough to decode its keyframe; drop the subscription
    // immediately so the decoder does not hold a viewer slot or live broadcasts.
    drop(subscription);
    frame_from_snapshot(format, snapshot).await
}

async fn frame_from_snapshot(format: &str, chunks: Vec<Bytes>) -> Result<Vec<u8>, FrameError> {
    let total = chunks
        .iter()
        .try_fold(0usize, |total, chunk| total.checked_add(chunk.len()))
        .ok_or(FrameError::TooLarge)?;
    if total > MAX_INPUT_BYTES {
        return Err(FrameError::TooLarge);
    }
    decode_frame(Some(format), move |mut stdin| async move {
        for chunk in chunks {
            // The decoder exits after its first frame. BrokenPipe is expected.
            if stdin.write_all(&chunk).await.is_err() {
                break;
            }
        }
        Ok(())
    })
    .await
}

fn media_url(raw: &str) -> Result<Url, FrameError> {
    let url = Url::parse(raw).map_err(|_| FrameError::Unsupported)?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(FrameError::Unsupported);
    }
    Ok(url)
}

/// 仅供受控测试夹具使用：client 由调用方负责。生产路径必须走
/// `frame_from_secure_stream`，它逐跳校验公网地址并固定 DNS。
#[allow(dead_code)]
async fn frame_from_stream(
    client: &reqwest::Client,
    stream: &LiveStream,
) -> Result<Vec<u8>, FrameError> {
    let raw_url =
        strip_ws_expire_override(&stream.raw_stream_url).unwrap_or(&stream.raw_stream_url);
    let url = media_url(raw_url)?;
    if url.path().to_ascii_lowercase().ends_with(".m3u8") {
        return Err(FrameError::Unsupported);
    }
    let mut request = client.get(url).timeout(DECODE_TIMEOUT);
    for (name, value) in &stream.stream_headers {
        request = request.header(name, value);
    }
    let response = request.send().await.map_err(|_| FrameError::Failed)?;
    frame_from_response(response).await
}

/// 把 URL 的 host 解析成一组公网地址，作为 DNS pinning 的输入。
/// 域名走 `lookup_host`，字面 IP 直接用；任一结果非公网就拒绝，避免连到本机、
/// 内网或元数据网段。
async fn resolve_public_addrs(url: &Url) -> Result<(String, Vec<SocketAddr>), FrameError> {
    let host = url
        .host_str()
        .ok_or(FrameError::Unsupported)?
        .trim_matches(['[', ']'])
        .to_owned();
    let port = url.port_or_known_default().ok_or(FrameError::Unsupported)?;
    let addresses: Vec<SocketAddr> = if let Ok(ip) = host.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, port)]
    } else {
        tokio::net::lookup_host((host.as_str(), port))
            .await
            .map_err(|_| FrameError::Failed)?
            .collect()
    };
    if addresses.is_empty()
        || addresses
            .iter()
            .any(|address| !crate::server::workbench::editor::public_http::public(address.ip()))
    {
        return Err(FrameError::Unsupported);
    }
    Ok((host, addresses))
}

/// 逐跳跟随重定向：解析 Location、限制跳数、禁止 https 降级到 http。
fn redirect_target(from: &Url, location: &str, hops: usize) -> Result<Url, FrameError> {
    const MAX_REDIRECTS: usize = 3;
    if hops >= MAX_REDIRECTS {
        return Err(FrameError::Failed);
    }
    let next = from.join(location).map_err(|_| FrameError::Failed)?;
    if from.scheme() == "https" && next.scheme() == "http" {
        return Err(FrameError::Unsupported);
    }
    media_url(next.as_str())?;
    Ok(next)
}

/// 同源（scheme + host + 端口）才继续携带插件给的敏感头；跨域一律剥离。
fn keep_headers(from: &Url, to: &Url) -> bool {
    from.scheme() == to.scheme()
        && from.host_str() == to.host_str()
        && from.port_or_known_default() == to.port_or_known_default()
}

/// 生产取帧：每一跳都把 host 解析并校验为公网地址，用解析结果固定 DNS 后发请求，
/// 手动逐跳跟随重定向并在跨域时丢掉敏感头。
async fn frame_from_secure_stream(stream: &LiveStream) -> Result<Vec<u8>, FrameError> {
    let raw_url =
        strip_ws_expire_override(&stream.raw_stream_url).unwrap_or(&stream.raw_stream_url);
    let mut url = media_url(raw_url)?;
    // 解码 HLS 会让 FFmpeg 的 playlist 打开其它 URL 或文件；正在录制的 HLS 已由 hub 提供安全的 TS/fMP4 字节。
    if url.path().to_ascii_lowercase().ends_with(".m3u8") {
        return Err(FrameError::Unsupported);
    }
    let mut headers = stream.stream_headers.clone();
    let mut hops = 0usize;
    loop {
        let (host, addresses) = resolve_public_addrs(&url).await?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .resolve_to_addrs(&host, &addresses)
            .connect_timeout(Duration::from_secs(5))
            .build()
            .map_err(|_| FrameError::Failed)?;
        let mut request = client.get(url.clone()).timeout(DECODE_TIMEOUT);
        for (name, value) in &headers {
            request = request.header(name, value);
        }
        let response = request.send().await.map_err(|_| FrameError::Failed)?;
        if response.status().is_redirection() {
            let location = response
                .headers()
                .get(header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or(FrameError::Failed)?;
            let next = redirect_target(&url, location, hops)?;
            if !keep_headers(&url, &next) {
                headers.clear();
            }
            url = next;
            hops += 1;
            continue;
        }
        return frame_from_response(response).await;
    }
}

/// 从已打开的响应读取媒体字节并解码；URL/安全校验由调用方完成。
async fn frame_from_response(mut response: reqwest::Response) -> Result<Vec<u8>, FrameError> {
    if !response.status().is_success() {
        return Err(FrameError::Failed);
    }
    media_url(response.url().as_str())?;
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if content_type.contains("mpegurl") {
        return Err(FrameError::Unsupported);
    }
    // 自动探测 demuxer 是安全的：pipe 是唯一白名单，播放列表不可能让 FFmpeg 去取网络/本地路径。
    decode_frame(None, move |mut stdin| async move {
        let mut total = 0usize;
        while let Some(chunk) = response.chunk().await.map_err(|_| FrameError::Failed)? {
            total = total.checked_add(chunk.len()).ok_or(FrameError::TooLarge)?;
            if total > MAX_INPUT_BYTES {
                return Err(FrameError::TooLarge);
            }
            if stdin.write_all(&chunk).await.is_err() {
                break;
            }
        }
        Ok(())
    })
    .await
}

async fn decode_frame<F, Fut>(format: Option<&str>, feed: F) -> Result<Vec<u8>, FrameError>
where
    F: FnOnce(ChildStdin) -> Fut,
    Fut: Future<Output = Result<(), FrameError>>,
{
    let mut command = crate::tools::ffmpeg_command();
    command.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostats",
        "-threads",
        "1",
        "-protocol_whitelist",
        "pipe",
        "-probesize",
        "8388608",
        "-analyzeduration",
        "3000000",
    ]);
    if let Some(format) = format {
        command.args(["-f", format]);
    }
    let mut child = command
        .args(["-i", "pipe:0", "-map", "0:v:0", "-frames:v", "1"])
        // Expand anamorphic pixels before writing JPEG (which has square pixels)
        // and keep the actual frame shape. This is never a fixed 16:9 canvas.
        .args([
            "-vf",
            "scale=w='min(1920,iw*sar)':h='max(2,trunc(ow/dar/2)*2)',setsar=1",
            "-c:v",
            "mjpeg",
            "-q:v",
            "3",
            "-threads",
            "1",
            "-f",
            "image2pipe",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                FrameError::NoFfmpeg
            } else {
                FrameError::Failed
            }
        })?;
    let stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let run = async {
        let read = async {
            let mut jpeg = Vec::new();
            stdout
                .take(MAX_JPEG_BYTES as u64 + 1)
                .read_to_end(&mut jpeg)
                .await
                .map_err(|_| FrameError::Failed)?;
            if jpeg.len() > MAX_JPEG_BYTES {
                return Err(FrameError::TooLarge);
            }
            Ok(jpeg)
        };
        // Cancel upstream reads as soon as one frame has been decoded. Joining
        // feed+read would keep reading a quiet live response until its timeout
        // even after FFmpeg produced a complete JPEG and exited.
        let feed = feed(stdin);
        tokio::pin!(feed, read);
        let jpeg = tokio::select! {
            result = &mut read => result?,
            result = &mut feed => {
                result?;
                read.await?
            }
        };
        let status = child.wait().await.map_err(|_| FrameError::Failed)?;
        if status.success() && jpeg.starts_with(&[0xff, 0xd8]) && jpeg.ends_with(&[0xff, 0xd9]) {
            Ok(jpeg)
        } else {
            Err(FrameError::Failed)
        }
    };
    tokio::time::timeout(DECODE_TIMEOUT, run)
        .await
        .unwrap_or(Err(FrameError::Timeout))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod ssrf_tests {
    use super::*;

    #[tokio::test]
    async fn a_frame_url_resolving_to_private_or_metadata_addresses_is_rejected() {
        for raw in [
            "http://127.0.0.1:8080/live.flv",
            "http://10.0.0.1/live.flv",
            "http://169.254.169.254/latest/meta-data",
            "http://[fd00:ec2::254]/live.flv",
        ] {
            let url = media_url(raw).unwrap();
            assert_eq!(
                resolve_public_addrs(&url).await,
                Err(FrameError::Unsupported),
                "{raw}"
            );
        }
    }

    #[tokio::test]
    async fn a_public_literal_host_resolves_to_pinned_addresses() {
        for (raw, host, port) in [
            ("http://1.1.1.1:8080/live.flv", "1.1.1.1", 8080),
            ("https://8.8.8.8/live.flv", "8.8.8.8", 443),
        ] {
            let url = media_url(raw).unwrap();
            let (resolved, addresses) = resolve_public_addrs(&url).await.unwrap();
            assert_eq!(resolved, host);
            assert!(!addresses.is_empty(), "{raw}");
            assert!(
                addresses.iter().all(|address| {
                    crate::server::workbench::editor::public_http::public(address.ip())
                }),
                "{raw}"
            );
            assert!(
                addresses.iter().all(|address| address.port() == port),
                "{raw}"
            );
        }
    }

    #[test]
    fn a_redirect_cannot_downgrade_https_or_exceed_the_hop_limit() {
        let from = Url::parse("https://cdn.example.com/a.flv").unwrap();
        assert_eq!(
            redirect_target(&from, "http://cdn.example.com/b.flv", 0),
            Err(FrameError::Unsupported)
        );
        assert_eq!(redirect_target(&from, "/b.flv", 3), Err(FrameError::Failed));
        let next = redirect_target(&from, "https://cdn.example.com/b.flv", 0).unwrap();
        assert_eq!(next.as_str(), "https://cdn.example.com/b.flv");
    }

    #[test]
    fn sensitive_headers_are_dropped_when_a_redirect_changes_origin() {
        let a = Url::parse("https://cdn.example.com/a.flv?sig=secret").unwrap();
        let same_origin = Url::parse("https://cdn.example.com/b.flv?sig=secret").unwrap();
        let other_host = Url::parse("https://other.example.com/b.flv").unwrap();
        let other_port = Url::parse("https://cdn.example.com:8443/b.flv").unwrap();
        assert!(keep_headers(&a, &same_origin));
        assert!(!keep_headers(&a, &other_host));
        assert!(!keep_headers(&a, &other_port));
    }
}
