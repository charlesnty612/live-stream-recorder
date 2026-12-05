//! 视频号捕获会话 API。
//!
//! 证书安装、代理抓包与流列表由桌面端通过 [`WechatCaptureHost`] 注入；CLI / 服务端不注入，
//! 所有端点走统一降级路径：返回明确原因并引导用户直接粘贴直播流地址。

use crate::server::errors::report_to_response;
use crate::server::infrastructure::models::live_streamer::InsertLiveStreamer;
use crate::server::infrastructure::service_register::ServiceRegister;
use crate::server::services::streamers::{AddStreamerError, add_streamer};
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use biliup::downloader::live::{
    DEFAULT_WHITELIST, LivePlugin, WechatChannels, decode_oneshot, encode_oneshot, is_oneshot,
    oneshot_stream_url_allowed,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::{Arc, OnceLock};

/// 服务端没有桌面嗅探能力时向外说明的统一原因。
const DESKTOP_ONLY: &str = "自动嗅探仅支持桌面端，服务端请直接粘贴直播流地址";

#[derive(Clone, Serialize)]
pub struct CaptureStatus {
    pub available: bool,
    pub cert_installed: bool,
    pub proxy_running: bool,
    pub proxy_port: Option<u16>,
    pub ca_path: Option<String>,
    pub whitelist: Vec<String>,
    pub last_error: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct CapturedStream {
    pub id: String,
    pub url: String,
    pub url_preview: String,
    pub protocol: String,
    pub title: Option<String>,
    pub author: Option<String>,
    pub host: String,
    pub quality_hint: Option<String>,
    pub captured_at: i64,
    pub estimated_ttl_secs: Option<i64>,
    pub content_type: Option<String>,
}

/// 桌面端捕获能力的注入点。trait 定义在服务层，实现放在桌面端，避免服务端依赖 Tauri。
// async_trait 给每个 async 方法加的 must_use 与返回值自带属性重复，属于宏展开告警。
#[allow(clippy::double_must_use)]
#[async_trait::async_trait]
pub trait WechatCaptureHost: Send + Sync {
    fn available(&self) -> bool;
    async fn status(&self) -> CaptureStatus;
    async fn install_cert(&self) -> Result<CaptureStatus, String>;
    async fn uninstall_cert(&self) -> Result<CaptureStatus, String>;
    async fn start(&self) -> Result<CaptureStatus, String>;
    async fn stop(&self) -> Result<CaptureStatus, String>;
    fn streams(&self) -> Vec<CapturedStream>;
}

static CAPTURE_HOST: OnceLock<Arc<dyn WechatCaptureHost>> = OnceLock::new();

pub fn set_capture_host(host: Arc<dyn WechatCaptureHost>) {
    let _ = CAPTURE_HOST.set(host);
}

pub fn capture_available() -> bool {
    CAPTURE_HOST.get().is_some()
}

fn unavailable_status() -> CaptureStatus {
    CaptureStatus {
        available: false,
        cert_installed: false,
        proxy_running: false,
        proxy_port: None,
        ca_path: None,
        whitelist: DEFAULT_WHITELIST
            .iter()
            .map(|host| (*host).to_string())
            .collect(),
        last_error: Some(DESKTOP_ONLY.to_string()),
    }
}

fn error_response(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

fn control_result(result: Result<CaptureStatus, String>) -> Response {
    match result {
        Ok(status) => Json(status).into_response(),
        Err(message) => error_response(StatusCode::BAD_REQUEST, message),
    }
}

/// 把一次捕获记录或用户粘贴的地址解析成要落库的 oneshot 地址与备注。
///
/// 抽成纯函数是为了让请求体校验不依赖数据库与注入的桌面能力。
pub(crate) fn resolve_record_target(
    request: &RecordRequest,
    captured: &[CapturedStream],
) -> Result<RecordTarget, RecordTargetError> {
    let (real_url, title, name) = match request.stream_id.as_deref() {
        Some(id) => {
            let stream = captured
                .iter()
                .find(|stream| stream.id == id)
                .ok_or(RecordTargetError::StreamNotFound)?;
            (
                stream.url.clone(),
                request.title.clone().or_else(|| stream.title.clone()),
                request.name.clone().or_else(|| stream.author.clone()),
            )
        }
        None => {
            let url = request
                .url
                .as_deref()
                .ok_or(RecordTargetError::InvalidUrl)?;
            // BUG-04：oneshot 不能只看 scheme 放行——内层 u= 必须过白名单校验。
            if is_oneshot(url) {
                let target = decode_oneshot(url).ok_or(RecordTargetError::InvalidUrl)?;
                if !oneshot_stream_url_allowed(&target.stream_url) {
                    return Err(RecordTargetError::InvalidUrl);
                }
            } else if !WechatChannels::new().matches(url) {
                return Err(RecordTargetError::InvalidUrl);
            }
            (url.to_string(), request.title.clone(), request.name.clone())
        }
    };
    // 已是 oneshot 的原样保留，避免把 scheme 再包一层。
    let url = if is_oneshot(&real_url) {
        real_url
    } else {
        encode_oneshot(&real_url, title.as_deref(), name.as_deref())
    };
    let remark = name
        .or(title)
        .unwrap_or_else(|| format!("视频号直播_{}", chrono::Local::now().format("%Y%m%d_%H%M")));
    Ok(RecordTarget { url, remark })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordTargetError {
    /// `stream_id` 不在当前捕获列表里（链接已时效下线）。
    StreamNotFound,
    /// 没有地址，或地址不是视频号直播流。
    InvalidUrl,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecordTarget {
    pub url: String,
    pub remark: String,
}

#[derive(Deserialize)]
pub struct RecordRequest {
    pub stream_id: Option<String>,
    pub url: Option<String>,
    pub title: Option<String>,
    pub name: Option<String>,
}

pub async fn status() -> Json<CaptureStatus> {
    match CAPTURE_HOST.get() {
        Some(host) => Json(host.status().await),
        None => Json(unavailable_status()),
    }
}

pub async fn streams() -> Json<Vec<CapturedStream>> {
    Json(
        CAPTURE_HOST
            .get()
            .map(|host| host.streams())
            .unwrap_or_default(),
    )
}

pub async fn install_cert() -> Response {
    match CAPTURE_HOST.get() {
        Some(host) => control_result(host.install_cert().await),
        None => error_response(StatusCode::SERVICE_UNAVAILABLE, DESKTOP_ONLY),
    }
}

pub async fn uninstall_cert() -> Response {
    match CAPTURE_HOST.get() {
        Some(host) => control_result(host.uninstall_cert().await),
        None => error_response(StatusCode::SERVICE_UNAVAILABLE, DESKTOP_ONLY),
    }
}

pub async fn start() -> Response {
    match CAPTURE_HOST.get() {
        Some(host) => control_result(host.start().await),
        None => error_response(StatusCode::SERVICE_UNAVAILABLE, DESKTOP_ONLY),
    }
}

pub async fn stop() -> Response {
    match CAPTURE_HOST.get() {
        Some(host) => control_result(host.stop().await),
        None => error_response(StatusCode::SERVICE_UNAVAILABLE, DESKTOP_ONLY),
    }
}

pub async fn record(
    State(services): State<ServiceRegister>,
    Json(request): Json<RecordRequest>,
) -> Response {
    let captured = CAPTURE_HOST
        .get()
        .map(|host| host.streams())
        .unwrap_or_default();
    let target = match resolve_record_target(&request, &captured) {
        Ok(target) => target,
        Err(RecordTargetError::StreamNotFound) => {
            return error_response(StatusCode::NOT_FOUND, "捕获记录已过期，请重新嗅探");
        }
        Err(RecordTargetError::InvalidUrl) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "只接受视频号直播流地址（.flv / .m3u8）",
            );
        }
    };
    let insert = InsertLiveStreamer {
        url: target.url.clone(),
        remark: target.remark.clone(),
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
    match add_streamer(&services, insert).await {
        Ok(streamer) => Json(json!({
            "streamer_id": streamer.id,
            "url": target.url,
            "remark": target.remark,
        }))
        .into_response(),
        Err(AddStreamerError::UnsupportedUrl) => error_response(
            StatusCode::BAD_REQUEST,
            "只接受视频号直播流地址（.flv / .m3u8）",
        ),
        Err(AddStreamerError::InvalidUrl(reason)) => {
            error_response(StatusCode::BAD_REQUEST, reason)
        }
        Err(AddStreamerError::Duplicate(reason)) => error_response(StatusCode::CONFLICT, reason),
        Err(AddStreamerError::Internal(report)) => report_to_response(report),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use biliup::downloader::live::decode_oneshot;

    /// 没有桌面端注入时所有端点都给出明确降级原因，不能静默返回空状态。
    #[tokio::test]
    async fn without_a_host_everything_degrades_to_the_paste_hint() {
        let status = status().await.0;
        assert!(!status.available);
        assert!(!status.cert_installed);
        assert!(!status.proxy_running);
        assert!(status.proxy_port.is_none());
        assert!(status.ca_path.is_none());
        assert_eq!(
            status.whitelist,
            DEFAULT_WHITELIST
                .iter()
                .map(|host| (*host).to_string())
                .collect::<Vec<_>>()
        );
        let reason = status.last_error.as_deref().unwrap_or_default();
        assert!(reason.contains("仅支持桌面端"), "{reason}");

        // 未注入能力时四个控制端点都返回 503，并带上同一句中文原因。
        for response in [
            install_cert().await,
            uninstall_cert().await,
            start().await,
            stop().await,
        ] {
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
        assert!(streams().await.0.is_empty());
    }

    #[test]
    fn control_results_keep_the_success_and_failure_status_codes() {
        let mut status = unavailable_status();
        status.available = true;
        assert_eq!(control_result(Ok(status)).status(), StatusCode::OK);
        assert_eq!(
            control_result(Err("抓包代理启动失败".into())).status(),
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn an_invalid_or_stale_capture_is_rejected_before_touching_the_database() {
        let unknown = RecordRequest {
            stream_id: Some("gone".into()),
            url: None,
            title: None,
            name: None,
        };
        assert_eq!(
            resolve_record_target(&unknown, &[]),
            Err(RecordTargetError::StreamNotFound)
        );

        let foreign = RecordRequest {
            stream_id: None,
            url: Some("https://example.com/live.flv".into()),
            title: None,
            name: None,
        };
        assert_eq!(
            resolve_record_target(&foreign, &[]),
            Err(RecordTargetError::InvalidUrl)
        );

        let missing = RecordRequest {
            stream_id: None,
            url: None,
            title: None,
            name: None,
        };
        assert_eq!(
            resolve_record_target(&missing, &[]),
            Err(RecordTargetError::InvalidUrl)
        );
    }

    #[test]
    fn a_wechat_m3u8_becomes_a_oneshot_url_that_decodes_back() {
        let request = RecordRequest {
            stream_id: None,
            url: Some("https://finder.video.qq.com/live/abc.m3u8".into()),
            title: Some("测试直播".into()),
            name: Some("主播甲".into()),
        };
        let target = resolve_record_target(&request, &[]).expect("视频号 m3u8 应被接受");
        assert_eq!(target.remark, "主播甲");
        let decoded = decode_oneshot(&target.url).expect("落库地址应是合法 oneshot");
        assert_eq!(
            decoded.stream_url,
            "https://finder.video.qq.com/live/abc.m3u8"
        );
        assert_eq!(decoded.title.as_deref(), Some("测试直播"));
        assert_eq!(decoded.name.as_deref(), Some("主播甲"));
    }

    #[test]
    fn a_captured_stream_supplies_its_own_title_and_author() {
        let captured = CapturedStream {
            id: "capture-1".into(),
            url: "https://finder.video.qq.com/live/ok.flv".into(),
            url_preview: "https://finder.video.qq.com/live/***.flv".into(),
            protocol: "http-flv".into(),
            title: Some("捕获到的标题".into()),
            author: Some("捕获到的主播".into()),
            host: "finder.video.qq.com".into(),
            quality_hint: None,
            captured_at: 1,
            estimated_ttl_secs: Some(600),
            content_type: Some("video/x-flv".into()),
        };
        let request = RecordRequest {
            stream_id: Some(captured.id.clone()),
            url: None,
            title: None,
            name: None,
        };
        let target = resolve_record_target(&request, &[captured]).expect("已捕获记录应被接受");
        assert_eq!(target.remark, "捕获到的主播");
        let decoded = decode_oneshot(&target.url).expect("落库地址应是合法 oneshot");
        assert_eq!(decoded.title.as_deref(), Some("捕获到的标题"));
        assert_eq!(decoded.name.as_deref(), Some("捕获到的主播"));
    }

    #[test]
    fn an_already_encoded_oneshot_is_not_wrapped_twice() {
        let original = encode_oneshot("https://finder.video.qq.com/live/x.flv", None, None);
        let request = RecordRequest {
            stream_id: None,
            url: Some(original.clone()),
            title: None,
            name: None,
        };
        let target = resolve_record_target(&request, &[]).expect("oneshot 应被接受");
        assert_eq!(target.url, original);
        assert!(target.remark.starts_with("视频号直播_"));
    }
}
