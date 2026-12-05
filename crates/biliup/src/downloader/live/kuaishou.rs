use super::{
    DownloaderHint, LiveError, LivePlugin, LiveRequest, LiveResult, LiveStatus, LiveStream,
    media_ext_from_url,
};
use async_trait::async_trait;
use chrono::Utc;
use rand::Rng;
use regex::Regex;
use reqwest::header::{COOKIE, HeaderMap, HeaderValue, REFERER, USER_AGENT};
use serde::Deserialize;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::sleep;
use url::Url;

const KUAISHOU_HOME_URL: &str = "https://live.kuaishou.com";
const KUAISHOU_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
/// 直播间状态直接内嵌在页面里。快手 2025 年起 `livedetail` 接口对未登录请求
/// 一律返回 `result: 2`，只能回到页面解析。
const INITIAL_STATE_MARKER: &str = "__INITIAL_STATE__";
/// 首次 warmup 的随机等待下限（毫秒）。
const DID_WARMUP_MIN_DELAY_MS: u64 = 3000;
/// 首次 warmup 的随机等待上限（毫秒），节流有界。
const DID_WARMUP_MAX_DELAY_MS: u64 = 4000;

/// 进程级 did 缓存与初始化节流。
/// - `did`：已获取的 did（形如 `did=xxx`），命中后不再请求首页，也不再等待；
/// - `init`：初始化串行锁，并发缺 did 时只有一个任务真正执行 warmup（防惊群）；
/// - `warmed`：整个进程只做一次 3–4 秒礼貌等待，连续探测不重复等待。
#[derive(Default)]
struct DidCache {
    did: Mutex<Option<String>>,
    init: Mutex<()>,
    warmed: AtomicBool,
}

pub struct Kuaishou {
    re: Regex,
    /// 进程级 did 缓存，跨 check_stream 复用。
    did_cache: Arc<DidCache>,
}

impl Default for Kuaishou {
    fn default() -> Self {
        Self::new()
    }
}

impl Kuaishou {
    pub fn new() -> Self {
        Self {
            re: Regex::new(
                r"(?:https?://)?(?:(?:live|www|v)\.)?kuaishou\.com|(?:https?://)?(?:(?:livev)\.m\.)?chenzhongtech\.com",
            )
            .unwrap(),
            did_cache: Arc::new(DidCache::default()),
        }
    }
}

#[async_trait]
impl LivePlugin for Kuaishou {
    fn name(&self) -> &'static str {
        "Kuaishou"
    }

    fn matches(&self, url: &str) -> bool {
        self.re.is_match(url)
    }

    async fn check_stream(&self, request: LiveRequest) -> LiveResult<LiveStatus> {
        KuaishouLive::new(request, &self.did_cache)
            .check_stream()
            .await
    }
}

struct KuaishouLive<'a> {
    client: reqwest::Client,
    url: String,
    name: String,
    cookie: Option<String>,
    did_cache: &'a DidCache,
}

impl<'a> KuaishouLive<'a> {
    fn new(request: LiveRequest, did_cache: &'a DidCache) -> Self {
        Self {
            client: request.client,
            url: request.url,
            name: request.name,
            cookie: request.options.kuaishou.cookie,
            did_cache,
        }
    }

    async fn check_stream(&self) -> LiveResult<LiveStatus> {
        let room_id = self.resolve_room_id().await?;
        let did = self.warmup().await?;
        let Some(page) = self.get_room_page(&room_id, did.as_deref()).await? else {
            return Ok(LiveStatus::Offline);
        };
        let Some((live_stream, author)) = parse_live_state(&page)? else {
            return Ok(LiveStatus::Offline);
        };
        if live_stream
            .play_urls
            .as_ref()
            .map(|urls| urls.representations().is_empty())
            .unwrap_or(true)
        {
            return Err(LiveError::custom("快手直播流为空"));
        }
        let raw_stream_url = select_stream_url(&live_stream)?;
        let title = if !live_stream.caption.is_empty() {
            live_stream.caption
        } else if !author.is_empty() {
            author
        } else {
            room_id
        };

        Ok(LiveStatus::Live {
            stream: Box::new(LiveStream {
                name: self.name.clone(),
                url: self.url.clone(),
                title,
                date: Utc::now(),
                live_cover_url: live_stream.cover_url.unwrap_or_default(),
                avatar_url: None,
                suffix: media_ext_from_url(&raw_stream_url).unwrap_or_else(|| "flv".to_string()),
                raw_stream_url,
                platform: "kuaishou".to_string(),
                stream_headers: HashMap::from([
                    ("referer".to_string(), KUAISHOU_HOME_URL.to_string()),
                    ("user-agent".to_string(), KUAISHOU_USER_AGENT.to_string()),
                ]),
                danmaku: None,
                downloader_hint: DownloaderHint::StreamGears,
                runtime_options: None,
            }),
        })
    }

