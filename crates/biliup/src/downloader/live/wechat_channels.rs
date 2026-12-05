//! 微信视频号一次性直播流插件。
//!
//! 视频号分享出来的流地址只对当前这一场直播有效，下播后即失效。把真实流地址、
//! 标题与房间名打包进 `wxchannel-stream://` 自定义 scheme 便于长期保存直播间；
//! 检测时解包出真实地址，按 HTTP-FLV / HLS 走对应的录制器。

use super::{
    DownloaderHint, LiveError, LivePlugin, LiveRequest, LiveResult, LiveStatus, LiveStream,
    media_ext_from_url,
};
use async_trait::async_trait;
use chrono::Utc;
use reqwest::header::{RANGE, REFERER, USER_AGENT};
use std::collections::HashMap;
use std::time::Duration;
use url::Url;

/// 一次性直播流的自定义 scheme。
pub const ONESHOT_SCHEME: &str = "wxchannel-stream";
/// 平台标识，写入 `LiveStream.platform`。
pub const ONESHOT_PLATFORM: &str = "wechat_channels";
/// 允许探测的流地址域名白名单（精确匹配或子域名）。
pub const DEFAULT_WHITELIST: &[&str] = &[
    "finder.video.qq.com",
    "channels.weixin.qq.com",
    "weixin.qq.com",
    "video.qq.com",
    "myqcloud.com",
    "tcdnlive.com",
    "liveplay.myqcloud.com",
    "play.qq.com",
];

const CHROME_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";
const CHANNELS_REFERER: &str = "https://channels.weixin.qq.com/";
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PROBE_REDIRECTS: usize = 5;

fn check_redirect_target(hops: usize, target: &str) -> Result<(), &'static str> {
    if hops > MAX_PROBE_REDIRECTS {
        Err("微信视频号直播流重定向次数过多")
    } else if !oneshot_stream_url_allowed(target) {
        Err("微信视频号直播流重定向到了非白名单目标")
    } else {
        Ok(())
    }
}

static PROBE_CLIENT: std::sync::OnceLock<Result<reqwest::Client, String>> =
    std::sync::OnceLock::new();

fn probe_client() -> LiveResult<&'static reqwest::Client> {
    let result = PROBE_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(PROBE_TIMEOUT)
            .redirect(reqwest::redirect::Policy::custom(
                |attempt| match check_redirect_target(
                    attempt.previous().len(),
                    attempt.url().as_str(),
                ) {
                    Ok(()) => attempt.follow(),
                    Err(msg) => attempt.error(msg),
                },
            ))
            .build()
            .map_err(|err| format!("微信视频号探测客户端初始化失败: {err}"))
    });
    result
        .as_ref()
        .map_err(|msg| LiveError::custom(msg.clone()))
}

/// 一次性直播流解码后的完整信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OneshotTarget {
    pub stream_url: String,
    pub title: Option<String>,
    pub name: Option<String>,
}

/// 生成 `wxchannel-stream://live?u=<pct-encoded>&t=<title>&n=<name>`，空值省略。
pub fn encode_oneshot(target: &str, title: Option<&str>, name: Option<&str>) -> String {
    let mut encoded = format!("{ONESHOT_SCHEME}://live?u={}", urlencoding::encode(target));
    if let Some(title) = title.filter(|value| !value.is_empty()) {
        encoded.push_str(&format!("&t={}", urlencoding::encode(title)));
    }
    if let Some(name) = name.filter(|value| !value.is_empty()) {
        encoded.push_str(&format!("&n={}", urlencoding::encode(name)));
    }
    encoded
}

/// 解析一次性直播流；非 oneshot、缺少 u 或地址非法时返回 `None`，不 panic。
/// `Url::query_pairs` 已完成百分号解码，不再二次解码，避免签名里的 `%` 被破坏。
pub fn decode_oneshot(url: &str) -> Option<OneshotTarget> {
    let parsed = Url::parse(url).ok()?;
    if parsed.scheme() != ONESHOT_SCHEME {
        return None;
    }
    let mut stream_url = None;
    let mut title = None;
    let mut name = None;
    for (key, value) in parsed.query_pairs() {
        match key.as_ref() {
            "u" => stream_url = Some(value.into_owned()),
            "t" => title = Some(value.into_owned()),
            "n" => name = Some(value.into_owned()),
            _ => {}
        }
    }
    Some(OneshotTarget {
        stream_url: stream_url.filter(|value| !value.is_empty())?,
        title,
        name,
    })
}

/// 是否为微信视频号一次性直播流 scheme。
pub fn is_oneshot(url: &str) -> bool {
    Url::parse(url).is_ok_and(|parsed| parsed.scheme() == ONESHOT_SCHEME)
}

