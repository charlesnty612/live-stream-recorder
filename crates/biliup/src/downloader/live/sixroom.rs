use super::{
    DownloaderHint, LiveError, LivePlugin, LiveRequest, LiveResult, LiveStatus, LiveStream,
};
use async_trait::async_trait;
use chrono::Utc;
use regex::Regex;
use reqwest::header::{REFERER, USER_AGENT};
use serde_json::Value;
use std::collections::HashMap;
use url::Url;

const ROOM_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";
const APP_USER_AGENT: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 16_6 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/16.6 Mobile/15E148 Safari/604.1";
const APP_REFERER: &str = "https://ios.6.cn/?ver=8.0.3&build=4";
const INROOM_API: &str = "https://v.6.cn/coop/mobile/index.php?padapi=coop-mobile-inroom.php";
const FLV_CDN: &str = "https://wlive.6rooms.com/httpflv";

/// 六间房直播（含手机客户端「秀场」）。
///
/// 网页端只暴露 HTTP-FLV：房间页里取主播 ruid，再调手机端 inroom 接口拿 flvtitle，
/// 流地址固定拼 `https://wlive.6rooms.com/httpflv/<flvtitle>.flv`，无需 Cookie/Referer。
pub struct SixRoom {
    re: Regex,
    rid_re: Regex,
}

impl Default for SixRoom {
    fn default() -> Self {
        Self::new()
    }
}

impl SixRoom {
    pub fn new() -> Self {
        Self {
            // 只用于 check_stream 里的 HTML 解析；平台识别走 matches 的 host 判断。
            re: Regex::new(r"(?i)https?://(?:[a-z0-9-]+\.)*6\.cn(?:/|$)").unwrap(),
            rid_re: Regex::new(r#"rid:\s*['"](\d+)['"]"#).unwrap(),
        }
    }
}

#[async_trait]
impl LivePlugin for SixRoom {
    fn name(&self) -> &'static str {
        "SixRoom"
    }

    fn matches(&self, url: &str) -> bool {
        let Some(parsed) = Url::parse(url).ok() else {
            return false;
        };
        let Some(host) = parsed.host_str() else {
            return false;
        };
        let host = host.to_ascii_lowercase();
        let is_sixroom = host == "6.cn" || host.ends_with(".6.cn");
        if !is_sixroom {
            return false;
        }
        // 首页/榜单页不是直播间，交给 General 或者直接判为不支持。
        room_id(&parsed).is_some() && self.re.is_match(url)
    }

    async fn check_stream(&self, request: LiveRequest) -> LiveResult<LiveStatus> {
        SixRoomLive::new(request, self.rid_re.clone())
            .check_stream()
            .await
    }
}

struct SixRoomLive {
    client: reqwest::Client,
    url: String,
    name: String,
    rid_re: Regex,
}

impl SixRoomLive {
    fn new(request: LiveRequest, rid_re: Regex) -> Self {
        Self {
            client: request.client,
            url: request.url,
            name: request.name,
            rid_re,
        }
    }

    async fn check_stream(&self) -> LiveResult<LiveStatus> {
        let parsed =
            Url::parse(&self.url).map_err(|_| LiveError::custom("六间房直播间地址错误"))?;
        let room_id = room_id(&parsed).ok_or_else(|| LiveError::custom("六间房直播间地址错误"))?;
        let page_url = format!("https://v.6.cn/{room_id}");

        // 1) 房间页拿主播 ruid（URL 里的 room_id 和接口要的 ruid 不是同一个值）。
        let response = self
            .client
            .get(&page_url)
            .header(USER_AGENT, ROOM_USER_AGENT)
            .send()
            .await
            .map_err(|err| LiveError::custom(format!("获取六间房房间页失败: {err}")))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(LiveStatus::Offline);
        }
        if !response.status().is_success() {
            return Err(LiveError::custom(format!(
                "六间房房间页返回 {}",
                response.status()
            )));
        }
        let html = response
            .text()
            .await
            .map_err(|err| LiveError::custom(format!("读取六间房房间页失败: {err}")))?;
        let ruid = self
            .rid_re
            .captures(&html)
            .map(|captures| captures[1].to_string())
            .ok_or_else(|| LiveError::custom("六间房房间页缺少主播 rid"))?;

        // 2) 手机端 inroom 接口拿 flvtitle。未开播时 flag 不是 001，或 flvtitle 为空。
        let inroom = self
            .client
            .post(INROOM_API)
            .header(USER_AGENT, APP_USER_AGENT)
            .header(REFERER, APP_REFERER)
            .form(&[
                ("av", "3.1"),
                ("encpass", ""),
                ("logiuid", ""),
                ("project", "v6iphone"),
                ("rate", "1"),
                ("rid", ""),
                ("ruid", ruid.as_str()),
            ])
            .send()
            .await
            .map_err(|err| LiveError::custom(format!("获取六间房直播信息失败: {err}")))?;
        if !inroom.status().is_success() {
            return Err(LiveError::custom(format!(
                "六间房直播接口返回 {}",
                inroom.status()
            )));
        }
        let body: Value = inroom
            .json()
            .await
            .map_err(|err| LiveError::custom(format!("解析六间房直播信息失败: {err}")))?;