    fn headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static(KUAISHOU_USER_AGENT));
        headers.insert(REFERER, HeaderValue::from_static(KUAISHOU_HOME_URL));
        if let Some(cookie) = &self.cookie
            && let Ok(cookie) = HeaderValue::from_str(cookie)
        {
            headers.insert(COOKIE, cookie);
        }
        headers
    }

    fn headers_with_did(&self, did: Option<&str>) -> HeaderMap {
        let mut headers = self.headers();
        // 配置了 Cookie 就以配置为准，否则复用首页下发的 did，降低被限流的概率。
        if self.cookie.is_none()
            && let Some(did) = did
            && let Ok(value) = HeaderValue::from_str(did)
        {
            headers.insert(COOKIE, value);
        }
        headers
    }

    async fn resolve_room_id(&self) -> LiveResult<String> {
        if let Some(room_id) = extract_room_id(&self.url) {
            return Ok(room_id);
        }
        // 兼容用户省略协议头的地址，以及 v.kuaishou.com 短链。
        let url = if self.url.contains("://") {
            self.url.clone()
        } else {
            format!("https://{}", self.url)
        };
        let resp = self
            .client
            .get(&url)
            .headers(self.headers())
            .send()
            .await
            .map_err(|err| LiveError::custom(format!("解析快手跳转地址失败: {err}")))?;

        extract_room_id(resp.url().as_str()).ok_or_else(|| LiveError::custom("快手直播间地址错误"))
    }

    /// 请求首页拿 did Cookie。
    /// did 在进程内缓存并复用，只有缺失时才真正 warmup；
    /// 连续探测不再重复 3–4 秒等待。
    async fn warmup(&self) -> LiveResult<Option<String>> {
        let client = self.client.clone();
        let headers = self.headers();
        resolve_did(self.did_cache, || async move {
            let resp = client
                .get(KUAISHOU_HOME_URL)
                .headers(headers)
                .send()
                .await
                .map_err(|err| LiveError::custom(format!("请求快手首页失败: {err}")))?;

            Ok(resp
                .cookies()
                .find(|cookie| cookie.name() == "did")
                .map(|cookie| format!("{}={}", cookie.name(), cookie.value())))
        })
        .await
    }

    /// 返回 `None` 表示明确未开播；取不到页面时返回错误，避免把限流误判成下播。
    async fn get_room_page(&self, room_id: &str, did: Option<&str>) -> LiveResult<Option<String>> {
        let text = self
            .client
            .get(format!("{KUAISHOU_HOME_URL}/u/{room_id}"))
            .headers(self.headers_with_did(did))
            .send()
            .await
            .map_err(|err| LiveError::custom(format!("获取快手直播间页面失败: {err}")))?
            .text()
            .await
            .map_err(|err| LiveError::custom(format!("读取快手直播间页面失败: {err}")))?;

        if ["主播尚未开播", "错误代码22"]
            .iter()
            .any(|key| text.contains(key))
        {
            return Ok(None);
        }
        if ["请求过快", "操作太快", "验证码"]
            .iter()
            .any(|key| text.contains(key))
        {
            return Err(LiveError::custom(
                "快手触发访问限制，请在「录制设置 → 快手专用」填写登录 Cookie 后重试",
            ));
        }

        Ok(Some(text))
    }
}

