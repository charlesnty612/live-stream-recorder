use super::{
    DownloaderHint, LiveError, LivePlugin, LiveRequest, LiveResult, LiveStatus, LiveStream,
    UrlResolution,
};
use async_trait::async_trait;
use chrono::Utc;
use reqwest::header::CONTENT_TYPE;
use serde_json::{Value, json};
use std::collections::HashMap;
use url::Url;

const APP_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";
/// 分享页背后的公开接口：只认 shortCode，匿名可调，返回带 txSecret 的腾讯云拉流地址。
const SHARE_INFO_API: &str = "https://api.prod.shanxuanwenhua.com/agent-sale-live-center/api/live/v1/open/share/accessible/info";
const LIVE_ROOM_STATUS: i64 = 2;

/// 在场（倪海杉 / 在场纪元）直播。
///
/// 只支持分享链接：
/// `https://middle.prod.shanxuanwenhua.com/#/pages/live/player?shortCode=xxxx`
/// 或同域下带 `shortCode` 的页面。接口返回 roomStatus=2 表示在播，
/// `pullStreamList` 里挑 origin 档的 FLV/HLS，地址带时效签名，
/// 因此每次检测都重新调接口，不能缓存太久。
pub struct Zaichang;

impl Default for Zaichang {
    fn default() -> Self {
        Self
    }
}

impl Zaichang {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl LivePlugin for Zaichang {
    fn name(&self) -> &'static str {
        "Zaichang"
    }

    fn matches(&self, url: &str) -> bool {
        let Ok(parsed) = Url::parse(url) else {
            return false;
        };
        let Some(host) = parsed.host_str() else {
            return false;
        };
        let host = host.to_ascii_lowercase();
        let host_ok = host == "shanxuanwenhua.com" || host.ends_with(".shanxuanwenhua.com");
        host_ok && short_code(url).is_some()
    }

    async fn check_stream(&self, request: LiveRequest) -> LiveResult<LiveStatus> {
        ZaichangLive::new(request).check_stream().await
    }

    /// 在场的一次直播对应一个 shortCode，主播下播再开会生成新链接，
    /// 旧链接只会一直返回「分享链接不存在」。新增时先把这种情况挡下来，
    /// 免得库里多一个永远显示「未开播」的房间。
    async fn resolve_url(&self, request: LiveRequest) -> LiveResult<UrlResolution> {
        let Some(short_code) = short_code(&request.url) else {
            return Err(LiveError::custom("在场分享链接缺少 shortCode"));
        };
        let body = fetch_share_info(&request.client, &short_code).await?;
        if body["code"].as_str() == Some("1") {
            let data = &body["data"];
            if loose_i64(&data["roomStatus"]) == Some(LIVE_ROOM_STATUS) {
                return Ok(UrlResolution::Keep);
            }
            // 链接还在，但指向的那一场已经结束：同一段 shortCode 不会跟到下一场直播
            if let Some(end_time) = data["endTime"].as_str().filter(|time| !time.is_empty()) {
                return Ok(UrlResolution::Rejected(format!(
                    "这条在场分享链接对应的直播已于 {end_time} 结束，无法再监控；\
                     请等主播下次开播后重新复制分享链接"
                )));
            }
            return Ok(UrlResolution::Keep);
        }
        if body["businessCode"].as_str() == Some("20001") {
            return Ok(UrlResolution::Rejected(format!(
                "在场分享链接已失效：{}。这种链接只对应主播的一次直播，下播再开会换新链接，\
                 请粘贴主播当前开播时的分享链接",
                body["msg"].as_str().unwrap_or("分享链接不存在")
            )));
        }
        Err(LiveError::custom(format!(
            "在场分享链接校验失败: {}",
            body["msg"].as_str().unwrap_or("接口返回异常")
        )))
    }
}

struct ZaichangLive {
    client: reqwest::Client,
    url: String,
    name: String,
}

impl ZaichangLive {
    fn new(request: LiveRequest) -> Self {
        Self {
            client: request.client,
            url: request.url,
            name: request.name,
        }
    }

