//! 直播间封面 / 主播头像的抓取与落盘。
//!
//! 页面直接 `<img src="https://i0.hdslb.com/...">` 会带上 biliup 自己的 Referer，
//! B 站等图片 CDN 对站外 Referer 返回 403，所以都由服务端以直播间页面地址作 Referer 去取。
//! 封面每场直播都可能换，按主播保存最近有效图片，离线和重启后仍可读取；
//! 头像几乎不变，开播时下载一次存到 `data/avatar/`，地址变了才重新下载。

use axum::http::{HeaderValue, header};
use bytes::Bytes;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::server::workbench::editor::public_http::public;

/// 单张图片上限；封面 / 头像通常几十到几百 KB，超出的不缓存、不落盘、不转发
pub const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0 Safari/537.36";
/// 头像落盘目录，与 `use_live_cover` 的 `data/cover` 并列
const AVATAR_DIR: &str = "data/avatar";
const ROOM_COVER_DIR: &str = "data/room-cover";
const COVER_TTL: Duration = Duration::from_secs(300);
static THUMBNAIL_SLOTS: LazyLock<std::sync::Arc<tokio::sync::Semaphore>> =
    LazyLock::new(|| std::sync::Arc::new(tokio::sync::Semaphore::new(2)));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveImage {
    Cover,
    Avatar,
}

impl LiveImage {
    pub fn label(self) -> &'static str {
        match self {
            LiveImage::Cover => "封面",
            LiveImage::Avatar => "头像",
        }
    }

    /// B 站图片 CDN 的缩放后缀（`@宽w_高h_1c` = 等比裁切填满）。
    /// 卡片上的封面按 16:9 缩略图显示，头像只有 22px，用不到原图。
    fn bfs_size_suffix(self) -> &'static str {
        match self {
            LiveImage::Cover => "@480w_270h_1c.jpg",
            LiveImage::Avatar => "@64w_64h_1c.jpg",
        }
    }
}

/// 向上游请求时实际使用的地址。
///
/// B 站的 `*.hdslb.com` 原图可能有上千万像素、几 MB（实测 11520×8640、4 MB），
/// 直接转发给页面既慢又占缓存，借 CDN 的缩放后缀取一张缩略图；已经带后缀的地址不再处理。
/// 其它平台原样使用。
pub fn upstream_url(url: &str, kind: LiveImage) -> String {
    let is_bfs = url::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(|host| host.ends_with(".hdslb.com")))
        .unwrap_or(false);
    if is_bfs && !url.contains('@') && !url.contains('?') {
        format!("{url}{}", kind.bfs_size_suffix())
    } else {
        url.to_string()
    }
}

/// 图片抓取用的 HTTP 客户端：浏览器 UA、15 秒总超时。
///
/// 注意：**不要**在这里加 `.redirect(Policy::none())` 或 `.no_proxy()`。
/// 这个函数被 `room_metadata.rs` 的 `static CLIENT` 复用，那条路径（封面发现、
/// 元数据抓取）完全依赖 reqwest 默认的自动跟随 3xx，也没有手工处理 `Location`；
/// 在这里关掉重定向会让它拿到 3xx 空 body，封面发现静默失效。
/// 图片出站的重定向逐跳校验发生在 `fetch_image_hop` 自建的每跳 client 里。
pub fn image_client() -> Client {
    Client::builder()
        .user_agent(USER_AGENT)
        .timeout(FETCH_TIMEOUT)
        .build()
        .expect("reqwest client for live images")
}

/// 图片抓取的最大重定向跳数：CDN 通常一跳，留一点余量。
const MAX_IMAGE_REDIRECTS: usize = 3;

/// 同时进行的图片出站抓取上限（Q-E2）。
///
/// 封面侧已有 `REFRESH_SLOTS`，头像侧原来完全没有闸：不同 id 的并发请求可以同时打
/// 上游 CDN。用「满了立即失败」而不是排队——抓取已有 15 秒超时，排队只会把 handler
/// 拖死；失败由调用方走「保留旧缓存」的既有路径消化。
static FETCH_SLOTS: LazyLock<std::sync::Arc<tokio::sync::Semaphore>> =
    LazyLock::new(|| std::sync::Arc::new(tokio::sync::Semaphore::new(3)));