/// 按需取 did 的核心逻辑。
///
/// - 命中进程内缓存时直接复用，既不请求首页也不等待；
/// - 并发缺 did 时用 `init` 锁串行化，只有一个任务真正 warmup（防惊群），
///   其余任务等待后直接命中缓存；
/// - 3–4 秒随机等待整个进程只做一次，连续探测不重复等待，节流有界；
/// - warmup 失败不写缓存，下次调用可以重试恢复。
async fn resolve_did<F, Fut>(cache: &DidCache, fetch: F) -> LiveResult<Option<String>>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = LiveResult<Option<String>>>,
{
    if let Some(did) = cache.did.lock().await.clone() {
        return Ok(Some(did));
    }

    let _guard = cache.init.lock().await;
    // 等待锁期间可能已被其它任务初始化，再次检查避免重复 warmup。
    if let Some(did) = cache.did.lock().await.clone() {
        return Ok(Some(did));
    }

    // 快手对连续请求较敏感：整个进程只做一次随机等待（有界 3–4 秒）。
    if !cache.warmed.swap(true, Ordering::SeqCst) {
        let delay = rand::thread_rng().gen_range(DID_WARMUP_MIN_DELAY_MS..DID_WARMUP_MAX_DELAY_MS);
        sleep(Duration::from_millis(delay)).await;
    }

    let did = fetch().await?;
    if let Some(value) = did.as_ref() {
        *cache.did.lock().await = Some(value.clone());
    }
    Ok(did)
}

fn select_stream_url(live_stream: &KuaishouLiveStream) -> LiveResult<String> {
    live_stream
        .play_urls
        .as_ref()
        .and_then(|urls| {
            urls.representations()
                .iter()
                .filter(|representation| !representation.url.is_empty())
                .max_by_key(|representation| representation.bitrate)
        })
        .map(|representation| representation.url.clone())
        .ok_or_else(|| LiveError::custom("快手可用直播流为空"))
}

/// 从页面里抠出 `__INITIAL_STATE__` 的 JSON 对象。
fn extract_initial_state(html: &str) -> Option<&str> {
    let marker = html.find(INITIAL_STATE_MARKER)?;
    let rest = html[marker + INITIAL_STATE_MARKER.len()..].trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    if !rest.starts_with('{') {
        return None;
    }

    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (index, ch) in rest.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&rest[..index + 1]);
                }
            }
            _ => {}
        }
    }
    None
}

/// 页面里是 JS 对象字面量，会出现 `"authToken":undefined` 这类非 JSON 值。
fn normalize_js_literal(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let mut in_string = false;
    let mut escaped = false;
    while let Some(ch) = rest.chars().next() {
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
        } else if ch == '"' {
            in_string = true;
            out.push(ch);
        } else if let Some(tail) = rest.strip_prefix("undefined") {
            out.push_str("null");
            rest = tail;
            continue;
        } else {
            out.push(ch);
        }
        rest = &rest[ch.len_utf8()..];
    }
    out
}

/// 解析直播间状态；`Ok(None)` 表示未开播。
fn parse_live_state(html: &str) -> LiveResult<Option<(KuaishouLiveStream, String)>> {
    let Some(raw) = extract_initial_state(html) else {
        return Err(LiveError::custom("解析快手直播间数据失败"));
    };
    let state: KuaishouInitialState = serde_json::from_str(&normalize_js_literal(raw))
        .map_err(|err| LiveError::custom(format!("解析快手直播间数据失败: {err}")))?;
    // playList 偶尔会混入推荐位，取第一个真正在播且有流的条目。
    let Some(item) = state.liveroom.and_then(|room| {
        room.play_list
            .into_iter()
            .find(|item| item.is_living && item.live_stream.is_some())
    }) else {
        return Ok(None);
    };
    let Some(live_stream) = item.live_stream else {
        return Ok(None);
    };
    let author = item.author.map(|author| author.name).unwrap_or_default();
    Ok(Some((live_stream, author)))
}

#[derive(Deserialize)]
struct KuaishouInitialState {
    #[serde(default)]
    liveroom: Option<KuaishouRoom>,
}

#[derive(Deserialize)]
struct KuaishouRoom {
    #[serde(default, rename = "playList")]
    play_list: Vec<KuaishouPlayItem>,
}

#[derive(Deserialize)]
struct KuaishouPlayItem {
    #[serde(default, rename = "isLiving")]
    is_living: bool,
    #[serde(default)]
    author: Option<KuaishouAuthor>,
    #[serde(default, rename = "liveStream")]
    live_stream: Option<KuaishouLiveStream>,
}

