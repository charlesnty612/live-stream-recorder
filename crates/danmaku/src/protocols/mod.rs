//! Platform protocol implementations.
//!
//! Each supported platform has its own module implementing the [`Platform`] trait.

pub mod bilibili;
pub mod douyin;
pub mod douyu;
pub mod huya;
pub mod twitcasting;
pub mod twitch;
pub mod wbi;
pub mod youtube;

use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::header::HeaderMap;

use crate::error::{DanmakuError, Result};
use crate::message::DanmakuEvent;

/// Registration data sent to WebSocket after connection.
///
/// `Debug` is hand-written: text registration may contain an IRC password
/// and binary registration may contain an auth token, so only the kind and
/// size are printed. See M36.
#[derive(Clone)]
pub enum RegistrationData {
    /// Text message.
    Text(String),
    /// Binary message.
    Binary(Vec<u8>),
}

impl std::fmt::Debug for RegistrationData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RegistrationData::Text(text) => {
                write!(f, "Text({} chars)", text.chars().count())
            }
            RegistrationData::Binary(data) => write!(f, "Binary({} bytes)", data.len()),
        }
    }
}

/// Strip the query string and fragment from a URL for logging: signed URLs
/// carry `signature` / `w_rid` in the query, which must never land in a log
/// file. Only scheme, host and path are kept. See M36.
pub(crate) fn url_without_query(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut parsed) => {
            parsed.set_query(None);
            parsed.set_fragment(None);
            parsed.to_string()
        }
        Err(_) => url.split(['?', '#']).next().unwrap_or(url).to_string(),
    }
}

impl std::fmt::Debug for ConnectionInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionInfo")
            .field("ws_url", &url_without_query(&self.ws_url))
            .field(
                "fallback_ws_urls",
                &self
                    .fallback_ws_urls
                    .iter()
                    .map(|url| url_without_query(url))
                    .collect::<Vec<_>>(),
            )
            .field("transport", &self.transport)
            .field("registration_data", &self.registration_data)
            // Header values may hold a Cookie header; only names are safe.
            .field(
                "headers",
                &self
                    .headers
                    .keys()
                    .map(|key| key.as_str())
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

/// Connection transport used by a platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionTransport {
    /// WebSocket connection.
    WebSocket,
    /// Plain TCP connection.
    Tcp,
}

/// Connection information for a platform.
///
/// `Debug` is hand-written: `ws_url` may carry a request signature in its
/// query string (Douyin) and `registration_data` may carry an auth token
/// (Bilibili), so neither is ever printed in full. See M36.
#[derive(Clone)]
pub struct ConnectionInfo {
    /// Primary endpoint to connect to.
    pub ws_url: String,
    /// Fallback endpoints to try if the primary connection fails.
    pub fallback_ws_urls: Vec<String>,
    /// Transport used by the configured URLs.
    pub transport: ConnectionTransport,
    /// Registration packets to send after connecting.
    pub registration_data: Vec<RegistrationData>,
    /// HTTP headers for the WebSocket connection.
    pub headers: HeaderMap,
}

impl ConnectionInfo {
    /// Create a new connection info with just a URL.
    pub fn new(ws_url: impl Into<String>) -> Self {
        Self {
            ws_url: ws_url.into(),
            fallback_ws_urls: Vec::new(),
            transport: ConnectionTransport::WebSocket,
            registration_data: Vec::new(),
            headers: HeaderMap::new(),
        }
    }

    /// Add fallback WebSocket URLs.
    pub fn with_fallback_ws_urls(mut self, urls: Vec<String>) -> Self {
        self.fallback_ws_urls = urls;
        self
    }

    /// Use plain TCP transport for the configured endpoints.
    pub fn with_tcp_transport(mut self) -> Self {
        self.transport = ConnectionTransport::Tcp;
        self
    }

    /// Add registration data.
    pub fn with_registration(mut self, data: Vec<RegistrationData>) -> Self {
        self.registration_data = data;
        self
    }

    /// Add headers.
    pub fn with_headers(mut self, headers: HeaderMap) -> Self {
        self.headers = headers;
        self
    }
}

/// Heartbeat configuration for a platform.
#[derive(Debug, Clone)]
pub struct HeartbeatConfig {
    /// Heartbeat data to send (None if no heartbeat needed).
    pub data: Option<HeartbeatData>,
    /// Interval between heartbeats.
    pub interval: Duration,
}