/// 出站图片地址是否允许访问（Q-E1）。
///
/// - 只收 http(s)，不收 userinfo（`http://user:pass@host/` 会被客户端混淆处理）；
/// - host 是 IP 字面量时直接按 [`public`] 判定；
/// - 域名时解析所有地址，**全部**必须是公网地址——否则一个域名解析出内网 IP
///   就等于绕过检查。
///
/// 返回解析结果，调用方可据此 `resolve_to_addrs` 固定地址，避免「校验时解析一次、
/// 请求时又解析一次」被 DNS rebinding 打穿。
async fn resolve_public_image(url: &url::Url) -> Result<Vec<std::net::SocketAddr>, String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err("图片地址必须是 http(s)".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("图片地址不能带用户名或密码".to_string());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "图片地址缺少主机".to_string())?
        .trim_matches(['[', ']'])
        .to_owned();
    let port = url
        .port_or_known_default()
        .ok_or_else(|| "图片地址缺少端口".to_string())?;

    // IP 字面量：不需要 DNS，直接判定。
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return if public(ip) {
            Ok(vec![std::net::SocketAddr::new(ip, port)])
        } else {
            Err("图片地址不能指向本机、内网或保留网络".to_string())
        };
    }

    let addresses: Vec<std::net::SocketAddr> = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::net::lookup_host((host.as_str(), port)),
    )
    .await
    .map_err(|_| "图片域名解析超时".to_string())?
    .map_err(|error| format!("图片域名解析失败：{error}"))?
    .collect();
    if addresses.is_empty() {
        return Err("图片域名没有解析结果".to_string());
    }
    if addresses.iter().any(|address| !public(address.ip())) {
        return Err("图片地址不能指向本机、内网或保留网络".to_string());
    }
    Ok(addresses)
}

/// 抓取策略：出站前的地址校验与 DNS 固定。
///
/// 生产只有 [`resolve_public_image`] 一种实现；测试用 `allow_loopback` 构造，
/// 因为本地 axum 测试服务器必然监听 127.0.0.1。生产代码里**没有**绕过开关。
#[derive(Clone)]
pub struct ImageFetchPolicy {
    /// 是否要求目标地址为公网地址。
    require_public: bool,
}

impl ImageFetchPolicy {
    /// 生产策略：只允许公网地址。
    pub fn public_only() -> Self {
        Self {
            require_public: true,
        }
    }

    /// 测试策略：允许回环（仅供本地测试服务器）。
    #[cfg(test)]
    pub fn allow_loopback() -> Self {
        Self {
            require_public: false,
        }
    }

    async fn resolve(&self, url: &url::Url) -> Result<Vec<std::net::SocketAddr>, String> {
        if self.require_public {
            return resolve_public_image(url).await;
        }
        // 测试路径：只做形状校验，地址按普通 DNS 解析。
        if !matches!(url.scheme(), "http" | "https") {
            return Err("图片地址必须是 http(s)".to_string());
        }
        let host = url
            .host_str()
            .ok_or_else(|| "图片地址缺少主机".to_string())?
            .trim_matches(['[', ']'])
            .to_owned();
        let port = url
            .port_or_known_default()
            .ok_or_else(|| "图片地址缺少端口".to_string())?;
        if let Ok(ip) = host.parse::<std::net::IpAddr>() {
            return Ok(vec![std::net::SocketAddr::new(ip, port)]);
        }
        let addresses: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
            .await
            .map_err(|error| format!("图片域名解析失败：{error}"))?
            .collect();
        if addresses.is_empty() {
            return Err("图片域名没有解析结果".to_string());
        }
        Ok(addresses)
    }
}

#[derive(Debug, Clone)]
pub struct FetchedImage {
    pub content_type: String,
    pub body: Bytes,
}

fn thumbnail(image: FetchedImage, kind: LiveImage) -> FetchedImage {
    let converted = (|| -> Result<Vec<u8>, image::ImageError> {
        let mut reader = image::ImageReader::new(Cursor::new(&image.body)).with_guessed_format()?;
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(64 * 1024 * 1024);
        limits.max_image_width = Some(16_384);
        limits.max_image_height = Some(16_384);
        reader.limits(limits);
        let decoded = reader.decode()?;
        let (width, height) = match kind {
            LiveImage::Cover => (480, 270),
            LiveImage::Avatar => (64, 64),
        };
        let resized = if decoded.width() > width || decoded.height() > height {
            decoded.thumbnail(width, height).to_rgb8()
        } else {
            decoded.to_rgb8()
        };
        let mut output = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut output, 70)
            .encode_image(&resized)?;
        Ok(output)
    })();
    match converted {
        Ok(bytes) => FetchedImage {
            content_type: "image/jpeg".into(),
            body: Bytes::from(bytes),
        },
        // Some platform formats (notably AVIF without a native decoder) are already compact.
        // Retain compatibility and cache this result instead of retrying conversion on every poll.
        Err(_) => image,
    }
}