#[derive(Deserialize)]
struct KuaishouAuthor {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct KuaishouLiveStream {
    #[serde(default)]
    caption: String,
    #[serde(default, rename = "coverUrl")]
    cover_url: Option<String>,
    /// 新版是 `{"h264": {...}, "hevc": {...}}`，旧版是数组。
    #[serde(default, rename = "playUrls")]
    play_urls: Option<KuaishouPlayUrls>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum KuaishouPlayUrls {
    ByCodec(HashMap<String, KuaishouPlayUrl>),
    List(Vec<KuaishouPlayUrl>),
}

impl KuaishouPlayUrls {
    fn representations(&self) -> &[KuaishouRepresentation] {
        match self {
            Self::ByCodec(codecs) => codecs
                .get("h264")
                .or_else(|| codecs.get("hevc"))
                .and_then(|play_url| play_url.adaptation_set.as_ref())
                .map(|set| set.representation.as_slice())
                .unwrap_or_default(),
            Self::List(play_urls) => play_urls
                .iter()
                .find_map(|play_url| play_url.adaptation_set.as_ref())
                .map(|set| set.representation.as_slice())
                .unwrap_or_default(),
        }
    }
}

#[derive(Deserialize)]
struct KuaishouPlayUrl {
    #[serde(default, rename = "adaptationSet")]
    adaptation_set: Option<KuaishouAdaptationSet>,
}

#[derive(Deserialize)]
struct KuaishouAdaptationSet {
    #[serde(default)]
    representation: Vec<KuaishouRepresentation>,
}

#[derive(Deserialize)]
struct KuaishouRepresentation {
    #[serde(default)]
    url: String,
    #[serde(default)]
    bitrate: u64,
}

fn extract_room_id(url: &str) -> Option<String> {
    let normalized = if url.contains("://") {
        url.to_string()
    } else {
        format!("https://{url}")
    };
    let parsed = Url::parse(&normalized).ok()?;
    let path = parsed.path();
    ["/profile/", "/fw/live/", "/u/"].iter().find_map(|marker| {
        path.split_once(marker)
            .and_then(|(_, rest)| rest.split('/').next())
            .and_then(|room_id| room_id.split('?').next())
            .filter(|room_id| !room_id.is_empty())
            .map(str::to_string)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE_PAGE: &str = r#"
        <script>window.__INITIAL_STATE__={"liveroom":{"playList":[{"liveStream":
        {"id":"X26jheXRtIk","playUrls":{"h264":{"adaptationSet":{"representation":[
        {"bitrate":1000,"url":"https://example.com/sd.flv?txSecret=a"},
        {"bitrate":8000,"url":"https://example.com/fhd.flv?txSecret=b"}]},"hevc":{}}},
        "caption":"","coverUrl":"https://example.com/cover.jpg"},"author":{"id":"Ks2411370",
        "name":"测试主播"},"isLiving":true,"authToken":undefined,"config":{}}]},"user":{}};
        (function(){var s;})();</script>
    "#;

    #[test]
    fn room_id_supports_page_and_share_links() {
        assert_eq!(
            extract_room_id("https://live.kuaishou.com/u/Ks2411370"),
            Some("Ks2411370".to_string())
        );
        assert_eq!(
            extract_room_id("https://www.kuaishou.com/profile/3xabc"),
            Some("3xabc".to_string())
        );
        assert_eq!(
            extract_room_id("https://v.m.chenzhongtech.com/fw/live/FF168168CC?cc=share"),
            Some("FF168168CC".to_string())
        );
        assert_eq!(
            extract_room_id("live.kuaishou.com/u/Ks2411370"),
            Some("Ks2411370".to_string())
        );
    }

    #[test]
    fn initial_state_handles_nested_objects_and_braces_in_strings() {
        let html = r#"<script>window.__INITIAL_STATE__ = {"a":{"b":"}{"},"c":1};</script>"#;
        let state = extract_initial_state(html).expect("must find state");
        assert_eq!(state, r#"{"a":{"b":"}{"},"c":1}"#);
    }

    #[test]
    fn js_literal_undefined_becomes_null() {
        assert_eq!(
            normalize_js_literal(r#"{"a":undefined,"b":"undefined"}"#),
            r#"{"a":null,"b":"undefined"}"#
        );
    }

    #[test]
    fn live_page_yields_highest_bitrate_stream() {
        let (stream, author) = parse_live_state(LIVE_PAGE).unwrap().expect("live");
        assert_eq!(author, "测试主播");
        assert_eq!(
            select_stream_url(&stream).unwrap(),
            "https://example.com/fhd.flv?txSecret=b"
        );
    }

    #[test]
    fn offline_room_is_reported_as_offline() {
        let page = r#"<script>window.__INITIAL_STATE__={"liveroom":{"playList":[
            {"isLiving":false,"liveStream":{"playUrls":{"h264":{}}},"author":{"name":"x"}}]}};</script>"#;
        assert!(parse_live_state(page).unwrap().is_none());
    }

    /// 命中进程内缓存时不再调用 warmup，也不重复 3–4 秒等待。
    #[tokio::test(start_paused = true)]
    async fn did_is_cached_and_reused_without_refetch() {
        let cache = DidCache::default();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let first_calls = calls.clone();
        let did = resolve_did(&cache, || async move {
            first_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Some("did=abc".to_string()))
        })
        .await
        .expect("首次 warmup 应成功");
        assert_eq!(did.as_deref(), Some("did=abc"));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // 第二次探测：命中缓存，不再请求、不再等待。
        let start = tokio::time::Instant::now();
        let second_calls = calls.clone();
        let did = resolve_did(&cache, || async move {
            second_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Some("did=should-not-be-used".to_string()))
        })
        .await
        .expect("缓存命中应成功");
        assert_eq!(did.as_deref(), Some("did=abc"));
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "缓存命中时不应再次 warmup"
        );
        // 连续探测不得再触发 3–4 秒等待
        assert!(
            start.elapsed() < std::time::Duration::from_secs(1),
            "缓存命中仍在等待: {:?}",
            start.elapsed()
        );
    }