impl HeartbeatConfig {
    /// Create a config with no heartbeat.
    pub fn none() -> Self {
        Self {
            data: None,
            interval: Duration::from_secs(30),
        }
    }

    /// Create a config with text heartbeat.
    pub fn text(msg: impl Into<String>, interval: Duration) -> Self {
        Self {
            data: Some(HeartbeatData::Text(msg.into())),
            interval,
        }
    }

    /// Create a config with binary heartbeat.
    pub fn binary(data: Vec<u8>, interval: Duration) -> Self {
        Self {
            data: Some(HeartbeatData::Binary(data)),
            interval,
        }
    }
}

/// Heartbeat data format.
#[derive(Debug, Clone)]
pub enum HeartbeatData {
    /// Text heartbeat message.
    Text(String),
    /// Binary heartbeat message.
    Binary(Vec<u8>),
}

/// Result of decoding a WebSocket message.
#[derive(Debug, Default)]
pub struct DecodeResult {
    /// Decoded events.
    pub events: Vec<DanmakuEvent>,
    /// Optional acknowledgment packet to send back (e.g., for Douyin).
    pub ack: Option<Vec<u8>>,
    /// Whether the acknowledgment should be sent as a text WebSocket message.
    pub ack_is_text: bool,
}

impl DecodeResult {
    /// Create an empty result.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Create a result with events.
    pub fn with_events(events: Vec<DanmakuEvent>) -> Self {
        Self {
            events,
            ack: None,
            ack_is_text: false,
        }
    }

    /// Add a binary acknowledgment packet.
    pub fn with_ack(mut self, ack: Vec<u8>) -> Self {
        self.ack = Some(ack);
        self.ack_is_text = false;
        self
    }

    /// Add a text acknowledgment packet.
    pub fn with_text_ack(mut self, ack: impl Into<String>) -> Self {
        self.ack = Some(ack.into().into_bytes());
        self.ack_is_text = true;
        self
    }
}

/// Platform-specific context for connecting.
///
/// `Debug` is hand-written: `cookie` and `password` are credentials and must
/// never be printed, and `extra` may hold a signed `ws_url` or tokens, so
/// sensitive-looking values are masked. See M36.
#[derive(Clone, Default)]
pub struct PlatformContext {
    /// Room ID (platform-specific format).
    pub room_id: Option<String>,
    /// User ID for authenticated connections.
    pub uid: Option<u64>,
    /// Cookie string for authenticated requests.
    pub cookie: Option<String>,
    /// Movie ID (Twitcasting-specific).
    pub movie_id: Option<String>,
    /// Password (Twitcasting-specific).
    pub password: Option<String>,
    /// Additional platform-specific configuration.
    pub extra: HashMap<String, String>,
}

impl PlatformContext {
    /// Create an empty context.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the room ID.
    pub fn with_room_id(mut self, room_id: impl Into<String>) -> Self {
        self.room_id = Some(room_id.into());
        self
    }

    /// Set the user ID.
    pub fn with_uid(mut self, uid: u64) -> Self {
        self.uid = Some(uid);
        self
    }

    /// Set the cookie.
    pub fn with_cookie(mut self, cookie: impl Into<String>) -> Self {
        self.cookie = Some(cookie.into());
        self
    }
}

fn extra_key_is_sensitive(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    [
        "cookie",
        "token",
        "password",
        "passwd",
        "secret",
        "signature",
        "auth",
        "key",
        "url",
        "ttwid",
        "sessdata",
    ]
    .iter()
    .any(|needle| key.contains(needle))
}

impl std::fmt::Debug for PlatformContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlatformContext")
            .field("room_id", &self.room_id)
            .field("uid", &self.uid)
            .field("cookie", &self.cookie.as_ref().map(|_| "<redacted>"))
            .field("movie_id", &self.movie_id)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("extra", &RedactedExtra(&self.extra))
            .finish()
    }
}

/// `Debug` view of `PlatformContext::extra` with credential-like values masked.
struct RedactedExtra<'a>(&'a HashMap<String, String>);

impl std::fmt::Debug for RedactedExtra<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut map = f.debug_map();
        for (key, value) in self.0 {
            if extra_key_is_sensitive(key) {
                map.entry(key, &"<redacted>");
            } else {
                map.entry(key, value);
            }
        }
        map.finish()
    }
}

/// Trait for platform-specific protocol implementations.
#[async_trait]
pub trait Platform: Send + Sync {
    /// Get the platform name for logging.
    fn name(&self) -> &'static str;

