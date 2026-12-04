use super::{
    DanmakuSource, DownloaderHint, LiveError, LivePlugin, LiveRequest, LiveResult, LiveStatus,
    LiveStream, UrlResolution, media_ext_from_url,
};
use async_trait::async_trait;
use chrono::Utc;
// 合规修复：本地风控签名(ABogus)/随机指纹生成已移除，相关依赖不再使用。
use regex::Regex;
use reqwest::Client;
use reqwest::header::{COOKIE, HeaderMap, HeaderValue, REFERER, USER_AGENT};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;
use tracing::{debug, warn};

const DOUYIN_LIVE_URL: &str = "https://live.douyin.com/";
const DOUYIN_WEBCAST_ENTER_URL: &str = "https://live.douyin.com/webcast/room/web/enter/";
const DOUYIN_APP_REFLOW_URL: &str = "https://webcast.amemv.com/webcast/room/reflow/info/";
const DOUYIN_UNION_REGISTER_URL: &str = "https://ttwid.bytedance.com/ttwid/union/register/";
const DOUYIN_BASE_URL: &str = "https://www.douyin.com";
const DOUYIN_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36";
// 已移除内嵌陈旧 DEFAULT_TTWID；ttwid 只从公开注册接口动态获取。
const TTWID_MAX_AGE_SECS: u64 = 365 * 24 * 3600;

pub struct Douyin {
    re: Regex,
    /// 进程级 ttwid 缓存，首次成功获取后复用（对应 Python DouyinUtils._douyin_ttwid 类级缓存）
    ttwid: Mutex<Option<String>>,
}

impl Default for Douyin {
    fn default() -> Self {
        Self::new()
    }
}

impl Douyin {
    pub fn new() -> Self {
        Self {
            re: Regex::new(r"https?://(?:(?:www|m|live|v)\.)?douyin\.com").unwrap(),
            ttwid: Mutex::new(None),
        }
    }
}

#[async_trait]
impl LivePlugin for Douyin {
    fn name(&self) -> &'static str {
        "Douyin"
    }

    fn matches(&self, url: &str) -> bool {
        self.re.is_match(url)
    }

    async fn check_stream(&self, request: LiveRequest) -> LiveResult<LiveStatus> {
        DouyinLive::new(request, &self.ttwid).check_stream().await
    }

    async fn resolve_url(&self, request: LiveRequest) -> LiveResult<UrlResolution> {
        DouyinLive::new(request, &self.ttwid).resolve_url().await
    }
}

struct DouyinLive<'a> {
    client: Client,
    url: String,
    name: String,
    douyin_quality: String,
    douyin_protocol: String,
    douyin_double_screen: bool,
    douyin_true_origin: bool,
    cookie: String,
    douyin_danmaku: bool,
    web_rid: Option<String>,
    room_id: Option<String>,
    sec_uid: Option<String>,
    ttwid_cache: &'a Mutex<Option<String>>,
}

impl<'a> DouyinLive<'a> {
    fn new(request: LiveRequest, ttwid_cache: &'a Mutex<Option<String>>) -> Self {
        let options = request.options.douyin;
        Self {
            client: request.client,
            url: request.url,
            name: request.name,
            douyin_quality: options.quality,
            douyin_protocol: options.protocol,
            douyin_double_screen: options.double_screen,
            douyin_true_origin: options.true_origin,
            cookie: request.credentials.douyin_cookie.unwrap_or_default(),
            douyin_danmaku: options.danmaku,
            web_rid: None,
            room_id: None,
            sec_uid: None,
            ttwid_cache,
        }
    }

    async fn check_stream(&mut self) -> LiveResult<LiveStatus> {
        self.ensure_cookie().await?;
        if !self.resolve_room_keys().await? {
            return Ok(LiveStatus::Offline);
        }
        let Some(room_info) = self.get_room_info().await? else {
            return Ok(LiveStatus::Offline);
        };
        let raw_stream_url = self.select_stream_url(&room_info)?;
        let title = room_info
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let cover = first_url(room_info.pointer("/cover/url_list")).unwrap_or_default();
        // web 与 H5 两个接口的房间对象里都带 owner.avatar_thumb
        let avatar_url = first_url(room_info.pointer("/owner/avatar_thumb/url_list"));

        Ok(LiveStatus::Live {
            stream: Box::new(LiveStream {
                name: self.name.clone(),
                url: self.url.clone(),
                title,
                date: Utc::now(),
                live_cover_url: cover,
                avatar_url,
                suffix: media_ext_from_url(&raw_stream_url).unwrap_or_else(|| "flv".to_string()),
                raw_stream_url,
                platform: "douyin".to_string(),
                stream_headers: self.stream_headers(),
                danmaku: self.danmaku_source(),
                downloader_hint: DownloaderHint::StreamGears,
                runtime_options: None,
            }),
        })
    }