    /// 并发缺 did 时只初始化一次（防惊群），且失败能恢复。
    #[tokio::test(start_paused = true)]
    async fn concurrent_warmup_initializes_once_and_recovers_after_failure() {
        let cache = std::sync::Arc::new(DidCache::default());
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

        // 8 个并发调用共享同一份缓存
        let mut handles = Vec::new();
        for _ in 0..8 {
            let cache = cache.clone();
            let calls = calls.clone();
            handles.push(tokio::spawn(async move {
                resolve_did(&cache, || async move {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    Ok(Some("did=shared".to_string()))
                })
                .await
            }));
        }
        for handle in handles {
            let did = handle.await.expect("任务不应 panic").expect("不应失败");
            assert_eq!(did.as_deref(), Some("did=shared"));
        }
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "并发缺 did 时只应初始化一次"
        );

        // 失败能恢复：warmup 失败不写缓存，下一次调用会重新尝试。
        let cache = DidCache::default();
        let error = resolve_did(&cache, || async {
            Err(LiveError::custom("模拟首页请求失败"))
        })
        .await
        .expect_err("首次 warmup 失败应上报");
        assert!(error.to_string().contains("模拟首页请求失败"), "{error}");
        assert!(cache.did.lock().await.is_none(), "失败结果不得写入缓存");

        let recovered = resolve_did(&cache, || async { Ok(Some("did=recovered".to_string())) })
            .await
            .expect("失败后应可重试恢复");
        assert_eq!(recovered.as_deref(), Some("did=recovered"));
    }

    /// warmup 未拿到 did 时不写缓存，后续探测仍可重试。
    #[tokio::test(start_paused = true)]
    async fn missing_did_is_not_cached() {
        let cache = DidCache::default();
        let did = resolve_did(&cache, || async { Ok(None) })
            .await
            .expect("无 did 不算硬错误");
        assert_eq!(did, None);
        assert!(cache.did.lock().await.is_none());
    }

    #[test]
    fn legacy_list_play_urls_still_work() {
        let page = r#"<script>window.__INITIAL_STATE__={"liveroom":{"playList":[
            {"isLiving":true,"liveStream":{"playUrls":[{"adaptationSet":{"representation":[
            {"url":"https://example.com/old.flv"}]}}]},"author":{"name":"x"}}]}};</script>"#;
        let (stream, _) = parse_live_state(page).unwrap().expect("live");
        assert_eq!(
            select_stream_url(&stream).unwrap(),
            "https://example.com/old.flv"
        );
    }
}