    /// Get WebSocket connection info (URL, registration packets).
    async fn get_connection_info(
        &self,
        url: &str,
        context: &PlatformContext,
    ) -> Result<ConnectionInfo>;

    /// Get heartbeat configuration.
    fn heartbeat_config(&self) -> HeartbeatConfig;

    /// Decode a WebSocket message into danmaku events.
    ///
    /// For text-based protocols, `msg` contains UTF-8 text.
    /// For binary protocols, `msg` contains raw bytes.
    fn decode_message(&self, msg: &[u8]) -> Result<DecodeResult>;

    /// Whether this platform uses text-based WebSocket messages.
    ///
    /// If true, messages are expected to be valid UTF-8 text.
    /// If false, messages are treated as binary.
    fn is_text_protocol(&self) -> bool {
        false
    }

    /// Poll messages for HTTP-polling based platforms.
    async fn poll_messages(
        &self,
        _url: &str,
        _context: &mut PlatformContext,
    ) -> Result<Vec<DanmakuEvent>> {
        Ok(Vec::new())
    }

    /// Interval between polling requests.
    fn poll_interval(&self) -> Duration {
        Duration::from_secs(1)
    }
}

/// Create a platform instance based on URL.
pub fn create_platform(url: &str) -> Result<Box<dyn Platform>> {
    // Check each platform's URL pattern
    if url.contains("live.bilibili.com") {
        return Ok(Box::new(bilibili::Bilibili::new()));
    }

    if url.contains("twitch.tv") {
        return Ok(Box::new(twitch::Twitch::new()));
    }

    if url.contains("twitcasting.tv") {
        return Ok(Box::new(twitcasting::Twitcasting::new()));
    }

    if url.contains("douyu.com") {
        return Ok(Box::new(douyu::Douyu::new()));
    }

    if url.contains("huya.com") {
        return Ok(Box::new(huya::Huya::new()));
    }

    if url.contains("live.douyin.com") {
        return Ok(Box::new(douyin::Douyin::new()));
    }

    if url.contains("youtube.com") || url.contains("youtu.be") {
        return Ok(Box::new(youtube::YouTube::new()));
    }

    Err(DanmakuError::UnsupportedPlatform(url.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_credentials_and_signed_urls() {
        let mut context = PlatformContext::new()
            .with_room_id("12345")
            .with_cookie("SESSDATA=SECRET_COOKIE; DedeUserID=123");
        context.password = Some("SECRET_PASSWORD".to_string());
        context.extra.insert(
            "ws_url".to_string(),
            "wss://example.invalid/sub?signature=SECRET_SIG".to_string(),
        );
        context
            .extra
            .insert("continuation".to_string(), "plain-continuation".to_string());

        let debug = format!("{context:?}");
        assert!(!debug.contains("SECRET_COOKIE"));
        assert!(!debug.contains("SECRET_PASSWORD"));
        assert!(!debug.contains("SECRET_SIG"));
        assert!(debug.contains("12345"), "{debug}");
        assert!(debug.contains("plain-continuation"), "{debug}");

        let mut headers = HeaderMap::new();
        headers.insert(
            reqwest::header::COOKIE,
            reqwest::header::HeaderValue::from_static("SESSDATA=SECRET_COOKIE"),
        );
        let info = ConnectionInfo::new("wss://example.invalid/sub?signature=SECRET_SIG&room_id=1")
            .with_registration(vec![
                RegistrationData::Text("PASS oauth:SECRET_TOKEN".to_string()),
                RegistrationData::Binary(b"SECRET_BINARY_TOKEN".to_vec()),
            ])
            .with_headers(headers);
        let debug = format!("{info:?}");
        assert!(!debug.contains("SECRET_SIG"), "{debug}");
        assert!(!debug.contains("SECRET_TOKEN"), "{debug}");
        assert!(!debug.contains("SECRET_BINARY_TOKEN"), "{debug}");
        assert!(!debug.contains("SECRET_COOKIE"), "{debug}");
        assert!(debug.contains("wss://example.invalid/sub"), "{debug}");
    }

    #[test]
    fn url_without_query_keeps_host_and_path() {
        assert_eq!(
            url_without_query("https://api.example.com/path?signature=abc&x=1"),
            "https://api.example.com/path"
        );
        assert_eq!(
            url_without_query("wss://example.invalid/sub"),
            "wss://example.invalid/sub"
        );
        assert_eq!(url_without_query("not a url?query=1"), "not a url");
    }
}