/// 域名白名单判定：全等或以 `.` + 白名单项结尾。
/// 按边界判断而非子串，避免 `evilvideo.qq.com` 命中 `video.qq.com`。
pub fn host_is_wechat(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    DEFAULT_WHITELIST
        .iter()
        .any(|entry| host == *entry || host.ends_with(&format!(".{entry}")))
}

/// 校验 oneshot 内层流地址是否为允许探测/录制的目标（BUG-04：防 SSRF）。
/// 内层 `u=` 来自不可信的用户提交：必须限定 http/https + 视频号域名白名单，
/// 且拒绝任何 IP 字面量（白名单只有域名，裸 IP 一律不允许，覆盖回环/私网/链路本地/元数据）。
pub fn oneshot_stream_url_allowed(stream_url: &str) -> bool {
    let Ok(parsed) = Url::parse(stream_url) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    // 裸 IP 字面量（含 IPv4/IPv6）不在域名白名单语义内，一律拒绝。
    if host.parse::<std::net::IpAddr>().is_ok() {
        return false;
    }
    host_is_wechat(host)
}

/// 判断流地址是否 HLS：扩展名为 m3u8，或 path/query 含 m3u8/hls 线索。
fn stream_url_is_hls(url: &str) -> bool {
    if let Some(ext) = media_ext_from_url(url) {
        return ext == "m3u8";
    }
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    parsed.path().to_ascii_lowercase().contains(".m3u8")
        || parsed.query_pairs().any(|(key, value)| {
            let key = key.as_ref().to_ascii_lowercase();
            if !matches!(key.as_str(), "protocol" | "format" | "type") {
                return false;
            }
            let value = value.as_ref().to_ascii_lowercase();
            value.contains("hls") || value.contains("m3u8")
        })
}

pub struct WechatChannels;

impl Default for WechatChannels {
    fn default() -> Self {
        Self::new()
    }
}

impl WechatChannels {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl LivePlugin for WechatChannels {
    fn name(&self) -> &'static str {
        "WechatChannels"
    }

    fn matches(&self, url: &str) -> bool {
        if is_oneshot(url) {
            return decode_oneshot(url)
                .is_some_and(|target| oneshot_stream_url_allowed(&target.stream_url));
        }
        let Ok(parsed) = Url::parse(url) else {
            return false;
        };
        if !matches!(parsed.scheme(), "http" | "https") {
            return false;
        }
        let Some(host) = parsed.host_str() else {
            return false;
        };
        if !host_is_wechat(host) {
            return false;
        }
        let path = parsed.path().to_ascii_lowercase();
        if path.ends_with(".flv") || path.ends_with(".m3u8") {
            return true;
        }
        parsed.query_pairs().any(|(key, value)| {
            let key = key.as_ref().to_ascii_lowercase();
            if !matches!(key.as_str(), "protocol" | "format" | "type") {
                return false;
            }
            let value = value.as_ref().to_ascii_lowercase();
            value.contains("flv") || value.contains("hls")
        })
    }