    async fn check_stream(&self) -> LiveResult<LiveStatus> {
        let short_code =
            short_code(&self.url).ok_or_else(|| LiveError::custom("在场分享链接缺少 shortCode"))?;

        let body = fetch_share_info(&self.client, &short_code).await?;

        // code=1 成功；shortCode 不存在时 code=0 / businessCode=20001，按未开播处理。
        if body["code"].as_str() != Some("1") {
            return Ok(LiveStatus::Offline);
        }
        let Some(data) = body.get("data") else {
            return Ok(LiveStatus::Offline);
        };
        if loose_i64(&data["roomStatus"]) != Some(LIVE_ROOM_STATUS) {
            return Ok(LiveStatus::Offline);
        }

        let streams = data["pullStreamList"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let (raw_stream_url, suffix) = pick_stream(&streams)
            .ok_or_else(|| LiveError::custom("在场没有可用的 FLV/HLS 直播流"))?;

        let room_name = data["roomName"].as_str().filter(|value| !value.is_empty());
        let nick_name = data["nickName"].as_str().filter(|value| !value.is_empty());
        let name = nick_name
            .or(room_name)
            .unwrap_or(self.name.as_str())
            .to_string();
        let title = room_name
            .or_else(|| data["roomDesc"].as_str().filter(|value| !value.is_empty()))
            .unwrap_or(name.as_str())
            .to_string();
        let cover = data["roomImage"]
            .as_str()
            .filter(|value| !value.is_empty())
            .unwrap_or_default()
            .to_string();
        let avatar = data["avatar"]
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_string);

        Ok(LiveStatus::Live {
            stream: Box::new(LiveStream {
                name,
                url: self.url.clone(),
                title,
                date: Utc::now(),
                live_cover_url: cover,
                avatar_url: avatar,
                raw_stream_url,
                platform: "zaichang".to_string(),
                stream_headers: HashMap::new(),
                suffix,
                danmaku: None,
                downloader_hint: DownloaderHint::StreamGears,
                runtime_options: None,
            }),
        })
    }
}

/// 调在场公开接口，按 shortCode 取直播信息；HTTP 层失败返回 `Err`，业务失败交给调用方判断。
async fn fetch_share_info(client: &reqwest::Client, short_code: &str) -> LiveResult<Value> {
    let response = client
        .post(SHARE_INFO_API)
        .header(CONTENT_TYPE, "application/json")
        .header(reqwest::header::USER_AGENT, APP_UA)
        .json(&json!({ "shortCode": short_code }))
        .send()
        .await
        .map_err(|err| LiveError::custom(format!("获取在场直播信息失败: {err}")))?;
    if !response.status().is_success() {
        return Err(LiveError::custom(format!(
            "在场直播接口返回 {}",
            response.status()
        )));
    }
    response
        .json()
        .await
        .map_err(|err| LiveError::custom(format!("解析在场直播信息失败: {err}")))
}

/// 从分享链接里取 `shortCode`。它可能在普通 query，也可能在 uni-app 的 hash 路由里：
/// `/#/pages/live/player?shortCode=xxxx`。
fn short_code(raw: &str) -> Option<String> {
    let parsed = Url::parse(raw).ok()?;
    if let Some(code) = query_param(parsed.query(), "shortCode") {
        return Some(code);
    }
    if let Some(fragment) = parsed.fragment() {
        let query = fragment
            .split_once('?')
            .map_or(fragment, |(_, query)| query);
        if let Some(code) = query_param(Some(query), "shortCode") {
            return Some(code);
        }
    }
    // 官方短链：/open/share/shortLink/access/{shortCode}，会 302 到 H5 播放页。
    let segments: Vec<&str> = parsed
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .collect();
    if let Some(position) = segments.iter().position(|segment| *segment == "shortLink") {
        if segments.get(position + 1) == Some(&"access") {
            if let Some(code) = segments.get(position + 2).filter(|code| !code.is_empty()) {
                return Some((*code).to_string());
            }
        }
    }
    None
}

fn query_param(query: Option<&str>, key: &str) -> Option<String> {
    query?.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == key && !value.is_empty()).then(|| value.to_string())
    })
}

fn loose_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