/// 带 Referer 拉一张图。非 2xx、超过大小上限、上游不是图片都算失败。
///
/// Q-E1：逐跳校验并固定 DNS——
/// - 首跳（含调用方注入策略的测试路径）按 [`ImageFetchPolicy`] 校验；
/// - **每一跳重定向目标一律按公网策略校验**，即便首跳用了测试策略也不放行内网重定向，
///   生产路径更是始终要求公网；
/// - 解析结果用 `resolve_to_addrs` 固定，避免校验与请求两次解析被 DNS rebinding 打穿；
/// - 跨 host 的重定向清掉 Referer，不把直播间页面地址泄漏给第三方；
/// - 最多 [`MAX_IMAGE_REDIRECTS`] 跳，超出即失败。
pub async fn fetch_image(
    policy: &ImageFetchPolicy,
    url: &str,
    referer: &str,
) -> Result<FetchedImage, String> {
    let mut current = url::Url::parse(url).map_err(|_| "图片地址无效".to_string())?;
    let mut current_referer = Some(referer.to_string());
    // 重定向目标不受注入策略影响，始终按生产公网策略校验（SSRF 不能在第二跳复活）。
    let strict_policy = ImageFetchPolicy::public_only();
    let mut first_hop = true;
    for _ in 0..=MAX_IMAGE_REDIRECTS {
        let hop_policy = if first_hop { policy } else { &strict_policy };
        let response = fetch_image_hop(hop_policy, &current, current_referer.as_deref()).await?;
        first_hop = false;
        let status = response.status();
        if status.is_redirection() {
            let location = response
                .headers()
                .get(header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| "图片重定向缺少 Location".to_string())?;
            let next = current
                .join(location)
                .map_err(|_| "图片重定向地址无效".to_string())?;
            if next.host_str() != current.host_str() {
                current_referer = None;
            }
            current = next;
            continue;
        }
        if !status.is_success() {
            return Err(format!("上游返回 {status}"));
        }
        return read_image_body(response).await;
    }
    Err("图片重定向次数过多".to_string())
}

/// 单跳请求：先校验并固定地址，再带 Referer 发出。
async fn fetch_image_hop(
    policy: &ImageFetchPolicy,
    url: &url::Url,
    referer: Option<&str>,
) -> Result<reqwest::Response, String> {
    let addresses = policy.resolve(url).await?;
    let host = url
        .host_str()
        .ok_or_else(|| "图片地址缺少主机".to_string())?
        .trim_matches(['[', ']'])
        .to_owned();
    let client = Client::builder()
        .user_agent(USER_AGENT)
        .timeout(FETCH_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .resolve_to_addrs(&host, &addresses)
        .build()
        .map_err(|error| format!("初始化图片连接失败：{error}"))?;
    let mut request = client.get(url.clone());
    if let Some(value) = referer.and_then(|value| HeaderValue::from_str(value).ok()) {
        request = request.header(header::REFERER, value);
    }
    request.send().await.map_err(|error| error.to_string())
}

/// 读取图片响应体：大小上限、Content-Type/文件头校验。
async fn read_image_body(mut response: reqwest::Response) -> Result<FetchedImage, String> {
    if response
        .content_length()
        .is_some_and(|len| len > MAX_IMAGE_BYTES as u64)
    {
        return Err(format!("图片超过 {MAX_IMAGE_BYTES} 字节"));
    }
    let upstream_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_string());
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
        if body.len() + chunk.len() > MAX_IMAGE_BYTES {
            return Err(format!("图片超过 {MAX_IMAGE_BYTES} 字节"));
        }
        body.extend_from_slice(&chunk);
    }
    let content_type = image_content_type(upstream_type.as_deref(), &body)
        .ok_or_else(|| "上游返回的不是图片".to_string())?;
    Ok(FetchedImage {
        content_type,
        body: Bytes::from(body),
    })
}

/// 上游标了 `image/*` 就用上游的；否则按文件头识别常见格式，都认不出就拒绝。
pub fn image_content_type(upstream: Option<&str>, body: &[u8]) -> Option<String> {
    if let Some(upstream) = upstream {
        let essence = upstream.split(';').next().unwrap_or_default().trim();
        if essence.starts_with("image/") {
            return Some(essence.to_string());
        }
    }
    sniff_image_type(body).map(str::to_string)
}

fn sniff_image_type(body: &[u8]) -> Option<&'static str> {
    if body.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if body.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if body.starts_with(b"GIF87a") || body.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if body.len() >= 12 && &body[0..4] == b"RIFF" && &body[8..12] == b"WEBP" {
        Some("image/webp")
    } else if body.len() >= 12 && &body[4..8] == b"ftyp" && &body[8..12] == b"avif" {
        Some("image/avif")
    } else {
        None
    }
}