    async fn check_stream(&self, request: LiveRequest) -> LiveResult<LiveStatus> {
        let (stream_url, encoded_title, encoded_name) = if is_oneshot(&request.url) {
            let target = decode_oneshot(&request.url)
                .ok_or_else(|| LiveError::custom("微信视频号一次性直播地址解析失败"))?;
            if !oneshot_stream_url_allowed(&target.stream_url) {
                return Err(LiveError::custom(
                    "微信视频号一次性直播地址指向非白名单目标".to_string(),
                ));
            }
            (target.stream_url, target.title, target.name)
        } else {
            (request.url.clone(), None, None)
        };
        let name = encoded_name
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| request.name.clone());
        let title = encoded_title
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| request.name.clone());

        if !oneshot_stream_url_allowed(&stream_url) {
            return Err(LiveError::custom(
                "微信视频号直播流地址指向非白名单目标".to_string(),
            ));
        }

        // 只取 1 字节探测流是否仍可拉，避免把整段直播拉下来。
        // BUG-04：使用复用且 fail-closed 的探测客户端逐跳复核重定向目标，防止 302 跳转至内网/元数据地址。
        let response = tokio::time::timeout(
            PROBE_TIMEOUT,
            probe_client()?
                .get(stream_url.as_str())
                .header(RANGE, "bytes=0-0")
                .header(USER_AGENT, CHROME_USER_AGENT)
                .header(REFERER, CHANNELS_REFERER)
                .send(),
        )
        .await
        .map_err(|_| LiveError::custom("微信视频号直播流探测超时"))?
        .map_err(|err| LiveError::custom(format!("微信视频号直播流探测失败: {err}")))?;

        // 过期的一次性流常返回 401/403/404/410，按未开播处理以免监控反复报错。
        match response.status().as_u16() {
            200 | 206 => {}
            401 | 403 | 404 | 410 => return Ok(LiveStatus::Offline),
            other => {
                return Err(LiveError::custom(format!(
                    "微信视频号直播流返回状态码 {other}"
                )));
            }
        }

        let is_hls = stream_url_is_hls(&stream_url);
        let suffix = media_ext_from_url(&stream_url).unwrap_or_else(|| {
            if is_hls {
                "m3u8".to_string()
            } else {
                "flv".to_string()
            }
        });
        let downloader_hint = if is_hls {
            DownloaderHint::Ffmpeg
        } else {
            DownloaderHint::StreamGears
        };

        // 录制阶段沿用同一套 UA / Referer，否则 CDN 会拒绝拉流。
        let mut stream_headers = HashMap::new();
        stream_headers.insert(USER_AGENT.to_string(), CHROME_USER_AGENT.to_string());
        stream_headers.insert(REFERER.to_string(), CHANNELS_REFERER.to_string());

        Ok(LiveStatus::Live {
            stream: Box::new(LiveStream {
                name,
                url: request.url.clone(),
                title,
                date: Utc::now(),
                live_cover_url: String::new(),
                avatar_url: None,
                raw_stream_url: stream_url,
                platform: ONESHOT_PLATFORM.to_string(),
                stream_headers,
                suffix,
                danmaku: None,
                downloader_hint,
                runtime_options: None,
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oneshot_roundtrip_preserves_chinese_and_signature() {
        let stream = "https://finder.video.qq.com/live/abc.flv?sign=a=1&token=x%2Fy&备注=中文";
        let encoded = encode_oneshot(stream, Some("测试 直播"), Some("主播甲"));
        assert!(encoded.starts_with("wxchannel-stream://live?u="));
        assert!(!encoded.contains("&token="), "签名里的 & 必须被编码");
        let decoded = decode_oneshot(&encoded).expect("oneshot 解码应成功");
        assert_eq!(decoded.stream_url, stream);
        assert_eq!(decoded.title.as_deref(), Some("测试 直播"));
        assert_eq!(decoded.name.as_deref(), Some("主播甲"));
    }

    #[test]
    fn oneshot_omits_empty_optional_fields() {
        let encoded = encode_oneshot("https://x/flv", None, Some(""));
        assert_eq!(encoded, "wxchannel-stream://live?u=https%3A%2F%2Fx%2Fflv");
        let decoded = decode_oneshot(&encoded).unwrap();
        assert!(decoded.title.is_none());
        assert!(decoded.name.is_none());
    }

    #[test]
    fn oneshot_missing_stream_url_returns_none() {
        assert!(decode_oneshot("wxchannel-stream://live?t=x&n=y").is_none());
        assert!(decode_oneshot("wxchannel-stream://live?u=").is_none());
    }

    #[test]
    fn malformed_urls_do_not_panic() {
        // 完全无法解析的输入：三个判定都应为 false/None，消息带输入便于定位。
        for input in ["", "not a url", "http://[", "%ZZ"] {
            assert!(decode_oneshot(input).is_none(), "decode_oneshot({input:?})");
            assert!(!is_oneshot(input), "is_oneshot({input:?})");
            assert!(!WechatChannels::new().matches(input), "matches({input:?})");
        }

        // `wxchannel-stream:` 是合法绝对 URL：scheme 命中但缺 u，
        // 故 is_oneshot 为真，解码因缺流地址返回 None。
        // BUG-04：matches 对 oneshot 校验内层地址，缺 u 应拒绝（安全收紧）。
        let bare = "wxchannel-stream:";
        assert!(decode_oneshot(bare).is_none(), "decode_oneshot({bare:?})");
        assert!(is_oneshot(bare), "is_oneshot({bare:?})");
        assert!(!WechatChannels::new().matches(bare), "matches({bare:?})");

        // 无效百分号序列经 Url::query_pairs 做 lossy 解码后 u 仍在、内容失真。
        let lossy = "wxchannel-stream://live?u=%FF%FE";
        let decoded = decode_oneshot(lossy).expect("lossy 地址仍应解出 OneshotTarget");
        assert!(decoded.stream_url.contains('\u{FFFD}'), "{decoded:?}");
        assert!(is_oneshot(lossy), "is_oneshot({lossy:?})");
        // BUG-04：内层地址非法时 matches 必须拒绝（安全收紧）。
        assert!(!WechatChannels::new().matches(lossy), "matches({lossy:?})");
    }

    #[test]
    fn detects_oneshot_scheme() {
        assert!(is_oneshot(&encode_oneshot("https://x/flv", None, None)));
        assert!(!is_oneshot("https://finder.video.qq.com/live/abc.flv"));
        assert!(!is_oneshot("garbage"));
    }

    #[test]
    fn oneshot_ssrf_targets_rejected() {
        // BUG-04：内层 u= 指向元数据/回环/私网/非白名单域名/file scheme 一律拒绝。
        for u in [
            "wxchannel-stream://live?u=http%3A%2F%2F169.254.169.254%2Flatest%2Fmeta-data",
            "wxchannel-stream://live?u=http%3A%2F%2F127.0.0.1%3A8080%2Fa.flv",
            "wxchannel-stream://live?u=http%3A%2F%2F192.168.1.1%2Fa.flv",
            "wxchannel-stream://live?u=https%3A%2F%2Fevil.example%2Fa.flv",
            "wxchannel-stream://live?u=file%3A%2F%2F%2Fetc%2Fpasswd",
            "wxchannel-stream://live?u=https%3A%2F%2Fvideo.qq.com.evil.com%2Fa.flv",
        ] {
            let target = decode_oneshot(u).expect("oneshot 应能解出内层地址");
            assert!(
                !oneshot_stream_url_allowed(&target.stream_url),
                "SSRF 目标未被拦截: {u}"
            );
            assert!(!WechatChannels::new().matches(u), "matches({u})");
        }
        assert!(oneshot_stream_url_allowed(
            "https://finder.video.qq.com/live/a.flv"
        ));
        assert!(oneshot_stream_url_allowed(
            "https://liveplay.myqcloud.com/a.flv"
        ));
    }

    #[test]
    fn host_whitelist_uses_boundary_not_substring() {
        assert!(host_is_wechat("video.qq.com"));
        assert!(host_is_wechat("finder.video.qq.com"));
        assert!(host_is_wechat("liveplay.myqcloud.com"));
        assert!(host_is_wechat("CDN.TCDNLIVE.COM"));
        assert!(!host_is_wechat("evilvideo.qq.com"));
        assert!(!host_is_wechat("video.qq.com.evil.com"));
        assert!(!host_is_wechat("example.com"));
    }

    #[test]
    fn matches_flv_m3u8_and_query_hints() {
        let plugin = WechatChannels::new();
        // BUG-04：oneshot 内层必须是白名单域名，占位 URL 改用视频号域名。
        assert!(plugin.matches(&encode_oneshot(
            "https://finder.video.qq.com/x.flv",
            None,
            None
        )));
        assert!(plugin.matches("https://finder.video.qq.com/live/abc.flv"));
        assert!(plugin.matches("https://channels.weixin.qq.com/live/a.M3U8?token=1"));
        assert!(plugin.matches("https://video.qq.com/live?protocol=hls&id=1"));
        assert!(plugin.matches("https://myqcloud.com/live?format=FLV"));
        assert!(!plugin.matches("https://evilvideo.qq.com/live.flv"));
        assert!(!plugin.matches("https://example.com/live.flv"));
        assert!(!plugin.matches("https://finder.video.qq.com/live/index.html"));
        assert!(!plugin.matches("rtmp://finder.video.qq.com/live/abc.flv"));
    }

    #[test]
    fn classifies_hls_and_flv_streams() {
        assert!(stream_url_is_hls("https://finder.video.qq.com/live/a.m3u8"));
        assert!(stream_url_is_hls(
            "https://finder.video.qq.com/live?protocol=hls"
        ));
        assert!(!stream_url_is_hls("https://finder.video.qq.com/live/a.flv"));
        assert!(!stream_url_is_hls(
            "https://finder.video.qq.com/live?format=flv"
        ));
    }

    #[test]
    fn builtin_registration_precedes_general() {
        let plugins = super::super::builtin_plugins();
        let wechat = plugins
            .iter()
            .position(|plugin| plugin.name() == "WechatChannels")
            .expect("WechatChannels 必须注册进内置插件表");
        let general = plugins
            .iter()
            .position(|plugin| plugin.name() == "General")
            .expect("General 必须注册进内置插件表");
        assert!(wechat < general, "WechatChannels 必须排在 General 之前");
    }

    #[test]
    fn redirect_policy_allows_whitelisted_up_to_five_hops_and_blocks_ssrf() {
        for hops in 1..=5 {
            assert!(
                check_redirect_target(hops, "https://finder.video.qq.com/a.flv").is_ok(),
                "白名单域名第 {hops} 跳应允许"
            );
        }
        assert!(
            check_redirect_target(6, "https://finder.video.qq.com/a.flv").is_err(),
            "第 6 跳应被上限拦截"
        );
        for target in [
            "http://169.254.169.254/latest/meta-data",
            "http://127.0.0.1:8080/a.flv",
            "https://evil.example/a.flv",
            "file:///etc/passwd",
        ] {
            assert!(
                check_redirect_target(1, target).is_err(),
                "非白名单目标未被拦截: {target}"
            );
        }
    }

    #[tokio::test]
    async fn probe_client_blocks_302_redirect_to_loopback() {
        use axum::{Router, response::Redirect, routing::get};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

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

        let result = probe_client()
            .unwrap()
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