        if body["flag"].as_str() != Some("001") {
            return Ok(LiveStatus::Offline);
        }
        let Some(content) = body.get("content") else {
            return Ok(LiveStatus::Offline);
        };
        let room_info = &content["roominfo"];
        if loose_i64(&room_info["status"]) != Some(1) {
            return Ok(LiveStatus::Offline);
        }

        let live_info = &content["liveinfo"];
        let Some(flvtitle) = flvtitle(live_info) else {
            return Ok(LiveStatus::Offline);
        };

        let alias = room_info["alias"]
            .as_str()
            .filter(|value| !value.is_empty());
        let title = live_info["title"]
            .as_str()
            .filter(|value| !value.is_empty())
            .or(alias)
            .unwrap_or(self.name.as_str())
            .to_string();
        let name = alias.unwrap_or(self.name.as_str()).to_string();
        let cover = room_info["uoption"]["picuser"]
            .as_str()
            .filter(|value| !value.is_empty())
            .unwrap_or_default()
            .to_string();
        let raw_stream_url = format!("{FLV_CDN}/{flvtitle}.flv");

        Ok(LiveStatus::Live {
            stream: Box::new(LiveStream {
                name,
                url: self.url.clone(),
                title,
                date: Utc::now(),
                live_cover_url: cover,
                avatar_url: None,
                raw_stream_url,
                platform: "sixroom".to_string(),
                stream_headers: HashMap::new(),
                suffix: "flv".to_string(),
                danmaku: None,
                // 网页端只有 HTTP-FLV，没有 HLS；stream-gears 直接吃 FLV。
                downloader_hint: DownloaderHint::StreamGears,
                runtime_options: None,
            }),
        })
    }
}

fn room_id(url: &Url) -> Option<String> {
    let segment = url.path_segments()?.filter(|s| !s.is_empty()).last()?;
    if (2..=12).contains(&segment.len()) && segment.bytes().all(|b| b.is_ascii_digit()) {
        Some(segment.to_string())
    } else {
        None
    }
}

fn loose_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

/// `liveinfo.content` 在不同房间/版本里可能是对象（键为 "1"）或数组；
/// 取第一个带非空 flvtitle 的条目。
fn flvtitle(live_info: &Value) -> Option<String> {
    let content = &live_info["content"];
    let mut candidates: Vec<&Value> = Vec::new();
    if let Some(item) = content.get("1") {
        candidates.push(item);
    }
    if let Some(item) = content.get(0) {
        candidates.push(item);
    }
    if let Some(map) = content.as_object() {
        candidates.extend(map.values());
    }
    if let Some(items) = content.as_array() {
        candidates.extend(items.iter());
    }

    candidates
        .into_iter()
        .filter_map(|item| item.get("flvtitle").and_then(Value::as_str))
        .find(|value| !value.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::downloader::live::{LiveCredentials, LiveOptions};

    #[test]
    fn matches_sixroom_rooms() {
        let plugin = SixRoom::new();
        assert!(plugin.matches("https://v.6.cn/10170"));
        assert!(plugin.matches("https://m.6.cn/10170"));
        assert!(plugin.matches("https://v.6.cn/profile/10170"));
        assert!(plugin.matches("https://www.6.cn/10170/"));
        assert!(!plugin.matches("https://v.6.cn/"));
        assert!(!plugin.matches("https://example.com/10170"));
        assert!(!plugin.matches("https://v.6.cn/abc"));
        // 子串匹配陷阱：其它站点把 6.cn 放在 query 里不应命中。
        assert!(!plugin.matches("https://evil.com/?next=https://v.6.cn/10170"));
    }

    #[test]
    fn extracts_room_id_from_link_forms() {
        for (url, expected) in [
            ("https://v.6.cn/10170", Some("10170")),
            ("https://v.6.cn/profile/10170", Some("10170")),
            ("https://m.6.cn/10170/?from=share", Some("10170")),
            ("https://v.6.cn/", None),
            ("https://v.6.cn/abc", None),
        ] {
            let parsed = Url::parse(url).unwrap();
            assert_eq!(room_id(&parsed).as_deref(), expected, "{url}");
        }
    }

    #[test]
    fn parses_flvtitle_from_object_and_array() {
        let object = serde_json::json!({
            "content": { "1": { "flvtitle": "v55511076-222511043" } }
        });
        assert_eq!(flvtitle(&object).as_deref(), Some("v55511076-222511043"));

        let array = serde_json::json!({
            "content": [{ "flvtitle": "" }, { "flvtitle": "v1-2" }]
        });
        assert_eq!(flvtitle(&array).as_deref(), Some("v1-2"));
    }

    #[tokio::test]
    #[ignore = "访问真实六间房接口，按需手动运行"]
    async fn checks_real_live_room() {
        let plugin = SixRoom::new();
        let request = LiveRequest {
            client: reqwest::Client::new(),
            url: "https://v.6.cn/10170".to_string(),
            name: "test".to_string(),
            options: LiveOptions::default(),
            credentials: LiveCredentials::default(),
        };
        match plugin.check_stream(request).await.unwrap() {
            LiveStatus::Live { stream } => {
                println!(
                    "{} | {} | {}",
                    stream.name, stream.title, stream.raw_stream_url
                );
                assert!(stream.raw_stream_url.ends_with(".flv"));
            }
            LiveStatus::Offline => panic!("10170 当前未开播，换一个在播房间再测"),
        }
    }
}