/// 文件扩展名按 Content-Type 定，认不出的存成 `.img`（响应时仍按记录的 Content-Type 返回）
fn extension_for(content_type: &str) -> &'static str {
    match content_type {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/avif" => "avif",
        _ => "img",
    }
}

/// 已落盘的头像：图片文件旁有一份同名 `.json` 记录来源地址与类型，
/// 服务重启后据此判断要不要重新下载。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredAvatar {
    /// 平台给的原始地址（不含 B 站缩放后缀），变了才重新下载
    pub url: String,
    pub content_type: String,
    /// 图片文件名（相对头像目录）
    pub file: String,
}

/// 主播头像的本地存储：`<dir>/<主播 id>.<ext>` + `<dir>/<主播 id>.json`。
pub struct AvatarStore {
    dir: PathBuf,
    /// Same-room writes stay serialized; unrelated rooms share four bounded download lanes.
    write_locks: [Mutex<()>; 4],
    kind: LiveImage,
    thumbnail_locks: [Mutex<()>; 4],
    /// 出站地址校验策略（Q-E1）。生产恒为 [`ImageFetchPolicy::public_only`]。
    policy: ImageFetchPolicy,
    /// 出站抓取的并发闸（Q-E2）；测试可注入容量更小的实例。
    fetch_slots: std::sync::Arc<tokio::sync::Semaphore>,
}

/// 进程内共用的头像存储，录制流程与 Web 接口都用它。
pub fn avatar_store() -> &'static AvatarStore {
    static STORE: LazyLock<AvatarStore> = LazyLock::new(|| AvatarStore::new(AVATAR_DIR));
    &STORE
}

/// 封面与头像共用落盘协议，但封面同一 URL 也定期刷新（部分 CDN 地址不随开播变化）。
pub fn cover_store() -> &'static AvatarStore {
    static STORE: LazyLock<AvatarStore> = LazyLock::new(|| {
        let mut store = AvatarStore::new(ROOM_COVER_DIR);
        store.kind = LiveImage::Cover;
        store
    });
    &STORE
}

