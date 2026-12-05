use md5::{Digest, Md5};
use rand::RngCore;
use reqwest::header::{COOKIE, REFERER, USER_AGENT};
use serde::Serialize;
use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36";
const SALT: &str = "A96D855A08C0A9707F8BEF0D9A527E4E";
const DETAIL_API: &str = "https://www.douyin.com/aweme/v1/web/aweme/detail/";
const TTWID_API: &str = "https://www.douyin.com/ttwid/register";
const HOME: &str = "https://www.douyin.com/";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Video,
    Images,
}

#[derive(Debug, Clone, Serialize)]
pub struct QualityView {
    pub label: String,
    pub gear: String,
    pub bitrate: i64,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct QualityChoice {
    pub view: QualityView,
    pub url: String,
}

#[derive(Debug, Clone)]
pub struct ImageAsset {
    pub url: String,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct AudioAsset {
    pub url: String,
    pub title: String,
}

/// 服务端解析结果（不含直链，避免把 CDN 地址暴露给前端后重放/滥用）。
#[derive(Debug, Clone, Serialize)]
pub struct ParsedView {
    pub aweme_id: String,
    pub kind: MediaKind,
    pub title: String,
    pub author: String,
    pub sec_uid: String,
    pub create_time: i64,
    pub cover: String,
    pub duration_ms: i64,
    pub qualities: Vec<QualityView>,
    pub image_count: usize,
    pub has_audio: bool,
}

/// 下载器内部使用的完整解析结果，含媒体直链。
#[derive(Debug, Clone)]
pub struct ParsedDetail {
    pub view: ParsedView,
    pub qualities: Vec<QualityChoice>,
    pub images: Vec<ImageAsset>,
    pub audio: Option<AudioAsset>,
}

#[derive(Default, Clone)]
struct Session {
    ttwid: Option<String>,
    csrf: Option<String>,
    uifid: Option<String>,
    cookie_override: Option<String>,
}

pub struct DouyinShortVideo {
    client: reqwest::Client,
    session: tokio::sync::Mutex<Session>,
}

impl DouyinShortVideo {
    pub fn new(client: reqwest::Client) -> Self {
        Self {
            client,
            session: tokio::sync::Mutex::new(Session::default()),
        }
    }

    /// 下载媒体时带的 Cookie（不参与签名）。
    pub async fn browser_cookie(&self) -> String {
        let session = self.session.lock().await;
        cookie_header(&session)
    }

    /// 导入/清除浏览器或登录窗口里的 Cookie。导入后第一次请求会重新探测 UIFID。
    pub async fn set_cookie(&self, cookie: Option<String>) {
        let mut session = self.session.lock().await;
        *session = Session {
            cookie_override: cookie.filter(|value| !value.trim().is_empty()),
            ..Session::default()
        };
    }

    pub async fn parse_input(&self, input: &str) -> Result<ParsedDetail, String> {
        let url = extract_url(input).ok_or_else(|| "没有找到抖音链接".to_string())?;
        let aweme_id = resolve_aweme_id(&self.client, &url).await?;
        self.fetch_detail(&aweme_id).await
    }

    pub async fn fetch_detail(&self, aweme_id: &str) -> Result<ParsedDetail, String> {
        if !is_aweme_id(aweme_id) {
            return Err("作品 ID 格式不正确".to_string());
        }
        for attempt in 0..2 {
            let session = self.ensure_session().await?;
            let params = signed_query(aweme_id, session.uifid.as_deref().unwrap_or(""))?;
            let cookie = cookie_header(&session);
            let response = self
                .client
                .get(DETAIL_API)
                .query(&params)
                .header(USER_AGENT, UA)
                .header(REFERER, HOME)
                .header(COOKIE, cookie)
                .send()
                .await
                .map_err(|err| format!("请求抖音详情失败: {err}"))?;
            let status = response.status();
            let body = response
                .text()
                .await
                .map_err(|err| format!("读取抖音详情失败: {err}"))?;
            if status == reqwest::StatusCode::FORBIDDEN
                || status == reqwest::StatusCode::UNAUTHORIZED
            {
                if attempt == 0 {
                    // 签名/Cookie 可能过期，清空会话重新引导再试一次。
                    let cookie_override = self.session.lock().await.cookie_override.clone();
                    *self.session.lock().await = Session {
                        cookie_override,
                        ..Session::default()
                    };
                    continue;
                }
                return Err("抖音拒绝了请求，请尝试导入 Cookie 或稍后再试".to_string());
            }
            if !status.is_success() {
                return Err(format!("抖音详情接口返回 {status}"));
            }
            let json: Value = serde_json::from_str(&body)
                .map_err(|err| format!("解析抖音详情 JSON 失败: {err}"))?;
            let detail = json
                .get("aweme_detail")
                .filter(|value| value.is_object())
                .ok_or_else(|| "抖音没有返回作品详情（可能已删除或需要登录）".to_string())?;
            return parse_detail(aweme_id, detail);
        }
        Err("抖音详情请求失败".to_string())
    }