/// 优先 FLV origin，其次 FLV、HLS origin、HLS，最后任意可用协议。
/// `playUrl` 是 percent-encoded 的绝对地址，必须解码后再交给下载器。
fn pick_stream(streams: &[Value]) -> Option<(String, String)> {
    let mut candidates: Vec<(u8, &Value, &'static str)> = streams
        .iter()
        .filter_map(|item| {
            let protocol = item["protocol"].as_str()?.to_ascii_uppercase();
            let quality = item["qualityLevel"]
                .as_str()
                .unwrap_or("")
                .to_ascii_uppercase();
            let (score, suffix) = match (protocol.as_str(), quality.as_str()) {
                ("FLV", "ORIGIN") => (0, "flv"),
                ("FLV", _) => (1, "flv"),
                ("HLS", "ORIGIN") => (2, "m3u8"),
                ("HLS", _) => (3, "m3u8"),
                _ => return None,
            };
            Some((score, item, suffix))
        })
        .collect();
    candidates.sort_by_key(|(score, _, _)| *score);

    let (_, item, suffix) = candidates.first()?;
    let play_url = item["playUrl"].as_str()?;
    let decoded = urlencoding::decode(play_url).ok()?.into_owned();
    Some((decoded, suffix.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_share_links_only() {
        let plugin = Zaichang::new();
        assert!(plugin.matches(
            "https://middle.prod.shanxuanwenhua.com/#/pages/live/player?shortCode=2wxnKG1UNpu"
        ));
        assert!(
            plugin
                .matches("https://api.prod.shanxuanwenhua.com/pages/live/player?shortCode=abc123")
        );
        assert!(!plugin.matches("https://middle.prod.shanxuanwenhua.com/"));
        assert!(!plugin.matches(
            "https://evil.com/?next=https://middle.prod.shanxuanwenhua.com/#/pages/live/player?shortCode=1"
        ));
    }

    #[test]
    fn extracts_short_code_from_hash_and_query() {
        assert_eq!(
            short_code(
                "https://middle.prod.shanxuanwenhua.com/#/pages/live/player?shortCode=2wxnKG1UNpu"
            )
            .as_deref(),
            Some("2wxnKG1UNpu")
        );
        assert_eq!(
            short_code("https://api.prod.shanxuanwenhua.com/live?shortCode=abc&x=1").as_deref(),
            Some("abc")
        );
        assert_eq!(short_code("https://middle.prod.shanxuanwenhua.com/"), None);
    }

    #[test]
    fn extracts_short_code_from_official_short_link() {
        let url = "https://api.prod.shanxuanwenhua.com/agent-sale-live-center/api/live/v1/open/share/shortLink/access/2wyq5LHGwfu";
        assert_eq!(short_code(url).as_deref(), Some("2wyq5LHGwfu"));
        assert!(Zaichang::new().matches(url));
    }

    #[test]
    fn picks_origin_flv_and_decodes_url() {
        let streams = vec![
            json!({ "protocol": "HLS", "qualityLevel": "FHD", "playUrl": "https%3A%2F%2Fa%2Ffhd.m3u8" }),
            json!({ "protocol": "FLV", "qualityLevel": "origin", "playUrl": "https%3A%2F%2Fa%2Forigin.flv%3FtxSecret%3Dx" }),
            json!({ "protocol": "FLV", "qualityLevel": "FHD", "playUrl": "https%3A%2F%2Fa%2Ffhd.flv" }),
        ];
        let (url, suffix) = pick_stream(&streams).unwrap();
        assert_eq!(url, "https://a/origin.flv?txSecret=x");
        assert_eq!(suffix, "flv");
    }

    #[tokio::test]
    #[ignore = "访问真实在场分享接口，按需手动运行；链接过期需换成新的 shortCode"]
    async fn checks_real_share_link() {
        let plugin = Zaichang::new();
        let request = LiveRequest {
            client: reqwest::Client::new(),
            url: "https://middle.prod.shanxuanwenhua.com/#/pages/live/player?shortCode=2wxnKG1UNpu"
                .to_string(),
            name: "test".to_string(),
            options: crate::downloader::live::LiveOptions::default(),
            credentials: crate::downloader::live::LiveCredentials::default(),
        };
        match plugin.check_stream(request).await.unwrap() {
            LiveStatus::Live { stream } => {
                println!(
                    "{} | {} | {}",
                    stream.name, stream.title, stream.raw_stream_url
                );
                assert!(stream.raw_stream_url.starts_with("http"));
            }
            LiveStatus::Offline => panic!("分享链接当前未开播或已失效"),
        }
    }
}