    /// 把分享短链换成可长期复用的地址：优先 `live.douyin.com/<web_rid>`，其次用户主页。
    /// 分享链接里的 `room_id` 只对应当次直播，存下来下一次开播就查不到了。
    async fn resolve_url(mut self) -> LiveResult<UrlResolution> {
        if !self.url.contains("v.douyin") {
            return Ok(UrlResolution::Keep);
        }
        self.ensure_cookie().await?;
        let resp = self
            .client
            .get(&self.url)
            .headers(self.headers())
            .send()
            .await
            .map_err(|err| LiveError::custom(format!("解析抖音短链接失败: {err}")))?;
        let final_url = resp.url().to_string();
        // 分享链接直接落在直播间页面上：页面地址里的 web_rid 就是长期房间号
        let path = final_url.split("douyin.com/").nth(1).unwrap_or_default();
        if final_url.contains("live.douyin.com/") || path.starts_with("live/") {
            if let Some(web_rid) = web_rid_from_live_url(&final_url) {
                return Ok(UrlResolution::Canonical(format!(
                    "{DOUYIN_LIVE_URL}{web_rid}"
                )));
            }
        }
        let Some(sec_uid) = capture(&final_url, r"[?&]sec_user_id=([^&]+)")
            .or_else(|| capture(&final_url, r"[?&]sec_uid=([^&]+)"))
            .or_else(|| sec_uid_from_user_url(&final_url))
        else {
            // 认不出主播（比如分享内容已被删除），保留原地址让监控照常重试
            return Ok(UrlResolution::Keep);
        };
        self.sec_uid = Some(sec_uid.clone());
        // H5 接口在开播时会带上主播的 web_rid；能拿到就存直播间地址，比主页更稳
        if let Ok(response) = self.get_h5_room_info().await
            && let Some(web_rid) = response
                .pointer("/data/room/owner/web_rid")
                .and_then(Value::as_str)
                .filter(|web_rid| !web_rid.is_empty())
        {
            return Ok(UrlResolution::Canonical(format!(
                "{DOUYIN_LIVE_URL}{web_rid}"
            )));
        }
        Ok(UrlResolution::Canonical(format!(
            "https://www.douyin.com/user/{sec_uid}"
        )))
    }

    /// 只从公开注册接口获取 ttwid；不再伪造 odin_ttid / __ac_nonce 随机指纹。
    /// ttwid 获取失败明确报错，不回退任何内嵌陈旧值。
    async fn ensure_cookie(&mut self) -> LiveResult<()> {
        if !self.cookie.is_empty() && !self.cookie.ends_with(';') {
            self.cookie.push(';');
        }
        if !self.cookie.contains("ttwid") {
            let ttwid = self.cached_ttwid().await?;
            self.cookie.push_str(&format!("ttwid={ttwid};"));
        }
        Ok(())
    }

    /// 进程内复用公开注册接口取得的 ttwid；过期或获取失败时明确报错，
    /// 不回退任何内嵌陈旧值。
    async fn cached_ttwid(&self) -> LiveResult<String> {
        let mut cached = self.ttwid_cache.lock().await;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if let Some(ttwid) = cached.as_deref()
            && !ttwid_is_stale(ttwid, now)
        {
            return Ok(ttwid.to_string());
        }
        let fetched = ttwid_from_fetch(fetch_ttwid(&self.client).await, now)?;
        *cached = Some(fetched.clone());
        Ok(fetched)
    }