    async fn ensure_session(&self) -> Result<Session, String> {
        let mut session = self.session.lock().await;
        if session.ttwid.is_some() && session.uifid.is_some() {
            return Ok(session.clone());
        }
        if let Some(cookie) = session.cookie_override.clone() {
            apply_cookie(&mut session, &cookie);
        }
        if session.csrf.is_none() {
            session.csrf = Some(random_hex(16));
        }
        if session.ttwid.is_none() {
            let response = self
                .client
                .post(TTWID_API)
                .header(USER_AGENT, UA)
                .header("content-type", "application/json")
                .body(r#"{"aid":6383,"service":"www.douyin.com"}"#)
                .send()
                .await
                .map_err(|err| format!("获取抖音 ttwid 失败: {err}"))?;
            if let Some(ttwid) = cookie_from_headers(response.headers(), "ttwid") {
                session.ttwid = Some(ttwid);
            }
        }
        if session.uifid.is_none() {
            let response = self
                .client
                .get(HOME)
                .header(USER_AGENT, UA)
                .send()
                .await
                .map_err(|err| format!("获取抖音首页失败: {err}"))?;
            if let Some(uifid) = response
                .headers()
                .get("x-tt-trace-host")
                .and_then(|value| value.to_str().ok())
                .filter(|value| !value.is_empty())
            {
                session.uifid = Some(uifid.to_string());
            }
        }
        if session.ttwid.is_none() || session.uifid.is_none() {
            return Err("无法获取抖音签名所需的 ttwid/UIFID，请导入 Cookie".to_string());
        }
        Ok(session.clone())
    }
}

fn signed_query(aweme_id: &str, uifid: &str) -> Result<Vec<(String, String)>, String> {
    if uifid.is_empty() {
        return Err("抖音 UIFID 为空".to_string());
    }
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "系统时间异常".to_string())?
        .as_secs()
        .to_string();
    let mut params = vec![
        ("aweme_id".to_string(), aweme_id.to_string()),
        ("aid".to_string(), "6383".to_string()),
        ("uifid".to_string(), uifid.to_string()),
        ("timestamp".to_string(), timestamp.clone()),
    ];
    let encoded = serde_urlencoded::to_string(&params).map_err(|err| err.to_string())?;
    let signature = md5_hex(format!("{uifid}_{timestamp}_{SALT}_{encoded}"));
    params.push(("x-secsdk-web-signature".to_string(), signature));
    Ok(params)
}

fn md5_hex(input: String) -> String {
    let mut hasher = Md5::new();
    hasher.update(input.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn cookie_header(session: &Session) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(cookie) = &session.cookie_override {
        parts.push(cookie.trim_matches(';').trim().to_string());
    }
    if let Some(ttwid) = &session.ttwid {
        if !parts.iter().any(|part| part.contains("ttwid=")) {
            parts.push(format!("ttwid={ttwid}"));
        }
    }
    if let Some(csrf) = &session.csrf {
        if !parts
            .iter()
            .any(|part| part.contains("passport_csrf_token="))
        {
            parts.push(format!("passport_csrf_token={csrf}"));
        }
    }
    parts.join("; ")
}

fn apply_cookie(session: &mut Session, cookie: &str) {
    for pair in cookie.split(';') {
        let Some((name, value)) = pair.trim().split_once('=') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        match name.to_ascii_lowercase().as_str() {
            "ttwid" => session.ttwid = Some(value.to_string()),
            "passport_csrf_token" => session.csrf = Some(value.to_string()),
            "uifid" | "uifid_temp" | "uifidtemp" => session.uifid = Some(value.to_string()),
            _ => {}
        }
    }
}

fn cookie_from_headers(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    for value in headers.get_all("set-cookie") {
        let Ok(text) = value.to_str() else {
            continue;
        };
        let first = text.split(';').next().unwrap_or(text);
        if let Some((key, val)) = first.split_once('=')
            && key.trim() == name
            && !val.trim().is_empty()
        {
            return Some(val.trim().to_string());
        }
    }
    None
}

/// 抖音短链主机名：严格 `v.douyin.com` 或 `v-*.douyin.com`（BUG-05：防 SSRF）。
fn is_douyin_short_host(host: &str) -> bool {
    host == "v.douyin.com" || (host.starts_with("v-") && host.ends_with(".douyin.com"))
}

pub fn extract_url(input: &str) -> Option<String> {
    for raw in input.split_whitespace() {
        let trimmed = raw.trim_matches(|c: char| {
            matches!(
                c,
                '，' | '。'
                    | '；'
                    | '、'
                    | '）'
                    | ')'
                    | '」'
                    | '』'
                    | '】'
                    | '“'
                    | '”'
                    | '"'
                    | '\''
            )
        });
        if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
            continue;
        }
        let Ok(parsed) = Url::parse(trimmed) else {
            continue;
        };
        let Some(host) = parsed.host_str() else {
            continue;
        };
        let host = host.to_ascii_lowercase();
        let is_douyin = host == "douyin.com"
            || host.ends_with(".douyin.com")
            || host == "iesdouyin.com"
            || host.ends_with(".iesdouyin.com");
        if is_douyin {
            return Some(trimmed.to_string());
        }
        // BUG-05：不再把任意 http(s) URL 当 fallback，否则 v.attacker.com 之类会触发 SSRF。
    }
    None
}

pub async fn resolve_aweme_id(client: &reqwest::Client, url: &str) -> Result<String, String> {
    let parsed = Url::parse(url).map_err(|_| "链接格式不正确".to_string())?;
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let mut final_url = url.to_string();
    // BUG-05：只有抖音官方短链域名才跟随跳转，v.attacker.com 不再发请求。
    if is_douyin_short_host(&host) {
        let response = client
            .get(url)
            .header(USER_AGENT, UA)
            .send()
            .await
            .map_err(|err| format!("解析抖音短链失败: {err}"))?;
        final_url = response.url().to_string();
    }
    if let Some(id) = aweme_id_from_url(&final_url) {
        return Ok(id);
    }
    Err("只支持抖音单条视频/图集链接，主页和合集暂不支持".to_string())
}

pub fn aweme_id_from_url(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    if let Some(pairs) = parsed.query_pairs().find(|(key, _)| key == "modal_id") {
        if is_aweme_id(&pairs.1) {
            return Some(pairs.1.to_string());
        }
    }
    let segments: Vec<&str> = parsed
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .collect();
    for (index, segment) in segments.iter().enumerate() {
        if matches!(*segment, "video" | "note" | "gallery" | "slides" | "share")
            && let Some(next) = segments.get(index + 1)
            && is_aweme_id(next)
        {
            return Some((*next).to_string());
        }
    }
    None
}

pub fn is_aweme_id(value: &str) -> bool {
    (6..=20).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit())
}

fn parse_detail(aweme_id: &str, detail: &Value) -> Result<ParsedDetail, String> {
    let title = detail
        .get("desc")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("抖音作品_{aweme_id}"));
    let author = detail
        .pointer("/author/nickname")
        .and_then(Value::as_str)
        .unwrap_or("抖音作者")
        .to_string();
    let sec_uid = detail
        .pointer("/author/sec_uid")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            detail
                .pointer("/author/uid")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| "unknown".to_string());
    let create_time = detail
        .get("create_time")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let video = detail.get("video").cloned().unwrap_or(Value::Null);
    let duration_ms = video.get("duration").and_then(Value::as_i64).unwrap_or(0);
    let cover = video
        .pointer("/cover/url_list/0")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    let images = parse_images(detail);
    let kind = if images.is_empty() {
        MediaKind::Video
    } else {
        MediaKind::Images
    };
    let (qualities, video_url) = parse_qualities(&video);
    let audio = parse_audio(detail);

    if kind == MediaKind::Video && video_url.is_none() {
        return Err("作品没有可用的视频地址（可能是付费/受限内容）".to_string());
    }
    let cover = if cover.is_empty() {
        images
            .first()
            .map(|image| image.url.clone())
            .unwrap_or_default()
    } else {
        cover
    };

    let view = ParsedView {
        aweme_id: aweme_id.to_string(),
        kind,
        title,
        author,
        sec_uid,
        create_time,
        cover,
        duration_ms,
        qualities: qualities.iter().map(|choice| choice.view.clone()).collect(),
        image_count: images.len(),
        has_audio: audio.is_some(),
    };
    Ok(ParsedDetail {
        view,
        qualities,
        images,
        audio,
    })
}