impl AvatarStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            write_locks: std::array::from_fn(|_| Mutex::new(())),
            kind: LiveImage::Avatar,
            thumbnail_locks: std::array::from_fn(|_| Mutex::new(())),
            policy: ImageFetchPolicy::public_only(),
            fetch_slots: FETCH_SLOTS.clone(),
        }
    }

    /// 测试专用：注入目录、抓取策略、限流器，让确定性测试不再碰真实 `data/avatar/`。
    #[cfg(test)]
    pub(crate) fn with_policy(
        dir: impl Into<PathBuf>,
        kind: LiveImage,
        policy: ImageFetchPolicy,
        fetch_slots: std::sync::Arc<tokio::sync::Semaphore>,
    ) -> Self {
        let mut store = Self::new(dir);
        store.kind = kind;
        store.policy = policy;
        store.fetch_slots = fetch_slots;
        store
    }

    /// 测试专用：指向临时目录、放行本地回环、独立限流槽；测试服务器天然监听 127.0.0.1。
    #[cfg(test)]
    pub(crate) fn for_test(dir: impl Into<PathBuf>, kind: LiveImage) -> Self {
        Self::with_policy(
            dir,
            kind,
            ImageFetchPolicy::allow_loopback(),
            std::sync::Arc::new(tokio::sync::Semaphore::new(3)),
        )
    }

    fn meta_path(&self, id: i64) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    /// 已落盘且文件确实存在的头像。
    pub async fn load(&self, id: i64) -> Option<StoredAvatar> {
        let text = tokio::fs::read_to_string(self.meta_path(id)).await.ok()?;
        let stored: StoredAvatar = serde_json::from_str(&text).ok()?;
        tokio::fs::metadata(self.dir.join(&stored.file))
            .await
            .ok()
            .filter(|meta| meta.is_file())?;
        Some(stored)
    }

    pub fn image_path(&self, stored: &StoredAvatar) -> PathBuf {
        self.dir.join(&stored.file)
    }

    async fn is_current(&self, id: i64, stored: &StoredAvatar, url: &str) -> bool {
        if stored.url != url {
            return false;
        }
        if self.kind == LiveImage::Avatar {
            return true;
        }
        tokio::fs::metadata(self.meta_path(id))
            .await
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|elapsed| elapsed < COVER_TTL)
    }

    /// 确保本地有 `url` 对应的头像：已存且地址相同就直接用；否则带 Referer 下载后写盘。
    /// 下载失败时返回错误，磁盘上的旧文件原样保留。
    pub async fn ensure(&self, id: i64, url: &str, referer: &str) -> Result<StoredAvatar, String> {
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err("头像地址不是 http(s)".to_string());
        }
        if let Some(stored) = self.load(id).await
            && self.is_current(id, &stored, url).await
        {
            return Ok(stored);
        }
        let _guard = self.write_locks[id.rem_euclid(4) as usize].lock().await;
        // 拿到锁后再看一次，前一个持锁者可能刚刚下完同一张
        if let Some(stored) = self.load(id).await
            && self.is_current(id, &stored, url).await
        {
            return Ok(stored);
        }
        let image = {
            // Q-E2：出站抓取有全局并发上限，满了立即失败（由调用方回退旧缓存），
            // 不在请求路径上排长队——抓取本身已有 15 秒超时。
            let permit = self
                .fetch_slots
                .clone()
                .try_acquire_owned()
                .map_err(|_| format!("{}抓取繁忙，稍后重试", self.kind.label()))?;
            let image = fetch_image(&self.policy, &upstream_url(url, self.kind), referer).await;
            drop(permit);
            image?
        };
        let stored = StoredAvatar {
            url: url.to_string(),
            content_type: image.content_type.clone(),
            file: format!("{id}.{}", extension_for(&image.content_type)),
        };
        let previous = self.load(id).await;
        self.write(id, &stored, &image.body)
            .await
            .map_err(|e| format!("写入{}失败: {e}", self.kind.label()))?;
        if let Some(previous) = previous
            && previous.file != stored.file
        {
            let _ = tokio::fs::remove_file(self.dir.join(previous.file)).await;
        }
        info!(id, kind = self.kind.label(), file = %self.image_path(&stored).display(), "直播间图片已保存到本地");
        Ok(stored)
    }

    /// Lazily migrate existing caches too. Decode once per source revision, off the async
    /// runtime, with a shared two-job budget; subsequent requests only read the small file.
    pub async fn read_thumbnail(
        &self,
        id: i64,
        stored: &StoredAvatar,
    ) -> Result<FetchedImage, String> {
        let _guard = self.thumbnail_locks[id.rem_euclid(4) as usize].lock().await;
        let source = self.image_path(stored);
        let output = self.dir.join(format!("{id}.thumb-v1"));
        let metadata = self.dir.join(format!("{id}.thumb-v1.json"));
        let stat = tokio::fs::metadata(&source)
            .await
            .map_err(|e| e.to_string())?;
        let fingerprint = format!("{}:{}:{:?}", stored.file, stat.len(), stat.modified().ok());
        if let Ok(bytes) = tokio::fs::read(&metadata).await
            && let Ok((saved, content_type)) = serde_json::from_slice::<(String, String)>(&bytes)
            && saved == fingerprint
            && let Ok(bytes) = tokio::fs::read(&output).await
        {
            return Ok(FetchedImage {
                content_type,
                body: Bytes::from(bytes),
            });
        }
        let permit = THUMBNAIL_SLOTS
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| e.to_string())?;
        let body = tokio::fs::read(&source).await.map_err(|e| e.to_string())?;
        let image = FetchedImage {
            body: Bytes::from(body),
            content_type: stored.content_type.clone(),
        };
        let kind = self.kind;
        let image = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            thumbnail(image, kind)
        })
        .await
        .map_err(|e| e.to_string())?;
        write_atomically(&output, &image.body)
            .await
            .map_err(|e| e.to_string())?;
        write_atomically(
            &metadata,
            &serde_json::to_vec(&(fingerprint, &image.content_type)).map_err(|e| e.to_string())?,
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(image)
    }

    /// 先写临时文件再改名，避免页面读到半张图或半份 json
    async fn write(&self, id: i64, stored: &StoredAvatar, body: &[u8]) -> std::io::Result<()> {
        tokio::fs::create_dir_all(&self.dir).await?;
        write_atomically(&self.image_path(stored), body).await?;
        write_atomically(
            &self.meta_path(id),
            serde_json::to_string_pretty(stored)
                .map_err(std::io::Error::other)?
                .as_bytes(),
        )
        .await
    }
}

async fn write_atomically(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension(format!(
        "{}.tmp",
        path.extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
    ));
    tokio::fs::write(&tmp, bytes).await?;
    tokio::fs::rename(&tmp, path).await
}

/// 开播 / 换流时在后台把头像存到本地。失败只记日志，不影响录制；页面请求时还会再试一次。
pub fn spawn_avatar_download(id: i64, url: Option<String>, referer: String) {
    let Some(url) = url else { return };
    tokio::spawn(async move {
        if let Err(reason) = avatar_store().ensure(id, &url, &referer).await {
            warn!(id, url, reason, "下载主播头像失败");
        }
    });
}