    fn headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static(DOUYIN_USER_AGENT));
        headers.insert(REFERER, HeaderValue::from_static(DOUYIN_LIVE_URL));
        if !self.cookie.is_empty()
            && let Ok(cookie) = HeaderValue::from_str(&self.cookie)
        {
            headers.insert(COOKIE, cookie);
        }
        headers
    }

    /// 解析直播间标识；返回 false 表示已确定未开播（如用户主页无 web_rid）
    async fn resolve_room_keys(&mut self) -> LiveResult<bool> {
        if self.url.contains("v.douyin") {
            let resp = self
                .client
                .get(&self.url)
                .headers(self.headers())
                .send()
                .await
                .map_err(|err| LiveError::custom(format!("解析抖音短链接失败: {err}")))?;
            let url = resp.url().to_string();
            if url.contains("webcast.amemv") || url.contains("isedouyin.com/share/user") {
                // 分享链接里的 room_id 属于分享时的那一场直播：主播下播再开就会换一个新的，
                // 拿它去查 H5 接口只会一直返回旧场次。只取 sec_user_id，让 H5 接口用
                // room_id="2" 查这个主播当前的直播。
                self.sec_uid = capture(&url, r"[?&]sec_user_id=([^&]+)")
                    .or_else(|| capture(&url, r"[?&]sec_uid=([^&]+)"));
                return Ok(true);
            }
            self.url = url;
        }

        if self.url.contains("/user/") {
            let sec_uid = self
                .url
                .split("/user/")
                .nth(1)
                .and_then(|part| part.split('?').next())
                .unwrap_or_default();
            if matches!(sec_uid.len(), 55 | 76) {
                self.sec_uid = Some(sec_uid.to_string());
                return Ok(true);
            }

            let text = self
                .client
                .get(&self.url)
                .headers(self.headers())
                .send()
                .await
                .map_err(|err| LiveError::custom(format!("获取抖音用户页失败: {err}")))?
                .text()
                .await
                .map_err(|err| LiveError::custom(format!("读取抖音用户页失败: {err}")))?;
            let render_data = text
                .split(r#"<script id="RENDER_DATA" type="application/json">"#)
                .nth(1)
                .and_then(|part| part.split("</script>").next())
                .and_then(|part| urlencoding::decode(part).ok())
                .map(|cow| cow.to_string())
                .ok_or_else(|| LiveError::custom("抖音房间号获取失败"))?;
            self.web_rid = capture(&render_data, r#""web_rid":"([^"]+)""#);
            if self.web_rid.is_none() {
                debug!(name = %self.name, url = %self.url, "未开播");
                return Ok(false);
            }
            return Ok(true);
        }

        let web_rid = web_rid_from_live_url(&self.url)
            .ok_or_else(|| LiveError::custom("抖音直播间地址错误"))?;
        self.web_rid = Some(web_rid);
        Ok(true)
    }

    async fn get_web_room_info(&self, web_rid: &str) -> LiveResult<Value> {
        let mut params = common_params();
        params.push(("web_rid".to_string(), web_rid.to_string()));
        params.push(("is_need_double_stream".to_string(), "false".to_string()));
        let query = sign_query(&params)?;
        self.client
            .get(format!("{DOUYIN_WEBCAST_ENTER_URL}?{query}"))
            .headers(self.headers())
            .send()
            .await
            .map_err(|err| LiveError::custom(format!("获取抖音直播间信息失败: {err}")))?
            .json()
            .await
            .map_err(|err| LiveError::custom(format!("解析抖音直播间信息失败: {err}")))
    }

    async fn get_h5_room_info(&self) -> LiveResult<Value> {
        let sec_uid = self
            .sec_uid
            .as_deref()
            .ok_or_else(|| LiveError::custom("抖音 sec_user_id 为空"))?;
        let params = vec![
            (
                "room_id".to_string(),
                self.room_id.clone().unwrap_or_else(|| "2".to_string()),
            ),
            ("sec_user_id".to_string(), sec_uid.to_string()),
            ("type_id".to_string(), "0".to_string()),
            ("live_id".to_string(), "1".to_string()),
            ("version_code".to_string(), "99.99.99".to_string()),
            ("app_id".to_string(), "1128".to_string()),
            ("aid".to_string(), "6383".to_string()),
        ];
        let query = sign_query(&params)?;
        self.client
            .get(format!("{DOUYIN_APP_REFLOW_URL}?{query}"))
            .headers(self.headers())
            .send()
            .await
            .map_err(|err| LiveError::custom(format!("获取抖音 H5 直播间信息失败: {err}")))?
            .json()
            .await
            .map_err(|err| LiveError::custom(format!("解析抖音 H5 直播间信息失败: {err}")))
    }

    async fn get_room_info(&mut self) -> LiveResult<Option<Value>> {
        let mut response = Value::Null;
        if let Some(web_rid) = &self.web_rid {
            response = self.get_web_room_info(web_rid).await?;
            if let Some(sec_uid) = response
                .pointer("/data/user/sec_uid")
                .and_then(Value::as_str)
                .filter(|sec_uid| !sec_uid.is_empty())
            {
                self.sec_uid = Some(sec_uid.to_string());
            }
            if response.pointer("/data/user").is_none() {
                let prompts = response
                    .pointer("/data/prompts")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if prompts == "直播已结束" {
                    return Ok(None);
                }
                // 对应 Python 在此直接抛异常（可能是用户被封禁）；Rust 保留 H5 回退，仅提示
                warn!(
                    name = %self.name,
                    url = %self.url,
                    prompts,
                    response = %response,
                    "抖音 web 端接口未返回用户信息，可能被风控或封禁，尝试 H5 接口"
                );
            }
        }

        let mut room_info = response
            .pointer("/data/data")
            .and_then(Value::as_array)
            .and_then(|data| data.first())
            .cloned();

        if room_info.is_none() {
            response = self.get_h5_room_info().await?;
            if let Some(web_rid) = response
                .pointer("/data/room/owner/web_rid")
                .and_then(Value::as_str)
                .filter(|web_rid| !web_rid.is_empty())
            {
                self.web_rid = Some(web_rid.to_string());
            }
            room_info = response.pointer("/data/room").cloned();
        }

        let Some(room_info) = room_info else {
            return Ok(None);
        };
        if room_info.get("status").and_then(Value::as_i64) != Some(2) {
            return Ok(None);
        }
        // 下播后抖音会在回放房间写入 finish_time（结束时间戳），且 reflow 回放流
        // 的 URL 携带 rtm_expr_tag=reflow_room_info 标记，二者均表明直播已结束。
        // 此时接口仍可能返回 status=2 与可拉取的回放流，需在此判定为未开播，
        // 避免 monitor 循环误判"直播中"并反复录制垫片流。
        if room_info
            .get("finish_time")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            > 0
        {
            return Ok(None);
        }
        self.room_id = room_info
            .get("id_str")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        Ok(Some(room_info))
    }

    fn select_stream_url(&self, room_info: &Value) -> LiveResult<String> {
        let mut pull_data = room_info.pointer("/stream_url/live_core_sdk_data/pull_data");
        if self.douyin_double_screen
            && let Some(double_screen) = room_info
                .pointer("/stream_url/pull_datas")
                .and_then(Value::as_object)
                .and_then(|pull_datas| pull_datas.values().next())
        {
            pull_data = Some(double_screen);
        }
        let stream_data_text = pull_data
            .and_then(|pull_data| pull_data.get("stream_data"))
            .and_then(Value::as_str)
            .ok_or_else(|| LiveError::custom("抖音直播流数据为空"))?;
        let stream_data: Value = serde_json::from_str(stream_data_text)
            .map_err(|err| LiveError::custom(format!("解析抖音直播流数据失败: {err}")))?;
        let stream_data = stream_data
            .get("data")
            .and_then(Value::as_object)
            .ok_or_else(|| LiveError::custom("抖音直播流清晰度为空"))?;

        if self.douyin_true_origin
            && self.douyin_quality == "origin"
            && self.douyin_protocol != "hls"
            && let Some(url) = stream_data
                .get("ao")
                .and_then(|quality| quality.pointer("/main/flv"))
                .and_then(Value::as_str)
                .filter(|url| !url.is_empty())
        {
            return Ok(url
                .replace("&only_audio=1", "")
                .replace("http://", "https://"));
        }

        let quality_items = ["origin", "uhd", "hd", "sd", "ld", "md"];
        let quality = if quality_items.contains(&self.douyin_quality.as_str()) {
            self.douyin_quality.as_str()
        } else {
            "origin"
        };
        let quality_index = quality_items
            .iter()
            .position(|item| item == &quality)
            .unwrap_or_default();
        let selected_quality = if stream_data.contains_key(quality) {
            quality
        } else {
            quality_items[quality_index + 1..]
                .iter()
                .copied()
                .find(|item| stream_data.contains_key(*item))
                .or_else(|| {
                    quality_items[..quality_index]
                        .iter()
                        .rev()
                        .copied()
                        .find(|item| stream_data.contains_key(*item))
                })
                .ok_or_else(|| LiveError::custom("抖音没有可用清晰度"))?
        };

        let protocol = if self.douyin_protocol == "hls" {
            "hls"
        } else {
            "flv"
        };

        stream_data
            .get(selected_quality)
            .and_then(|quality| quality.pointer(&format!("/main/{protocol}")))
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
            .map(|url| url.replace("http://", "https://"))
            // 回放流 URL 携带 reflow 标记，直播已结束，拒绝作为直播流返回
            .filter(|url| !url.contains("rtm_expr_tag=reflow_room_info"))
            .ok_or_else(|| LiveError::custom("抖音可用直播流为空"))
    }

    fn stream_headers(&self) -> HashMap<String, String> {
        HashMap::from([
            ("referer".to_string(), DOUYIN_LIVE_URL.to_string()),
            ("user-agent".to_string(), DOUYIN_USER_AGENT.to_string()),
            ("cookie".to_string(), self.cookie.clone()),
        ])
    }

    fn danmaku_source(&self) -> Option<DanmakuSource> {
        if !self.douyin_danmaku {
            return None;
        }
        Some(DanmakuSource {
            platform: "douyin".to_string(),
            url: self.url.clone(),
            room_id: self.room_id.clone(),
            cookie: (!self.cookie.is_empty()).then_some(self.cookie.clone()),
            raw: false,
            detail: false,
            extra: HashMap::from([
                ("referer".to_string(), DOUYIN_LIVE_URL.to_string()),
                ("user-agent".to_string(), DOUYIN_USER_AGENT.to_string()),
            ]),
            movie_id: None,
            password: None,
        })
    }
}

/// 抖音图片字段形如 `{"url_list": ["https://...", ...]}`，取第一个非空地址
fn first_url(url_list: Option<&Value>) -> Option<String> {
    url_list?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .find(|url| !url.is_empty())
        .map(ToString::to_string)
}

fn common_params() -> Vec<(String, String)> {
    vec![
        ("app_name".to_string(), "douyin_web".to_string()),
        ("enter_from".to_string(), "web_live".to_string()),
        ("live_id".to_string(), "1".to_string()),
        ("aid".to_string(), "6383".to_string()),
        ("compress".to_string(), "gzip".to_string()),
        ("device_platform".to_string(), "web".to_string()),
        ("browser_language".to_string(), "zh-CN".to_string()),
        ("browser_platform".to_string(), "Win32".to_string()),
        ("browser_name".to_string(), "Mozilla".to_string()),
        (
            "browser_version".to_string(),
            DOUYIN_USER_AGENT
                .split("Chrome/")
                .nth(1)
                .and_then(|part| part.split(' ').next())
                .unwrap_or("0.0.0.0")
                .to_string(),
        ),
    ]
}

/// 合规修复：本地风控签名（ABogus）与随机指纹伪造已移除。
/// 当前没有合法公开/授权替代链可以生成该签名，因此明确报能力不可用，
/// 不构造伪造参数、不伪造成功。合规取舍见 .research/compliance-decision-2026-11-30.md。
fn sign_query(_params: &[(String, String)]) -> LiveResult<String> {
    Err(LiveError::custom(
        "抖音解析能力不可用：本地风控签名(ABogus)与随机指纹生成已因合规移除；当前无合法公开/授权替代链，不能伪造请求成功。请配置官方授权凭证或改用受支持平台。",
    ))
}

fn web_rid_from_live_url(url: &str) -> Option<String> {
    let mut path = url.split("douyin.com/").nth(1)?;
    path = path.split('?').next().unwrap_or(path);
    path = path.trim_start_matches('+');
    // www.douyin.com/live/{web_rid} 与 live.douyin.com/{web_rid}
    if let Some(rest) = path.strip_prefix("live/") {
        path = rest;
    }
    let web_rid = path.split('/').next()?.trim();
    (!web_rid.is_empty()).then(|| web_rid.to_string())
}

/// `https://www.douyin.com/user/<sec_uid>`（可带 query）里的 sec_uid。
fn sec_uid_from_user_url(url: &str) -> Option<String> {
    let rest = url.split("/user/").nth(1)?;
    let sec_uid = rest
        .split(['?', '#', '/'])
        .next()
        .unwrap_or_default()
        .trim();
    (!sec_uid.is_empty()).then(|| sec_uid.to_string())
}

fn capture(input: &str, pattern: &str) -> Option<String> {
    Regex::new(pattern)
        .ok()?
        .captures(input)
        .map(|captures| captures[1].to_string())
}

async fn fetch_ttwid(client: &Client) -> Option<String> {
    let resp = client
        .post(DOUYIN_UNION_REGISTER_URL)
        .header(USER_AGENT, DOUYIN_USER_AGENT)
        .json(&json!({
            "region": "cn",
            "aid": 6383,
            "needFid": false,
            "service": DOUYIN_BASE_URL,
            "union": true,
            "fid": ""
        }))
        .send()
        .await
        .ok()?;
    resp.headers()
        .get_all("set-cookie")
        .iter()
        .find_map(|value| {
            let cookie = value.to_str().ok()?;
            cookie
                .split(';')
                .next()?
                .strip_prefix("ttwid=")
                .map(ToString::to_string)
        })
}

/// ttwid 第三段是 Unix 秒时间戳（形如 `1|<payload>|<ts>|<mac>`，
/// 分隔符可能被百分号编码为 `%7C`）。超过本地保守上限视为已知陈旧，拒绝发送。
/// 这是本地自设的安全边界，不是平台公开 TTL；目的是拒绝任何硬编码的历史值。
fn ttwid_timestamp(value: &str) -> Option<u64> {
    value.replace("%7C", "|").split('|').nth(2)?.parse().ok()
}

fn ttwid_is_stale(value: &str, now_secs: u64) -> bool {
    ttwid_timestamp(value).is_some_and(|ts| now_secs.saturating_sub(ts) >= TTWID_MAX_AGE_SECS)
}

/// 对公开注册接口的返回结果做契约校验——缺失或已过期都明确报错，
/// 绝不回退任何内嵌陈旧值；不输出 ttwid 明文。
fn ttwid_from_fetch(fetched: Option<String>, now_secs: u64) -> LiveResult<String> {
    let value = fetched.ok_or_else(|| {
        LiveError::custom(
            "抖音 ttwid 获取失败：公开注册接口不可用且未提供有效登录 Cookie；不发送内嵌陈旧 ttwid",
        )
    })?;
    if ttwid_is_stale(&value, now_secs) {
        return Err(LiveError::custom(
            "抖音 ttwid 已过期：拒绝发送陈旧凭据，请更新登录 Cookie 后重试",
        ));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::downloader::live::{LiveCredentials, LiveOptions, LiveRequest, LiveStatus};

    fn live<'a>(quality: &str, protocol: &str, cache: &'a Mutex<Option<String>>) -> DouyinLive<'a> {
        DouyinLive {
            client: Client::new(),
            url: format!("{DOUYIN_LIVE_URL}123"),
            name: "fixture".into(),
            douyin_quality: quality.into(),
            douyin_protocol: protocol.into(),
            douyin_double_screen: false,
            douyin_true_origin: false,
            cookie: String::new(),
            douyin_danmaku: false,
            web_rid: None,
            room_id: None,
            sec_uid: None,
            ttwid_cache: cache,
        }
    }

    fn room(stream_data: &str) -> serde_json::Value {
        serde_json::json!({
            "stream_url": {
                "live_core_sdk_data": {
                    "pull_data": {"stream_data": stream_data}
                }
            }
        })
    }

    #[test]
    fn stream_selection_falls_back_to_an_available_quality() {
        let cache = Mutex::new(None);
        let live = live("origin", "flv", &cache);
        let room = room(r#"{"data":{"uhd":{"main":{"flv":"http://cdn.example/uhd.flv"}}}}"#);
        assert_eq!(
            live.select_stream_url(&room).unwrap(),
            "https://cdn.example/uhd.flv"
        );
    }

    #[test]
    fn replay_streams_are_rejected_instead_of_recorded() {
        let cache = Mutex::new(None);
        let live = live("origin", "flv", &cache);
        let room = room(
            r#"{"data":{"origin":{"main":{"flv":"https://cdn.example/live.flv?rtm_expr_tag=reflow_room_info"}}}}"#,
        );
        assert!(live.select_stream_url(&room).is_err());
    }

    #[test]
    fn stream_headers_always_include_required_referer() {
        let cache = Mutex::new(None);
        let live = live("origin", "flv", &cache);
        let headers = live.stream_headers();
        assert_eq!(headers.get("referer"), Some(&DOUYIN_LIVE_URL.to_string()));
        assert!(headers.contains_key("user-agent"));
    }

    #[test]
    fn web_rid_from_www_live_path_skips_live_prefix() {
        assert_eq!(
            web_rid_from_live_url("https://www.douyin.com/live/68621666216"),
            Some("68621666216".into())
        );
        assert_eq!(
            web_rid_from_live_url("https://live.douyin.com/68621666216?extra=1"),
            Some("68621666216".into())
        );
        assert_eq!(
            web_rid_from_live_url("https://www.douyin.com/+68621666216"),
            Some("68621666216".into())
        );
    }

    #[test]
    fn sec_uid_is_extracted_from_user_pages() {
        assert_eq!(
            sec_uid_from_user_url(
                "https://www.douyin.com/user/MS4wLjABAAAAtest?from_tab_name=main"
            )
            .as_deref(),
            Some("MS4wLjABAAAAtest")
        );
        assert_eq!(
            sec_uid_from_user_url("https://www.douyin.com/user/MS4wLjABAAAAtest/").as_deref(),
            Some("MS4wLjABAAAAtest")
        );
        assert_eq!(sec_uid_from_user_url("https://live.douyin.com/123"), None);
    }

    #[test]
    fn user_pages_are_not_live_rooms() {
        // web_rid_from_live_url 从任意 douyin.com 地址取下一段路径，
        // resolve_url 只在确认是直播页时才用它，否则会把 "user" 当成房间号。
        assert_eq!(
            web_rid_from_live_url("https://www.douyin.com/user/MS4wLjABAAAA"),
            Some("user".into())
        );
    }

    #[test]
    fn first_url_picks_the_first_non_empty_entry_and_tolerates_missing_fields() {
        let room = serde_json::json!({
            "cover": { "url_list": ["", "https://p3.douyinpic.com/cover.jpg"] },
            "owner": { "avatar_thumb": { "url_list": ["https://p3.douyinpic.com/face.jpeg"] } }
        });
        assert_eq!(
            first_url(room.pointer("/cover/url_list")).as_deref(),
            Some("https://p3.douyinpic.com/cover.jpg")
        );
        assert_eq!(
            first_url(room.pointer("/owner/avatar_thumb/url_list")).as_deref(),
            Some("https://p3.douyinpic.com/face.jpeg")
        );
        assert_eq!(
            first_url(room.pointer("/owner/avatar_large/url_list")),
            None
        );
        assert_eq!(first_url(Some(&serde_json::json!([]))), None);
    }

    /// 合规契约测试：本插件源码内不得再存在本地风控签名(ABogus)或随机指纹伪造。
    #[test]
    fn no_local_risk_control_signature_or_fingerprint_generator_remains() {
        // 只检查生产代码部分（`#[cfg(test)]` 之前），避免测试自身的断言字符串误报。
        let source = include_str!("douyin.rs");
        let production = source.split("#[cfg(test)]").next().unwrap_or(source);
        for forbidden in [
            "struct ABogus",
            "impl ABogus",
            "fn generate_abogus",
            "struct BrowserFingerprintGenerator",
            "fn generate_fingerprint",
            "fn generate_ms_token",
            "fn generate_nonce",
            "fn generate_odin_ttid",
            "fn gen_verify_fp",
            "a_bogus=",
            "Sm3Hash",
        ] {
            assert!(
                !production.contains(forbidden),
                "本地风控签名/指纹生成残留: {forbidden}"
            );
        }
    }

    /// 合规测试：不支持路径必须给出明确的能力不可用错误，而不是伪造签名成功。
    #[test]
    fn sign_query_reports_capability_unavailable_without_local_signature() {
        let params = common_params();
        let error = sign_query(&params).expect_err("不得再本地生成风控签名");
        let message = error.to_string();
        assert!(message.contains("能力不可用"), "{message}");
        assert!(message.contains("授权"), "{message}");
        // 错误信息不得包含伪造的签名串
        assert!(!message.contains("a_bogus"), "{message}");
    }

    /// 无 ttwid 时明确报错，不回退任何内嵌陈旧值，也不输出敏感值。
    #[test]
    fn ttwid_missing_is_reported_without_stale_fallback() {
        let now = 1_800_000_000u64;
        let error = ttwid_from_fetch(None, now).expect_err("缺少 ttwid 必须报错");
        let message = error.to_string();
        assert!(message.contains("ttwid"), "{message}");
        assert!(message.contains("不发送内嵌陈旧 ttwid"), "{message}");
        // 不得泄露任何 ttwid 明文
        assert!(!message.contains("1751545220"), "{message}");
    }

    /// 过期 ttwid 被拒绝发送。
    #[test]
    fn ttwid_expired_is_rejected_and_fresh_is_accepted() {
        let now = 1_800_000_000u64;
        // 内嵌的历史值（2025-07-03 签发）必须判定为陈旧
        let stale = "1%7Cu7ogdHsSmHtxbt4hjDCNvcLfVJz78CTM0TTWU8Hio8w%7C1751545220%7C18aac967e501e9d6c13384335ced3523c46a0b1cc4535c7213bc2506a7f462c8";
        assert!(ttwid_is_stale(stale, now));
        let error = ttwid_from_fetch(Some(stale.to_string()), now)
            .expect_err("过期 ttwid 必须被拒绝");
        assert!(error.to_string().contains("过期"), "{error}");

        let fresh = format!("1%7Cpayload%7C{}%7Cmac", now - 10 * 24 * 3600);
        assert!(!ttwid_is_stale(&fresh, now));
        assert_eq!(
            ttwid_from_fetch(Some(fresh.clone()), now).expect("新鲜 ttwid 应通过"),
            fresh
        );
    }

    /// 进程内已有新鲜 ttwid 时复用缓存，不再重复请求公开注册接口。
    #[tokio::test]
    async fn cached_ttwid_reuses_process_cache_without_refetch() {
        let now = 1_800_000_000u64;
        let fresh = format!("1%7Cpayload%7C{}%7Cmac", now - 10 * 24 * 3600);
        let cache = Mutex::new(Some(fresh.clone()));
        let live = live("origin", "flv", &cache);
        assert_eq!(live.cached_ttwid().await.expect("缓存命中"), fresh);
    }

    #[tokio::test]
    #[ignore = "需要外网访问抖音直播间"]
    async fn douyin_live_room_resolves_and_streams_flv() {
        use futures::StreamExt;

        let plugin = Douyin::new();
        let test_url = std::env::var("DOUYIN_TEST_URL")
            .unwrap_or_else(|_| "https://www.douyin.com/live/68621666216".to_string());
        let request = LiveRequest {
            client: reqwest::Client::new(),
            url: test_url.clone(),
            name: "sync-test".to_string(),
            options: LiveOptions::default(),
            credentials: LiveCredentials::default(),
        };
        let status = plugin
            .check_stream(request)
            .await
            .expect("抖音开播检测不应返回硬错误");
        match status {
            LiveStatus::Live { stream } => {
                assert!(!stream.raw_stream_url.is_empty(), "开播时应返回直链");
                assert_eq!(stream.platform, "douyin");
                assert_eq!(stream.suffix, "flv");
                let client = reqwest::Client::new();
                let mut req = client.get(&stream.raw_stream_url);
                for (key, value) in &stream.stream_headers {
                    if let (Ok(name), Ok(val)) = (
                        reqwest::header::HeaderName::from_bytes(key.as_bytes()),
                        reqwest::header::HeaderValue::from_str(value),
                    ) {
                        req = req.header(name, val);
                    }
                }
                let response = tokio::time::timeout(std::time::Duration::from_secs(15), req.send())
                    .await
                    .expect("拉流超时")
                    .expect("拉流请求失败");
                assert!(
                    response.status().is_success(),
                    "拉流 HTTP {}",
                    response.status()
                );
                let mut body = response.bytes_stream();
                let first = tokio::time::timeout(std::time::Duration::from_secs(10), body.next())
                    .await
                    .expect("读取直播流首包超时")
                    .expect("直播流为空")
                    .expect("读取直播流失败");
                assert!(
                    first.starts_with(b"FLV"),
                    "直链首包不是 FLV: {:?}",
                    first.get(..8)
                );
                eprintln!(
                    "LIVE title={} suffix={} first_bytes={}",
                    stream.title,
                    stream.suffix,
                    first.len()
                );
            }
            LiveStatus::Offline => {
                panic!("测试直播间当前未开播：{test_url}");
            }
        }
    }
}