fn parse_images(detail: &Value) -> Vec<ImageAsset> {
    let mut raw_images: Vec<&Value> = Vec::new();
    if let Some(items) = detail.get("images").and_then(Value::as_array) {
        raw_images.extend(items);
    }
    if raw_images.is_empty()
        && let Some(items) = detail
            .pointer("/image_post_info/images")
            .and_then(Value::as_array)
    {
        raw_images.extend(items);
    }
    raw_images
        .into_iter()
        .filter_map(|image| {
            let url = pick_image_url(image)?;
            Some(ImageAsset {
                url,
                width: image.get("width").and_then(Value::as_i64),
                height: image.get("height").and_then(Value::as_i64),
            })
        })
        .collect()
}

fn pick_image_url(image: &Value) -> Option<String> {
    for key in [
        "watermark_free_download_url_list",
        "origin_image",
        "display_image",
        "download_url_list",
    ] {
        if let Some(value) = image.get(key) {
            if let Some(url) = first_url(value) {
                return Some(url);
            }
        }
    }
    first_url(image)
}

fn first_url(value: &Value) -> Option<String> {
    if let Some(url) = value.as_str() {
        return (!url.is_empty()).then(|| url.to_string());
    }
    if let Some(items) = value.get("url_list").and_then(Value::as_array) {
        return items
            .iter()
            .filter_map(Value::as_str)
            .find(|url| !url.is_empty())
            .map(str::to_string);
    }
    value
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .find(|url| !url.is_empty())
        .map(str::to_string)
}