pub fn spawn_cover_download(id: i64, url: Option<String>, referer: String) {
    let Some(url) = url else { return };
    tokio::spawn(async move {
        if let Err(reason) = cover_store().ensure(id, &url, &referer).await {
            warn!(id, reason, "下载直播间封面失败，保留最近有效封面");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use axum::{Router, http::HeaderMap};
    use std::sync::{Arc, Mutex as StdMutex};

    #[test]
    fn bilibili_bfs_urls_get_a_thumbnail_suffix_and_others_pass_through() {
        assert_eq!(
            upstream_url(
                "https://i0.hdslb.com/bfs/live/user_cover/abc.jpg",
                LiveImage::Cover
            ),
            "https://i0.hdslb.com/bfs/live/user_cover/abc.jpg@480w_270h_1c.jpg"
        );
        assert_eq!(
            upstream_url("https://i1.hdslb.com/bfs/face/def.jpg", LiveImage::Avatar),
            "https://i1.hdslb.com/bfs/face/def.jpg@64w_64h_1c.jpg"
        );
        // 已带缩放参数的不重复追加
        assert_eq!(
            upstream_url(
                "https://i0.hdslb.com/bfs/live/abc.jpg@100w_100h.jpg",
                LiveImage::Cover
            ),
            "https://i0.hdslb.com/bfs/live/abc.jpg@100w_100h.jpg"
        );
        // 其它平台（含签名 query 的抖音、虎牙截图）原样使用
        for url in [
            "https://p3-webcast.douyinpic.com/img/x~tplv-obj.image",
            "https://tx-live-cover.msstatic.com/huyalive/a/20260922.jpg?sign=abc",
            "https://rpic.douyucdn.cn/asrpic/260922/1_src.avif/dy4",
        ] {
            assert_eq!(upstream_url(url, LiveImage::Cover), url);
        }
    }

    #[test]
    fn content_type_prefers_upstream_image_type_then_sniffs() {
        assert_eq!(
            image_content_type(Some("image/webp; charset=binary"), b"junk").as_deref(),
            Some("image/webp")
        );
        assert_eq!(
            image_content_type(
                Some("application/octet-stream"),
                &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
            )
            .as_deref(),
            Some("image/png")
        );
        let avif = [
            0u8, 0, 0, 0x1c, b'f', b't', b'y', b'p', b'a', b'v', b'i', b'f',
        ];
        assert_eq!(
            image_content_type(None, &avif).as_deref(),
            Some("image/avif")
        );
        assert_eq!(image_content_type(Some("text/html"), b"<html>"), None);
    }

    #[tokio::test]
    async fn old_full_size_caches_get_small_reusable_thumbnails_without_an_upstream_request() {
        let dir = tempfile::tempdir().unwrap();
        let store = AvatarStore::for_test(dir.path(), LiveImage::Cover);
        let input = image::RgbImage::from_fn(1920, 1080, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8])
        });
        let mut body = Cursor::new(Vec::new());
        input.write_to(&mut body, image::ImageFormat::Png).unwrap();
        let original = body.into_inner();
        let stored = StoredAvatar {
            url: "https://offline.invalid/cover.png".into(),
            content_type: "image/png".into(),
            file: "5.png".into(),
        };
        store.write(5, &stored, &original).await.unwrap();
        let first = store.read_thumbnail(5, &stored).await.unwrap();
        let decoded = image::load_from_memory(&first.body).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (480, 270));
        assert_eq!(first.content_type, "image/jpeg");
        assert!(first.body.len() < original.len() / 4);
        let thumb_path = dir.path().join("5.thumb-v1");
        let written = std::fs::metadata(&thumb_path).unwrap().modified().unwrap();
        let repeated = store.read_thumbnail(5, &stored).await.unwrap();
        assert_eq!(repeated.body, first.body);
        assert_eq!(
            std::fs::metadata(&thumb_path).unwrap().modified().unwrap(),
            written,
            "cached thumbnails must not be re-encoded"
        );
        // Replacing a source invalidates its thumbnail, even when its URL stays the same.
        image::RgbImage::from_pixel(32, 18, image::Rgb([255, 0, 0]))
            .save(store.image_path(&stored))
            .unwrap();
        let updated = store.read_thumbnail(5, &stored).await.unwrap();
        let decoded = image::load_from_memory(&updated.body).unwrap();
        assert_eq!(
            (decoded.width(), decoded.height()),
            (32, 18),
            "small sources are not enlarged"
        );
        assert_ne!(updated.body, first.body);
        eprintln!(
            "1920x1080 PNG {} bytes -> 480x270 JPEG {} bytes",
            original.len(),
            first.body.len()
        );
    }

    #[test]
    fn avatar_thumbnails_are_bounded_and_unsupported_formats_remain_usable() {
        let mut bytes = Cursor::new(Vec::new());
        image::RgbImage::new(256, 256)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        let output = thumbnail(
            FetchedImage {
                body: Bytes::from(bytes.into_inner()),
                content_type: "image/png".into(),
            },
            LiveImage::Avatar,
        );
        let decoded = image::load_from_memory(&output.body).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (64, 64));
        let svg = Bytes::from_static(b"<svg xmlns='http://www.w3.org/2000/svg'/>");
        let output = thumbnail(
            FetchedImage {
                body: svg.clone(),
                content_type: "image/svg+xml".into(),
            },
            LiveImage::Cover,
        );
        assert_eq!(output.body, svg);
        assert_eq!(output.content_type, "image/svg+xml");
    }

    /// (请求路径, Referer) 记录
    type Seen = Arc<StdMutex<Vec<(String, Option<String>)>>>;

    /// 一个记下每次请求 Referer 的本地图片服务；`/broken` 返回 403
    async fn image_server() -> (String, Seen) {
        let seen: Seen = Arc::default();
        let record = {
            let seen = seen.clone();
            move |path: &str, headers: &HeaderMap| {
                seen.lock().unwrap().push((
                    path.to_string(),
                    headers
                        .get(header::REFERER)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string),
                ));
            }
        };
        let jpeg = Bytes::from_static(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46]);
        let png = Bytes::from_static(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0]);
        let app = Router::new()
            .route(
                "/a.jpg",
                get({
                    let record = record.clone();
                    let jpeg = jpeg.clone();
                    move |headers: HeaderMap| {
                        let (record, jpeg) = (record.clone(), jpeg.clone());
                        async move {
                            record("/a.jpg", &headers);
                            jpeg
                        }
                    }
                }),
            )
            .route(
                "/b.png",
                get({
                    let record = record.clone();
                    move |headers: HeaderMap| {
                        let (record, png) = (record.clone(), png.clone());
                        async move {
                            record("/b.png", &headers);
                            ([("content-type", "image/png")], png)
                        }
                    }
                }),
            )
            .route(
                "/broken",
                get(move |headers: HeaderMap| {
                    let record = record.clone();
                    async move {
                        record("/broken", &headers);
                        (axum::http::StatusCode::FORBIDDEN, "denied")
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), seen)
    }

    #[tokio::test]
    async fn avatar_is_downloaded_once_with_referer_and_survives_a_restart() {
        let (base, seen) = image_server().await;
        let dir = tempfile::tempdir().unwrap();
        let store = AvatarStore::for_test(dir.path(), LiveImage::Avatar);
        let referer = "https://live.bilibili.com/1";

        let stored = store
            .ensure(7, &format!("{base}/a.jpg"), referer)
            .await
            .unwrap();
        assert_eq!(stored.file, "7.jpg");
        assert_eq!(stored.content_type, "image/jpeg");
        assert!(dir.path().join("7.jpg").is_file());
        assert!(dir.path().join("7.json").is_file());
        assert_eq!(
            std::fs::read(dir.path().join("7.jpg")).unwrap()[..3],
            [0xFF, 0xD8, 0xFF]
        );

        // 同一地址再来一次：不请求上游
        let again = store
            .ensure(7, &format!("{base}/a.jpg"), referer)
            .await
            .unwrap();
        assert_eq!(again, stored);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![("/a.jpg".to_string(), Some(referer.to_string()))]
        );

        // 「重启」：新的 store 实例读同一目录
        let reopened = AvatarStore::for_test(dir.path(), LiveImage::Avatar);
        assert_eq!(reopened.load(7).await, Some(stored.clone()));
        assert_eq!(reopened.load(8).await, None);

        // 地址变了才重新下载；类型变了旧文件被清掉
        let switched = reopened
            .ensure(7, &format!("{base}/b.png"), referer)
            .await
            .unwrap();
        assert_eq!(switched.file, "7.png");
        assert!(dir.path().join("7.png").is_file());
        assert!(!dir.path().join("7.jpg").exists(), "旧扩展名的文件应被删除");
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_failed_download_keeps_the_previous_avatar() {
        let (base, _seen) = image_server().await;
        let dir = tempfile::tempdir().unwrap();
        let store = AvatarStore::for_test(dir.path(), LiveImage::Avatar);
        let ok = store
            .ensure(3, &format!("{base}/a.jpg"), "https://live.bilibili.com/1")
            .await
            .unwrap();

        let err = store
            .ensure(3, &format!("{base}/broken"), "https://live.bilibili.com/1")
            .await
            .unwrap_err();
        assert!(err.contains("403"), "{err}");
        assert_eq!(store.load(3).await, Some(ok), "失败时保留旧头像");

        assert!(
            store
                .ensure(3, "data:image/png;base64,AAAA", "x")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn covers_refresh_unchanged_urls_after_ttl_and_keep_valid_files_on_failure() {
        let (base, seen) = image_server().await;
        let dir = tempfile::tempdir().unwrap();
        let store = AvatarStore::for_test(dir.path(), LiveImage::Cover);
        let url = format!("{base}/a.jpg");
        let first = store
            .ensure(4, &url, "https://example.com/room")
            .await
            .unwrap();
        assert_eq!(
            store
                .ensure(4, &url, "https://example.com/room")
                .await
                .unwrap(),
            first
        );
        assert_eq!(seen.lock().unwrap().len(), 1);
        let old = std::time::SystemTime::now() - COVER_TTL - Duration::from_secs(1);
        std::fs::File::options()
            .write(true)
            .open(store.meta_path(4))
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();
        assert!(
            store
                .ensure(4, &url, "https://example.com/room")
                .await
                .is_ok()
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            2,
            "same CDN URL must be refreshed after TTL"
        );
        assert!(
            store
                .ensure(4, &format!("{base}/broken"), "https://example.com/room")
                .await
                .is_err()
        );
        assert_eq!(store.load(4).await, Some(first));
        let reopened = AvatarStore::for_test(dir.path(), LiveImage::Cover);
        assert!(
            reopened.load(4).await.is_some(),
            "offline file survives a restart"
        );
    }

    /// 生产策略逐条拒绝不安全的出站地址：非 http(s)、userinfo、内网/回环字面量与域名。
    #[tokio::test]
    async fn public_policy_rejects_unsafe_image_addresses() {
        let policy = ImageFetchPolicy::public_only();
        for raw in [
            "http://user:pass@example.com/a.jpg",
            "file:///etc/passwd",
            "ftp://example.com/a.jpg",
            "http://127.0.0.1:8080/a.jpg",
            "http://[::1]/a.jpg",
            "http://10.0.0.1/a.jpg",
            "http://192.168.1.1/a.jpg",
        ] {
            let url = url::Url::parse(raw).unwrap();
            let err = policy.resolve(&url).await.unwrap_err();
            assert!(!err.is_empty(), "{raw} 必须被拒绝");
        }
        // 裸域名解析到回环：localhost 必然解析到 127.0.0.1 / ::1。
        let url = url::Url::parse("http://localhost/a.jpg").unwrap();
        assert!(
            policy.resolve(&url).await.is_err(),
            "解析到内网的域名必须被拒绝"
        );
    }

    /// 重定向到内网：生产策略在第二跳前就拒绝，只记首跳、不落盘。
    #[tokio::test]
    async fn redirect_to_loopback_is_rejected_before_the_second_hop() {
        let hits = Arc::new(StdMutex::new(0usize));
        let app = Router::new().route(
            "/redirect",
            get({
                let hits = hits.clone();
                move || {
                    let hits = hits.clone();
                    async move {
                        *hits.lock().unwrap() += 1;
                        (
                            axum::http::StatusCode::FOUND,
                            [("location", "http://127.0.0.1:1/secret")],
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
        let err = store
            .ensure(
                9,
                &format!("http://{addr}/redirect"),
                "https://live.bilibili.com/1",
            )
            .await
            .unwrap_err();
        assert!(
            err.contains("内网") || err.contains("公网") || err.contains("地址"),
            "{err}"
        );
        assert_eq!(
            *hits.lock().unwrap(),
            1,
            "第二跳内网地址必须被拦下，不能发出请求"
        );
        assert!(store.load(9).await.is_none(), "失败不能落盘");
        assert!(!dir.path().join("9.jpg").exists());
        assert!(!dir.path().join("9.json").exists());
    }

    /// 限流：fetch_slots 容量为 1 且已持有 permit 时，ensure 立即返回「繁忙」而不等待。
    #[tokio::test]
    async fn ensure_fails_fast_when_fetch_slots_are_exhausted() {
        let (base, _seen) = image_server().await;
        let dir = tempfile::tempdir().unwrap();
        let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let store = AvatarStore::with_policy(
            dir.path(),
            LiveImage::Avatar,
            ImageFetchPolicy::allow_loopback(),
            slots.clone(),
        );
        let permit = slots.clone().try_acquire_owned().unwrap();

        let err = store
            .ensure(11, &format!("{base}/a.jpg"), "https://live.bilibili.com/1")
            .await
            .unwrap_err();
        assert!(err.contains("繁忙"), "{err}");
        assert!(store.load(11).await.is_none());

        drop(permit);
        let stored = store
            .ensure(11, &format!("{base}/a.jpg"), "https://live.bilibili.com/1")
            .await
            .unwrap();
        assert_eq!(stored.file, "11.jpg");
        assert!(dir.path().join("11.jpg").is_file());
    }
}