fn parse_qualities(video: &Value) -> (Vec<QualityChoice>, Option<String>) {
    let mut choices: Vec<QualityChoice> = Vec::new();
    if let Some(items) = video.get("bit_rate").and_then(Value::as_array) {
        for item in items {
            let Some(url) = item
                .pointer("/play_addr/url_list/0")
                .and_then(Value::as_str)
            else {
                continue;
            };
            let gear = item
                .get("gear_name")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let bitrate = item.get("bit_rate").and_then(Value::as_i64).unwrap_or(0);
            let label = label_for_gear(&gear, bitrate);
            if choices.iter().any(|choice| choice.url == url) {
                continue;
            }
            choices.push(QualityChoice {
                view: QualityView {
                    label,
                    gear,
                    bitrate,
                    width: item.get("width").and_then(Value::as_i64),
                    height: item.get("height").and_then(Value::as_i64),
                },
                url: url.to_string(),
            });
        }
    }
    if let Some(url) = video
        .pointer("/play_addr/url_list/0")
        .and_then(Value::as_str)
        && !choices.iter().any(|choice| choice.url == url)
    {
        choices.push(QualityChoice {
            view: QualityView {
                label: "默认".to_string(),
                gear: "default".to_string(),
                bitrate: 0,
                width: None,
                height: None,
            },
            url: url.to_string(),
        });
    }
    choices.sort_by(|a, b| b.view.bitrate.cmp(&a.view.bitrate));
    let video_url = choices
        .first()
        .map(|choice| choice.url.clone())
        .or_else(|| {
            video
                .pointer("/play_addr/url_list/0")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    (choices, video_url)
}

fn label_for_gear(gear: &str, bitrate: i64) -> String {
    for (marker, label) in [
        ("1080", "1080p"),
        ("720", "720p"),
        ("540", "540p"),
        ("480", "480p"),
        ("360", "360p"),
    ] {
        if gear.contains(marker) {
            return label.to_string();
        }
    }
    if bitrate > 0 {
        format!("{}kbps", bitrate / 1000)
    } else {
        gear.to_string()
    }
}

fn parse_audio(detail: &Value) -> Option<AudioAsset> {
    let music = detail.get("music")?;
    let url = first_url(&music.get("play_url").cloned().unwrap_or(Value::Null))?;
    let title = music
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("原声")
        .to_string();
    Some(AudioAsset { url, title })
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    buf.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_douyin_url_from_share_text() {
        let text = "7.43 复制打开抖音，看看【作者的作品】 https://v.douyin.com/abcDEF/ 复制此链接";
        assert_eq!(
            extract_url(text).as_deref(),
            Some("https://v.douyin.com/abcDEF/")
        );
    }

    #[test]
    fn bug05_extract_url_rejects_non_douyin_fallback() {
        // BUG-05：非抖音域名不再作为 fallback 返回（原实现会放行 v.attacker.com 触发 SSRF）。
        assert_eq!(extract_url("https://v.attacker.com/x"), None);
        assert_eq!(extract_url("https://v.evil.com/abc 分享文本"), None);
        // 抖音官方域名仍正常提取。
        assert_eq!(
            extract_url("打开 https://v.douyin.com/abcDEF/ 看看").as_deref(),
            Some("https://v.douyin.com/abcDEF/")
        );
        assert_eq!(
            extract_url("https://www.douyin.com/video/123").as_deref(),
            Some("https://www.douyin.com/video/123")
        );
    }

    #[test]
    fn bug05_only_official_short_hosts_follow_redirect() {
        assert!(is_douyin_short_host("v.douyin.com"));
        assert!(is_douyin_short_host("v-abc.douyin.com"));
        assert!(!is_douyin_short_host("v.attacker.com"));
        assert!(!is_douyin_short_host("v-douyin.com.evil.com"));
        assert!(!is_douyin_short_host("v.iesdouyin.com.attacker.com"));
    }

    #[test]
    fn parses_aweme_id_forms() {
        assert_eq!(
            aweme_id_from_url("https://www.douyin.com/video/6961737553342991651").as_deref(),
            Some("6961737553342991651")
        );
        assert_eq!(
            aweme_id_from_url("https://www.douyin.com/note/6961737553342991651").as_deref(),
            Some("6961737553342991651")
        );
        assert_eq!(
            aweme_id_from_url("https://www.douyin.com/user/x?modal_id=6961737553342991651")
                .as_deref(),
            Some("6961737553342991651")
        );
        assert_eq!(
            aweme_id_from_url("https://www.douyin.com/user/MS4wLjAB"),
            None
        );
    }

    #[test]
    fn signs_query_in_wire_order() {
        let params = signed_query("6961737553342991651", "abc123").unwrap();
        assert_eq!(params[0].0, "aweme_id");
        assert_eq!(params[1].0, "aid");
        assert_eq!(params[2].0, "uifid");
        assert_eq!(params[3].0, "timestamp");
        assert_eq!(params[4].0, "x-secsdk-web-signature");
        assert_eq!(params[4].1.len(), 32);
    }

    #[test]
    fn maps_gear_labels() {
        assert_eq!(label_for_gear("normal_1080_0", 2_000_000), "1080p");
        assert_eq!(label_for_gear("lower_540_0", 1_000_000), "540p");
    }

    #[test]
    fn parses_image_post_and_audio() {
        let detail = serde_json::json!({
            "desc": "图文作品",
            "author": { "nickname": "作者", "sec_uid": "MS4wLjABAAAA" },
            "create_time": 1_700_000_000,
            "images": [
                { "url_list": ["https://p3.douyinpic.com/a.jpg"], "width": 1080, "height": 1440 },
                { "origin_image": { "url_list": ["https://p3.douyinpic.com/b.jpg"] } }
            ],
            "music": {
                "title": "原声",
                "play_url": { "url_list": ["https://sf3.douyinstatic.com/m.mp3"] }
            }
        });
        let parsed = parse_detail("1234567890", &detail).unwrap();
        assert_eq!(parsed.view.kind, MediaKind::Images);
        assert_eq!(parsed.images.len(), 2);
        assert_eq!(
            parsed.audio.unwrap().url,
            "https://sf3.douyinstatic.com/m.mp3"
        );
        assert!(parsed.view.has_audio);
    }

    #[tokio::test]
    #[ignore = "访问真实抖音详情接口，按需手动运行"]
    async fn fetches_real_detail() {
        let client = reqwest::Client::builder()
            .user_agent(UA)
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap();
        let api = DouyinShortVideo::new(client);
        let detail = api.fetch_detail("6961737553342991651").await.unwrap();
        println!(
            "{} | {} | {:?}",
            detail.view.title,
            detail.view.author,
            detail
                .qualities
                .iter()
                .map(|quality| quality.view.label.clone())
                .collect::<Vec<_>>()
        );
        assert!(
            detail
                .qualities
                .iter()
                .any(|quality| quality.url.starts_with("https://"))
        );
    }
}
