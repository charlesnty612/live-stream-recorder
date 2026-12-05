use axum::http;

use crate::server;
use crate::server::api::spa::static_handler;
use crate::server::api::ws::ws_logs;
use crate::server::api::{access, auth, web_users};
use crate::server::errors::{AppError, AppResult};
use crate::server::fleet::Fleet;
use crate::server::infrastructure::service_register::ServiceRegister;
use crate::server::infrastructure::users::Backend;
use axum::Extension;
use axum::extract::{Request, State};
use axum::http::HeaderValue;
use axum::middleware::Next;
use axum::middleware::from_fn;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum_login::AuthManagerLayerBuilder;
use error_stack::ResultExt;
use futures::future::BoxFuture;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;
use time::Duration;
use tokio::net::TcpListener;
use tokio::signal;
use tokio::task::AbortHandle;
use tower_http::cors::CorsLayer;
use tower_sessions::{ExpiredDeletion, Expiry, SessionManagerLayer};
use tower_sessions_sqlx_store::SqliteStore;
use tracing::{error, info};

/// 关机开始后，axum 排空 in-flight 连接的上限。`/v1/ws/logs` websocket、
/// 预览长连接这类常驻连接不断开时，排空会永远卡住；独立 CLI 部署没有桌面壳
/// 的 45 秒外层超时兜底，所以这里自己设上限，超时后直接退出并记日志。
const GRACEFUL_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// fleet 收尾的上限（N5）。`Fleet::shutdown` 内部要等中继/HA 对端，这些连接
/// 挂死时没有自己的超时；不掐这一段，后面的排空看门狗永远启动不了。
///
/// 取 20 秒：比节点代理内部的 35 秒上限短，但已足够正常关闭；超时后记 error 继续收尾，
/// 剩下的清理交给排空看门狗与进程退出。
const FLEET_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// 应用程序控制器，负责启动和管理Web服务器
/// 桌面本地服务的随机访问令牌（I22）。
///
/// 桌面壳每次启动生成 256 位随机值，通过 WebView 的初始化脚本注入前端；前端在所有
/// `/v1` 请求上带 `X-Desktop-Token` header。服务端只对业务接口（含 WebSocket 与会员
/// 接口）校验它：静态 SPA 必须能无令牌加载，短链桥接有自己的一次性 token，都留在
/// 这一层之外。
///
/// 不用 cookie 的原因：cookie 不区分端口，本机另一个 `127.0.0.1:其他端口` 的页面
/// 可以读到/覆盖同名 cookie；自定义 header 会触发跨源 preflight，别的源拿不到这个
/// 值也发不出来。
const DESKTOP_TOKEN_HEADER: &str = "x-desktop-token";

/// 浏览器原生传输（WebSocket / EventSource）无法带自定义 header，只能用 URL 承载
/// 一段短效凭证（N2）。**绝不在 URL 里放长期桌面令牌**：URL 会进历史记录、反代日志、
/// 崩溃截图与 Referer。这里用一次性 ticket：普通 fetch 换票，升级/建流时消费。
const DESKTOP_TICKET_QUERY: &str = "desktop_ticket";

/// ticket 有效期：只覆盖「换票 → 建连」这一小段时间，够慢速网络用，又不给泄漏留窗口。
const DESKTOP_TICKET_TTL: std::time::Duration = std::time::Duration::from_secs(30);

/// ticket 表的上限。票据只在签发与消费时才清理，不设上限的话，能带桌面令牌的进程
/// 可以一直灌票把内存撑大；签发前先清过期票，仍然满额就回 429。
const DESKTOP_TICKET_CAPACITY: usize = 256;

/// 401 响应上的标记头（N10）：前端据此区分「桌面令牌缺失」与「账号会话失效」。
/// 前者重启客户端即可，后者才该跳登录页；桌面模式没有账号鉴权，跳过去是死路。
const DESKTOP_AUTH_HEADER: &str = "x-biliup-auth";
const DESKTOP_AUTH_VALUE: &str = "desktop-token";

/// 桌面令牌的校验结果，供 handler 判断这次请求是否真的通过了令牌检查（N6）。
///
/// `PublicAsset` 表示「没带令牌，但路径命中封面/头像豁免」：这类请求只允许读本地缓存，
/// 不能借豁免触发服务端出站拉取，否则本机任意页面都能拿它当免费代理刷上游 CDN。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopAccess {
    /// 带着有效令牌（header / 一次性 ticket）。
    Authorized,
    /// 免令牌的只读图片路径。
    PublicAsset,
}

/// 桌面令牌的校验结果（见 [`DesktopAccess`]）。
#[derive(Clone, Copy, Debug)]
pub struct DesktopAccessInfo(pub DesktopAccess);

#[derive(Clone)]
struct DesktopAuthState {
    token: String,
    tickets: DesktopTickets,
}

/// 一次性 ticket：随机值 → 允许访问的（方法, 路径, 规范化查询串）与过期时间。
#[derive(Clone)]
struct DesktopTickets(Arc<Mutex<HashMap<String, TicketGrant>>>);

#[derive(Clone, Debug)]
struct TicketGrant {
    method: axum::http::Method,
    path: String,
    /// 目标请求的规范化查询串（不含 `desktop_ticket`，键值排序、保留重复参数）。
    /// `None` = 签发时目标没带（有效）查询串，与消费侧的 `None` 一一对应。
    query: Option<String>,
    expires_at: Instant,
}

/// 签发被拒绝的原因：容量已满（429），或方法/路径不在白名单（400）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TicketIssueError {
    /// 只有浏览器原生传输（WS / SSE）才需要 URL 承载凭证，其它接口必须带 header。
    NotAllowed,
    /// 票据表满额（清掉过期票之后仍然满）。
    AtCapacity,
}

/// 一次性票据只发给浏览器原生传输用到的 GET 路由。
///
/// 白名单而不是「`/v1/` 前缀都行」：普通 fetch 接口本来就该带 header，多一条 URL 承载
/// 凭证的路径只会扩大攻击面；而且 URL 会进历史记录、反代日志与 Referer。
///
/// Q-B1：单房间 SSE `/v1/streamers/{id}/danmaku` 也是浏览器原生传输（EventSource 带不了
/// header），静态表装不下参数化路径，由 [`is_single_room_danmaku_path`] 精确匹配后放行。
const DESKTOP_TICKET_ROUTES: [&str; 3] = ["/v1/danmaku", "/v1/ws/live-rates", "/v1/ws/logs"];

/// `GET /v1/streamers/{数字 id}/danmaku`：恰好三段、id 全为十进制数字、无多余前后缀。
///
/// 形状必须精确到分段：放宽成 `starts_with`/`ends_with` 会让 `/v1/streamers/1/x/danmaku`
/// 或 `/v1/streamers/abc/danmaku` 也拿到 URL 承载凭证。判断与 `is_public_desktop_asset`
/// 同风格，id 与 `Path<i64>` 一样只认十进制数字。
fn is_single_room_danmaku_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/v1/streamers/") else {
        return false;
    };
    let mut segments = rest.split('/');
    let (Some(id), Some("danmaku"), None) = (segments.next(), segments.next(), segments.next())
    else {
        return false;
    };
    !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())
}

/// `GET /static/{file}`：录像下载按钮是原生 `<a href>`，带不了 `X-Desktop-Token`（BUG-19）。
///
/// 只认 `/static/` 后**恰好一段**、非空、不是 `.`/`..`、不含路径分隔符的文件名，并且要带扩展名：
/// 放宽成 `starts_with("/static/")` 会让 `/static/../data.sqlite3` 这类路径也换到票。
fn is_desktop_recording_file_path(path: &str) -> bool {
    let Some(name) = path.strip_prefix("/static/") else {
        return false;
    };
    if name.is_empty() || name == "." || name == ".." {
        return false;
    }
    if name.contains('/') || name.contains('\\') || name.contains('\0') {
        return false;
    }
    // 扩展名必须落在 /static/ 实际能服务的媒体白名单里（router::ALLOWED_MEDIA_EXTENSIONS）：
    // 票据白名单与真实可服务的文件严格同口径，既不放宽也不额外收窄。顺带挡掉以点号开头的
    // 隐藏文件与 `.part` 这类临时名。
    !name.starts_with('.')
        && std::path::Path::new(name)
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                crate::server::router::ALLOWED_MEDIA_EXTENSIONS
                    .iter()
                    .any(|allowed| extension.eq_ignore_ascii_case(allowed))
            })
}

fn desktop_ticket_route_allowed(method: &axum::http::Method, path: &str) -> bool {
    *method == axum::http::Method::GET
        && (DESKTOP_TICKET_ROUTES.contains(&path)
            || is_single_room_danmaku_path(path)
            || is_desktop_recording_file_path(path))
}

/// 把查询串规范化成「键排序、保留重复参数、键与值都已解码后再编码」的稳定形式。
///
/// 用 `form_urlencoded` 而不是手写 `split('&')`：`ids=1%2C2` 与 `ids=1,2` 是同一个查询，
/// 规范化后应该判等；`ids=1,2` 换成 `ids=1,3` 必须判不等。排序后参数顺序不影响结果，
/// 重复参数（如 `file=a&file=b`）因为按 (键, 值) 排序会保留下来。
///
/// 不含有效参数的查询串（`None`、空串、只有 `desktop_ticket`）统一归成 `None`：
/// 票据那份 `desktop_ticket` 在比较时必须忽略，否则目标地址带上票之后就永远对不上。
fn canonical_query(query: Option<&str>) -> Option<String> {
    let mut pairs: Vec<(String, String)> = url::form_urlencoded::parse(query?.as_bytes())
        .filter(|(name, _)| name != DESKTOP_TICKET_QUERY)
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    if pairs.is_empty() {
        return None;
    }
    pairs.sort();
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (name, value) in &pairs {
        serializer.append_pair(name, value);
    }
    Some(serializer.finish())
}

impl DesktopTickets {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(HashMap::new())))
    }

    /// 发一张绑定到指定（方法, 路径, 规范化查询串）的一次性票据。
    ///
    /// 先清过期票再判容量：过期票不占位，正常使用（30 秒内换几张）永远碰不到上限。
    fn issue(
        &self,
        method: &axum::http::Method,
        path: &str,
        query: Option<&str>,
    ) -> Result<String, TicketIssueError> {
        if !desktop_ticket_route_allowed(method, path) {
            return Err(TicketIssueError::NotAllowed);
        }
        let mut bytes = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut bytes);
        let ticket: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let now = Instant::now();
        let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // 顺手清掉过期票据：票据数量很少，线性清理比另起定时任务简单可靠。
        guard.retain(|_, grant| grant.expires_at > now);
        if guard.len() >= DESKTOP_TICKET_CAPACITY {
            return Err(TicketIssueError::AtCapacity);
        }
        guard.insert(
            ticket.clone(),
            TicketGrant {
                method: method.clone(),
                path: path.to_string(),
                query: canonical_query(query),
                expires_at: now + DESKTOP_TICKET_TTL,
            },
        );
        Ok(ticket)
    }

    /// 消费一张票据：只放行同一方法、同一路径、同一（规范化）查询串，且只能成功用一次。
    ///
    /// 一经出示即焚：即使方法与路径都对不上，票据也已从表里移除，避免被拿去逐项试探。
    /// Q-B2：顺手清掉过期票——只靠签发路径清理时，一批「只换不消费」的失败连接会把表占满
    /// 整整一个 TTL，正常换票在此期间全被 429。
    fn consume(
        &self,
        ticket: &str,
        method: &axum::http::Method,
        path: &str,
        query: Option<&str>,
    ) -> bool {
        let now = Instant::now();
        let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        guard.retain(|_, grant| grant.expires_at > now);
        let Some(grant) = guard.remove(ticket) else {
            return false;
        };
        grant.expires_at > now
            && grant.method == *method
            && grant.path == path
            && grant.query == canonical_query(query)
    }

    /// 最早到期的那张票还有多久；表空时返回 TTL。用于 429 的 `Retry-After`。
    fn earliest_expiry_in(&self, now: Instant) -> std::time::Duration {
        let guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .values()
            .map(|grant| grant.expires_at.saturating_duration_since(now))
            .min()
            .unwrap_or(DESKTOP_TICKET_TTL)
    }
}

/// 恒定时间比较：`==` 会在第一个不同字节提前返回，本机回环上可做逐字节时序预言机。
/// 长度不同直接拒绝（令牌是定长 hex，长度本身就公开）。
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn desktop_token_matches(headers: &http::HeaderMap, expected: &str) -> bool {
    headers
        .get(DESKTOP_TOKEN_HEADER)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| constant_time_eq(value.as_bytes(), expected.as_bytes()))
}

/// 从查询串里取 ticket；不引入 serde_urlencoded 之外的解析逻辑。
fn desktop_ticket_from_query(query: Option<&str>) -> Option<&str> {
    query?.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == DESKTOP_TICKET_QUERY && !value.is_empty()).then_some(value)
    })
}

/// 不需要令牌的只读资源：主播封面/头像由 `<img src>` 直接加载，浏览器无法给图片请求
/// 加自定义 header。它们只是公开的直播封面，不含登录态与控制能力。
///
/// 路径形状必须精确到 `/{id}/(cover|avatar)`：放宽前缀会让 `/v1/streamers/1/x/cover`
/// 这类别的路由也偷偷免鉴权。
fn is_public_desktop_asset(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/v1/streamers/") else {
        return false;
    };
    let mut segments = rest.split('/');
    let (Some(id), Some(kind), None) = (segments.next(), segments.next(), segments.next()) else {
        return false;
    };
    matches!(kind, "cover" | "avatar") && !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
}

fn desktop_token_required_response() -> Response {
    let mut response = (
        http::StatusCode::UNAUTHORIZED,
        [(http::header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "desktop token required",
    )
        .into_response();
    response.headers_mut().insert(
        http::HeaderName::from_static(DESKTOP_AUTH_HEADER),
        http::HeaderValue::from_static(DESKTOP_AUTH_VALUE),
    );
    response
}

/// `POST /v1/desktop-ticket`：用桌面令牌换一张绑定到目标请求的一次性票据（N2）。
///
/// 只给浏览器原生传输用（WS / SSE 带不了自定义 header），因此方法/路径走白名单；
/// 票据 30 秒过期、一次性、绑定方法、路径与规范化查询串。必须带桌面令牌本身，
/// 因此别的源/进程换不到票。
async fn issue_desktop_ticket(State(auth): State<DesktopAuthState>, request: Request) -> Response {
    if !desktop_token_matches(request.headers(), &auth.token) {
        return desktop_token_required_response();
    }
    #[derive(serde::Deserialize)]
    struct TicketRequestQuery {
        method: String,
        path: String,
        /// 目标请求自带的查询串（不含 `?`），可选。
        #[serde(default)]
        query: Option<String>,
    }
    let axum::extract::Query(query) =
        match axum::extract::Query::<TicketRequestQuery>::try_from_uri(request.uri()) {
            Ok(query) => query,
            Err(_) => {
                return (http::StatusCode::BAD_REQUEST, "缺少 method / path 参数").into_response();
            }
        };
    let method = match axum::http::Method::from_bytes(query.method.to_ascii_uppercase().as_bytes())
    {
        Ok(method) => method,
        Err(_) => {
            return (http::StatusCode::BAD_REQUEST, "method 非法").into_response();
        }
    };
    // 只允许给浏览器原生传输换票；普通接口本来就该带 header，多一条 URL 承载路径只会扩大攻击面。
    if !desktop_ticket_route_allowed(&method, &query.path) {
        return (
            http::StatusCode::BAD_REQUEST,
            "method / path 不在换票白名单内",
        )
            .into_response();
    }
    match auth
        .tickets
        .issue(&method, &query.path, query.query.as_deref())
    {
        Ok(ticket) => axum::Json(serde_json::json!({ "ticket": ticket })).into_response(),
        Err(TicketIssueError::NotAllowed) => (
            http::StatusCode::BAD_REQUEST,
            "method / path 不在换票白名单内",
        )
            .into_response(),
        Err(TicketIssueError::AtCapacity) => {
            // Q-B2：给标准客户端一个明确的退避窗口，而不是让它按通用重连节奏乱撞。
            // 取最早到期票的剩余 TTL（至少 1 秒），避免 0 或空值被客户端当成立即重试。
            let wait = auth
                .tickets
                .earliest_expiry_in(Instant::now())
                .as_secs()
                .max(1);
            let mut response = (
                http::StatusCode::TOO_MANY_REQUESTS,
                "待消费的票据过多，请稍后重试",
            )
                .into_response();
            let headers = response.headers_mut();
            headers.insert(
                http::header::RETRY_AFTER,
                http::HeaderValue::from_str(&wait.to_string())
                    .unwrap_or_else(|_| http::HeaderValue::from_static("30")),
            );
            headers.insert(
                http::header::CACHE_CONTROL,
                http::HeaderValue::from_static("no-store"),
            );
            response
        }
    }
}

async fn require_desktop_token(
    State(auth): State<DesktopAuthState>,
    mut request: Request,
    next: Next,
) -> Response {
    let access = if desktop_token_matches(request.headers(), &auth.token) {
        Some(DesktopAccess::Authorized)
    } else {
        // WS / SSE 退路：消费一张绑定到本请求的一次性 ticket（方法、路径、查询串都要对上）。
        let method = request.method().clone();
        // 原始编码路径：is_public_desktop_asset 继续按它判定，既有豁免范围不变。
        let path = request.uri().path().to_string();
        // BUG-19：换票端 query.path 经 Query 反序列化已经解码，这里拿到的是百分号编码形态。
        // 两侧必须同形态比较：默认模板是 {streamer}_%Q，中文主播名与空格经 encodeURIComponent
        // 之后必然编码，不解码就永远匹配不上，录像下载对绝大多数文件名直接 401。
        // 解码只用于比对：能否换到票仍由签发端的单段 + 扩展名白名单决定，不放宽授权。
        let ticket_path = percent_encoding::percent_decode_str(&path)
            .decode_utf8_lossy()
            .into_owned();
        let query = request.uri().query().map(str::to_string);
        let from_ticket = desktop_ticket_from_query(query.as_deref()).is_some_and(|ticket| {
            auth.tickets
                .consume(ticket, &method, &ticket_path, query.as_deref())
        });
        if from_ticket {
            Some(DesktopAccess::Authorized)
        } else if is_public_desktop_asset(&path) {
            // N6：豁免请求只允许读本地缓存，handler 可以据此跳过一切出站拉取。
            Some(DesktopAccess::PublicAsset)
        } else {
            None
        }
    };
    let Some(access) = access else {
        return desktop_token_required_response();
    };
    // 把校验结果交给 handler：封面/头像据此区分「读缓存」与「可以刷新」。
    request.extensions_mut().insert(DesktopAccessInfo(access));
    next.run(request).await
}

pub struct ApplicationController;

impl ApplicationController {
    /// 启动Web服务器
    pub async fn serve(
        listener: TcpListener,
        enable_login_guard: bool,
        secure_session_cookie: bool,
        desktop_token: Option<String>,
        service_register: ServiceRegister,
        fleet: Fleet,
        shutdown: Option<BoxFuture<'static, ()>>,
    ) -> AppResult<()> {
        // 会话层配置
        // 使用 tower-sessions 建立会话层，将会话作为请求扩展提供
        let session_store = SqliteStore::new(service_register.pool.clone());
        session_store
            .migrate()
            .await
            .change_context(AppError::Unknown)?;

        service_register.douyu_keeper.start();

        // 启动定期清理过期会话的任务
        let deletion_task = tokio::task::spawn(
            session_store
                .clone()
                .continuously_delete_expired(tokio::time::Duration::from_secs(60)),
        );

        // 生成用于签名会话cookie的加密密钥
        // let key = Key::generate();

        // 配置会话管理层
        let session_layer = SessionManagerLayer::new(session_store)
            // The server itself only speaks plain HTTP, and browsers refuse to
            // store `Secure` cookies delivered over insecure remote origins, so
            // a forced `Secure` attribute on non-loopback binds silently broke
            // every direct-HTTP login. Default to a non-`Secure` cookie and let
            // deployments behind an HTTPS reverse proxy opt in explicitly via
            // `--secure-session-cookie`.
            .with_secure(secure_session_cookie)
            .with_name("biliup.sid")
            .with_expiry(Expiry::OnInactivity(Duration::days(7)));
        // .with_signed(key);

        // 认证服务配置
        // 将会话层与后端结合，建立认证服务，将认证会话作为请求扩展提供
        let backend = Backend::new(service_register.pool.clone());
        let auth_layer = AuthManagerLayerBuilder::new(backend, session_layer).build();

        // 构建应用程序路由
        // 是否启用登录保护
        let mut protected_routes =
            server::router::router(service_register.clone()).route("/v1/ws/logs", get(ws_logs));
        if let Some(fleet_routes) = fleet.router() {
            protected_routes = protected_routes.merge(fleet_routes);
        }
        protected_routes = fleet.guard(protected_routes);

        // I22：桌面票据路由只挂在桌面令牌保护的业务路由上。
        let desktop_auth = desktop_token.map(|token| DesktopAuthState {
            token,
            tickets: DesktopTickets::new(),
        });
        if let Some(auth) = &desktop_auth {
            protected_routes = protected_routes.merge(
                axum::Router::new()
                    .route(
                        "/v1/desktop-ticket",
                        axum::routing::post(issue_desktop_ticket),
                    )
                    .with_state(auth.clone()),
            );
        }
        let mut app = with_optional_auth(protected_routes, enable_login_guard);
        // I22：桌面本地服务令牌只包已经挂上的业务接口（含 WebSocket）。
        // 静态资源在 fallback 里、短链桥接在下面才 merge，都不经过这一层。
        if let Some(auth) = desktop_auth {
            app = app.layer(axum::middleware::from_fn_with_state(
                auth.clone(),
                require_desktop_token,
            ));
        }
        app = app
            .merge(crate::server::api::shortvideo::bridge_router())
            .layer(Extension(fleet.capability()))
            .layer(auth_layer) // 添加认证层
            .layer(development_cors())
            .fallback(static_handler); // 静态文件处理回退

        // 启动HTTP服务器
        let addr = listener.local_addr().change_context(AppError::Unknown)?;
        info!("routes initialized, listening on {}", addr);

        // `shutdown_signal` 完成后 axum 才开始排空已有连接，而排空本身没有任何
        // 超时：常驻的 websocket / 预览长连接不断开，进程就永远卡在关机里。
        // 用一个看门狗掐它：关机信号处理完后开始计时，超时就 abort 服务任务。
        // 注意：`abort_handle()` 必须在 async 块外面取——块里直接用
        // `deletion_task` 会把整个任务 move 进去，后面就没法再 `.await` 它了。
        let (drain_started_tx, drain_started_rx) = tokio::sync::oneshot::channel::<()>();
        let (server_done_tx, server_done_rx) = tokio::sync::oneshot::channel::<()>();
        let deletion_abort = deletion_task.abort_handle();
        let shutdown_future = async move {
            shutdown_signal(deletion_abort, service_register, fleet, shutdown).await;
            let _ = drain_started_tx.send(());
        };
        let server_task = tokio::spawn(async move {
            // `axum::serve(...).with_graceful_shutdown(...)` 返回的是
            // `IntoFuture` 而不是 `Future`，不能直接 `tokio::spawn`；
            // 包一层 async 块再 `.await` 它。
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(shutdown_future)
            .await
        });
        let server_abort = server_task.abort_handle();
        tokio::spawn(async move {
            if drain_started_rx.await.is_err() {
                return;
            }
            tokio::select! {
                _ = server_done_rx => {}
                _ = tokio::time::sleep(GRACEFUL_DRAIN_TIMEOUT) => {
                    error!(
                        "优雅关闭排空连接超过 {} 秒（可能有常驻 websocket / 预览长连接未断开），直接退出",
                        GRACEFUL_DRAIN_TIMEOUT.as_secs()
                    );
                    server_abort.abort();
                }
            }
        });
        match server_task.await {
            Ok(result) => {
                let _ = server_done_tx.send(());
                result
                    .change_context(AppError::Unknown)
                    .attach("error while starting API server")?;
            }
            Err(join_err) if join_err.is_cancelled() => {
                // 看门狗 abort（排空超时）或外部取消：进程本来就要退出。
                info!("API server stopped during graceful shutdown");
            }
            Err(join_err) => {
                error!("API server task failed: {join_err}");
                return Err(AppError::Unknown.into());
            }
        }

        // 等待会话清理任务完成
        match deletion_task.await {
            Ok(Ok(())) => { /* 正常完成 */ }
            Ok(Err(e)) => {
                // 真正业务错误
                return Err(e).change_context(AppError::Unknown);
            }
            Err(join_err) if join_err.is_cancelled() => {
                info!("Deletion task cancelled on shutdown");
            }
            Err(join_err) if join_err.is_panic() => {
                error!("Deletion task panicked: {join_err}");
                return Err(AppError::Unknown.into());
            }
            Err(join_err) => {
                error!("Join error: {join_err}");
                return Err(AppError::Unknown.into());
            }
        }

        Ok(())
    }
}

/// 开发前端与后端不同源时仍需保存并发送会话 Cookie。
/// 带凭据的 CORS 不能使用通配 origin、methods 或 headers。
/// BUG-28：仅开发构建（debug_assertions）放行 localhost:3000 跨源凭据；
/// 发布构建返回空 CORS（fail-closed），避免公网部署时任意本机页面携带凭据访问。
fn development_cors() -> CorsLayer {
    if !cfg!(debug_assertions) {
        return CorsLayer::new();
    }
    CorsLayer::new()
        .allow_headers([http::header::CONTENT_TYPE])
        .expose_headers([
            http::HeaderName::from_static("x-dvr-start-ms"),
            http::HeaderName::from_static("x-dvr-segment-id"),
            http::HeaderName::from_static("x-biliup-full"),
            http::HeaderName::from_static("x-biliup-filmstrip-layout"),
            http::HeaderName::from_static("x-editor-frame"),
            // N10：开发前端与后端不同源时，`isDesktopTokenUnauthorized` 要读得到这个标记头，
            // 否则跨源响应里它被 CORS 过滤掉，401 会被误判成会话失效。
            http::HeaderName::from_static(DESKTOP_AUTH_HEADER),
        ])
        .allow_origin(["http://localhost:3000".parse::<HeaderValue>().unwrap()])
        .allow_credentials(true)
        .allow_methods([
            http::Method::GET,
            http::Method::POST,
            http::Method::PUT,
            http::Method::PATCH,
            http::Method::DELETE,
            http::Method::HEAD,
            http::Method::OPTIONS,
        ])
}

/// 业务路由统一挂访问控制层：`--auth` 开启时校验登录与权限点（默认拒绝），
/// 关闭时视为超管。登录相关接口与 `/v1/me*` 在这层之外。
fn with_optional_auth(app: axum::Router<()>, enable_login_guard: bool) -> axum::Router<()> {
    if enable_login_guard {
        app.merge(web_users::admin_router())
            .route_layer(from_fn(access::require_permission))
            .merge(web_users::me_router())
            .merge(auth::router())
    } else {
        app.route_layer(from_fn(access::unrestricted))
            .merge(web_users::unrestricted_me_router())
    }
}

/// Sidecar 契约：宿主关闭 stdin 时也要优雅退出，避免 Mini App 子进程残留。
/// 与 OS 信号并发监听，任一触发即进入排空流程。
pub fn shutdown_signal_with_stdin_eof() -> BoxFuture<'static, ()> {
    Box::pin(async {
        use tokio::io::AsyncReadExt;
        let stdin_eof = async {
            let mut stdin = tokio::io::stdin();
            let mut buf = [0u8; 64];
            loop {
                match stdin.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        };
        tokio::select! {
            _ = os_shutdown_signal() => {}
            _ = stdin_eof => {
                info!("stdin 已关闭，Sidecar 开始优雅退出");
            }
        }
    })
}

/// 优雅关闭信号处理
async fn shutdown_signal(
    deletion_task_abort_handle: AbortHandle,
    service_register: ServiceRegister,
    fleet: Fleet,
    shutdown: Option<BoxFuture<'static, ()>>,
) {
    match shutdown {
        Some(shutdown) => shutdown.await,
        None => os_shutdown_signal().await,
    }
    deletion_task_abort_handle.abort();
    // N5：fleet 收尾必须设上限。中继/HA 对端挂死时 `fleet.shutdown()` 会一直等下去，
    // 而排空看门狗要等这个函数返回才开始计时——不掐这里，CLI 部署会永久卡住关机。
    match tokio::time::timeout(FLEET_SHUTDOWN_TIMEOUT, fleet.shutdown()).await {
        Ok(()) => {}
        Err(_) => error!(
            "fleet 收尾超过 {} 秒未完成（中继或 HA 对端可能挂死），继续关机",
            FLEET_SHUTDOWN_TIMEOUT.as_secs()
        ),
    }
    service_register.cleanup().await;
}

async fn os_shutdown_signal() {
    // 监听Ctrl+C信号
    let ctrl_c = async {
        signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    // Unix系统下监听SIGTERM信号
    #[cfg(unix)]
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("failed to install signal handler")
            .recv()
            .await;
    };

    // 非Unix系统下使用pending future
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    // 等待任一信号触发
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DESKTOP_TICKET_CAPACITY, DESKTOP_TICKET_TTL, DesktopAuthState, DesktopTickets,
        TicketIssueError, canonical_query, constant_time_eq, desktop_ticket_from_query,
        desktop_ticket_route_allowed, desktop_token_matches, desktop_token_required_response,
        development_cors, is_desktop_recording_file_path, is_public_desktop_asset,
        require_desktop_token, with_optional_auth,
    };
    use crate::server::api::auth;
    use crate::server::infrastructure::connection_pool::ConnectionManager;
    use crate::server::infrastructure::users::Backend;
    use axum::Router;
    use axum::body::Body;
    use axum::http::{HeaderMap, Request, StatusCode, header};
    use axum::routing::{get, post};
    use axum_login::AuthManagerLayerBuilder;
    use std::time::Instant;
    use tower::ServiceExt;
    use tower_sessions::SessionManagerLayer;
    use tower_sessions_sqlx_store::SqliteStore;

    /// I22：桌面 token 只认精确的 header 值；cookie 不再接受（cookie 不区分端口，
    /// 同机其他端口的页面能读到/覆盖它）。
    #[test]
    fn desktop_token_accepts_only_the_exact_header() {
        let token = "abc123";
        let mut headers = HeaderMap::new();
        assert!(!desktop_token_matches(&headers, token), "缺令牌必须拒绝");

        headers.insert(header::COOKIE, "amb_desktop_token=abc123".parse().unwrap());
        assert!(
            !desktop_token_matches(&headers, token),
            "cookie 不能代替 header"
        );

        headers.insert("x-desktop-token", "abc123".parse().unwrap());
        assert!(desktop_token_matches(&headers, token), "header 必须放行");

        headers.insert("x-desktop-token", "abc1234".parse().unwrap());
        assert!(!desktop_token_matches(&headers, token), "错误值必须拒绝");
    }

    /// BUG-19：录像下载用原生 <a href> 触发，带不了 X-Desktop-Token，所以 /static/{file}
    /// 必须能换到一次性票据；但只认单段普通文件名，路径穿越一律拒绝。
    #[test]
    fn recording_downloads_can_use_a_desktop_ticket_but_not_to_traverse() {
        let get = |path: &str| desktop_ticket_route_allowed(&axum::http::Method::GET, path);
        assert!(get("/static/2026-12-05_20-00-00.mp4"), "录像下载必须能换票");
        assert!(get("/static/session-1.flv"));
        for blocked in [
            "/static/",
            "/static/..",
            "/static/../data.sqlite3",
            "/static/sub/dir/file.mp4",
            "/static/.hidden.mp4",
            "/static/no-extension",
            "/staticevil/x.mp4",
            "/v1/streamers",
        ] {
            assert!(!get(blocked), "{blocked} 不能换票");
        }
        // 只放行 GET：票据是给浏览器导航用的，不能让 POST 也走 URL 承载凭证。
        assert!(!desktop_ticket_route_allowed(
            &axum::http::Method::POST,
            "/static/2026-12-05_20-00-00.mp4"
        ));
        assert!(is_desktop_recording_file_path("/static/a.mp4"));
    }

    /// I22：中间件挡住无令牌请求，放行带 header 的请求；封面/头像图片不需要令牌。
    #[tokio::test]
    async fn desktop_token_middleware_rejects_and_accepts() {
        let auth = DesktopAuthState {
            token: "tok".to_string(),
            tickets: DesktopTickets::new(),
        };
        let app = Router::new()
            .route("/v1/x", get(|| async { "ok" }))
            .route("/v1/streamers/1/cover", get(|| async { "cover" }))
            .layer(axum::middleware::from_fn_with_state(
                auth,
                require_desktop_token,
            ));

        let missing = app
            .clone()
            .oneshot(Request::builder().uri("/v1/x").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
        // N10：401 必须带来源标记，前端才能区分「桌面令牌」和「会话失效」。
        assert_eq!(
            missing
                .headers()
                .get("x-biliup-auth")
                .and_then(|value| value.to_str().ok()),
            Some("desktop-token")
        );

        let ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/x")
                    .header("x-desktop-token", "tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);

        let cover = app
            .oneshot(
                Request::builder()
                    .uri("/v1/streamers/1/cover")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cover.status(), StatusCode::OK, "封面图片应豁免令牌");
    }

    /// N4：等长但不同的令牌必须判否（旧的 `==` 在这里也返回 false，但新实现要保证
    /// 比较过程不因首个不同字节提前返回——这里以行为断言，等长输入是必要前提）。
    #[test]
    fn constant_time_compare_handles_equal_length_mismatch() {
        assert!(constant_time_eq(b"abcd", b"abcd"));
        assert!(!constant_time_eq(b"abcd", b"abce"));
        assert!(!constant_time_eq(b"abcd", b"abc"));
        assert!(constant_time_eq(b"", b""));
        // 只看首个字节就不同的用例：结果仍必须为 false。
        assert!(!constant_time_eq(b"xbcdef", b"abcdef"));
    }

    /// N2：一次性 ticket 只能用于签发时绑定的方法与路径，且用后即焚。
    #[tokio::test]
    async fn desktop_ticket_is_one_shot_and_path_bound() {
        let auth = DesktopAuthState {
            token: "tok".to_string(),
            tickets: DesktopTickets::new(),
        };
        let app = Router::new()
            .route("/v1/danmaku", get(|| async { "sse" }))
            .route("/v1/ws/logs", get(|| async { "logs" }))
            .layer(axum::middleware::from_fn_with_state(
                auth.clone(),
                require_desktop_token,
            ));

        // 错路径：不放行，且这张票当场作废（一经出示即焚，避免被拿去试探别的端点）。
        let wrong_path_ticket = auth
            .tickets
            .issue(&axum::http::Method::GET, "/v1/danmaku", None)
            .unwrap();
        let wrong_path = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/v1/ws/logs?desktop_ticket={wrong_path_ticket}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong_path.status(), StatusCode::UNAUTHORIZED);
        let burned = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/v1/danmaku?desktop_ticket={wrong_path_ticket}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(burned.status(), StatusCode::UNAUTHORIZED, "错路径用过即焚");

        // 正确路径：放行。
        let ticket = auth
            .tickets
            .issue(&axum::http::Method::GET, "/v1/danmaku", None)
            .unwrap();
        let ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/v1/danmaku?desktop_ticket={ticket}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);

        // 重放同一张票：已消费，必须拒绝。
        let replay = app
            .oneshot(
                Request::builder()
                    .uri(format!("/v1/danmaku?desktop_ticket={ticket}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::UNAUTHORIZED);
    }

    /// BUG-19：换票端 `query.path` 经 `Query` 反序列化已经解码，而中间件拿到的是
    /// `request.uri().path()` 的百分号编码形态。中文主播名与空格经 `encodeURIComponent`
    /// 必然被编码，两侧形态不同就永远匹配不上——录像下载对绝大多数文件名直接 403。
    #[tokio::test]
    async fn desktop_ticket_matches_percent_encoded_recording_names() {
        let auth = DesktopAuthState {
            token: "tok".to_string(),
            tickets: DesktopTickets::new(),
        };
        let app = Router::new()
            .route("/static/{path}", get(|| async { "file" }))
            .layer(axum::middleware::from_fn_with_state(
                auth.clone(),
                require_desktop_token,
            ));

        // 前端 recordingFileUrl 对文件名做 encodeURIComponent 后再换票。
        let decoded = "/static/团战 _ 翻盘.mp4";
        let encoded = "/static/%E5%9B%A2%E6%88%98%20_%20%E7%BF%BB%E7%9B%98.mp4";
        let ticket = auth
            .tickets
            .issue(&axum::http::Method::GET, decoded, None)
            .unwrap();
        let ok = app
            .oneshot(
                Request::builder()
                    .uri(format!("{encoded}?desktop_ticket={ticket}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            ok.status(),
            StatusCode::OK,
            "编码形态的请求必须能消费按解码形态签发的票"
        );

        // 解码只用于比对，不放宽签发端：编码与被编码的穿越路径都换不到票。
        assert!(!desktop_ticket_route_allowed(
            &axum::http::Method::GET,
            "/static/%2e%2e%2fdata.sqlite3"
        ));
        assert!(!desktop_ticket_route_allowed(
            &axum::http::Method::GET,
            "/static/../data.mp4"
        ));
    }

    /// N2：方法不同也不放行（票据绑定 method + path）。
    #[test]
    fn desktop_ticket_is_method_bound() {
        let tickets = DesktopTickets::new();
        let ticket = tickets
            .issue(&axum::http::Method::GET, "/v1/ws/live-rates", None)
            .unwrap();
        assert!(!tickets.consume(
            &ticket,
            &axum::http::Method::DELETE,
            "/v1/ws/live-rates",
            None
        ));
        let ticket = tickets
            .issue(&axum::http::Method::GET, "/v1/ws/live-rates", None)
            .unwrap();
        assert!(tickets.consume(&ticket, &axum::http::Method::GET, "/v1/ws/live-rates", None));
        assert!(!tickets.consume(&ticket, &axum::http::Method::GET, "/v1/ws/live-rates", None));
    }

    /// N2 + Q-B1：换票只给浏览器原生传输的 GET 路由；其它方法 / 路径在发票前就拒绝。
    ///
    /// 单房间 SSE 走精确分段模板（数字 id + 恰好三段），任何形状不对的变体都不放行。
    #[test]
    fn ticket_issuing_is_limited_to_native_transport_routes() {
        let tickets = DesktopTickets::new();
        for path in [
            "/v1/danmaku",
            "/v1/ws/live-rates",
            "/v1/ws/logs",
            // Q-B1：单房间 SSE 也是 EventSource，必须能换到票。
            "/v1/streamers/1/danmaku",
            "/v1/streamers/987654321/danmaku",
        ] {
            assert!(
                tickets.issue(&axum::http::Method::GET, path, None).is_ok(),
                "{path} 必须允许换票"
            );
        }
        for (method, path) in [
            (axum::http::Method::GET, "/v1/streamers"),
            (axum::http::Method::GET, "/v1/streamers/1/cover"),
            (axum::http::Method::GET, "/v1/live-rates"),
            (axum::http::Method::POST, "/v1/danmaku"),
            (axum::http::Method::DELETE, "/v1/ws/logs"),
            (axum::http::Method::GET, "/v1/danmaku/extra"),
            (axum::http::Method::GET, "v1/danmaku"),
            // Q-B1 负例：形状不对就不能拿到 URL 承载凭证。
            (axum::http::Method::GET, "/v1/streamers/abc/danmaku"),
            (axum::http::Method::GET, "/v1/streamers//danmaku"),
            (axum::http::Method::GET, "/v1/streamers/1/2/danmaku"),
            (axum::http::Method::GET, "/v1/streamers/1/danmaku/"),
            (axum::http::Method::GET, "/v1/streamers/-1/danmaku"),
            (axum::http::Method::GET, "/v1/streamers/1%2F2/danmaku"),
            (axum::http::Method::POST, "/v1/streamers/1/danmaku"),
        ] {
            assert_eq!(
                tickets.issue(&method, path, None).unwrap_err(),
                TicketIssueError::NotAllowed,
                "{method} {path} 不该发票"
            );
        }
    }

    /// Q-B1：单房间 SSE 的票据同样绑定路径与查询串、一次性。
    #[test]
    fn single_room_danmaku_ticket_binds_path_and_query() {
        let tickets = DesktopTickets::new();
        let ticket = tickets
            .issue(&axum::http::Method::GET, "/v1/streamers/7/danmaku", None)
            .unwrap();
        // 路径上少一段/多一段都不能顶用。
        assert!(!tickets.consume(
            &ticket,
            &axum::http::Method::GET,
            "/v1/streamers/7/danmaku/extra",
            None
        ));
        let ticket = tickets
            .issue(
                &axum::http::Method::GET,
                "/v1/streamers/7/danmaku",
                Some("a=1"),
            )
            .unwrap();
        assert!(!tickets.consume(
            &ticket,
            &axum::http::Method::GET,
            "/v1/streamers/7/danmaku",
            Some("a=2")
        ));
        let ticket = tickets
            .issue(&axum::http::Method::GET, "/v1/streamers/7/danmaku", None)
            .unwrap();
        assert!(tickets.consume(
            &ticket,
            &axum::http::Method::GET,
            "/v1/streamers/7/danmaku",
            None
        ));
        // 成功消费后不能再用。
        assert!(!tickets.consume(
            &ticket,
            &axum::http::Method::GET,
            "/v1/streamers/7/danmaku",
            None
        ));
    }

    /// 换票端点：白名单外的 method/path 回 400，且不会留下票据。
    #[tokio::test]
    async fn ticket_endpoint_rejects_non_whitelisted_targets_before_issuing() {
        let auth = DesktopAuthState {
            token: "tok".to_string(),
            tickets: DesktopTickets::new(),
        };
        let app = Router::new()
            .route("/v1/desktop-ticket", post(super::issue_desktop_ticket))
            .with_state(auth.clone());
        for (method, path) in [
            ("POST", "/v1/streamers"),
            ("GET", "/v1/streamers/1/cover"),
            ("GET", "/v1/streamers/abc/danmaku"),
            ("GET", "/v1/streamers/1/2/danmaku"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!("/v1/desktop-ticket?method={method}&path={path}"))
                        .header("x-desktop-token", "tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "{method} {path}"
            );
        }
        assert!(
            auth.tickets.0.lock().unwrap().is_empty(),
            "白名单外的请求不能在票表里留下任何票据"
        );
        // 白名单内：照常发票（含 Q-B1 的单房间 SSE）。
        for path in ["/v1/danmaku", "/v1/streamers/1/danmaku"] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!(
                            "/v1/desktop-ticket?method=GET&path={}",
                            url::form_urlencoded::byte_serialize(path.as_bytes())
                                .collect::<String>()
                        ))
                        .header("x-desktop-token", "tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let body = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert!(json["ticket"].as_str().is_some_and(|t| !t.is_empty()));
        }
    }

    /// N2 + Q-B2：票据表有上限；签发前先清过期票，过期票不占位。
    #[test]
    fn ticket_table_is_capacity_bounded_and_prunes_expired_grants() {
        let tickets = DesktopTickets::new();
        for _ in 0..DESKTOP_TICKET_CAPACITY {
            tickets
                .issue(&axum::http::Method::GET, "/v1/danmaku", None)
                .unwrap();
        }
        assert_eq!(
            tickets
                .issue(&axum::http::Method::GET, "/v1/danmaku", None)
                .unwrap_err(),
            TicketIssueError::AtCapacity
        );
        // 满额时报告的是最早到期票的剩余时间（>=1 秒），供 429 的 Retry-After 使用。
        let wait = tickets.earliest_expiry_in(Instant::now()).as_secs();
        assert!((1..=DESKTOP_TICKET_TTL.as_secs()).contains(&wait), "{wait}");

        // 把全部票据改成已过期：下一次签发会先清掉它们，于是又能正常发票。
        let now = Instant::now();
        {
            let mut guard = tickets.0.lock().unwrap();
            for grant in guard.values_mut() {
                grant.expires_at = now - std::time::Duration::from_secs(1);
            }
        }
        let fresh = tickets
            .issue(&axum::http::Method::GET, "/v1/danmaku", None)
            .unwrap();
        assert_eq!(tickets.0.lock().unwrap().len(), 1);
        assert!(tickets.consume(&fresh, &axum::http::Method::GET, "/v1/danmaku", None));
    }

    /// Q-B2：只换不消费的失败连接不该把表占满整个 TTL——消费路径也顺手回收过期票。
    #[test]
    fn consuming_prunes_expired_grants_left_by_failed_connections() {
        let tickets = DesktopTickets::new();
        let mut issued = Vec::new();
        for _ in 0..4 {
            issued.push(
                tickets
                    .issue(&axum::http::Method::GET, "/v1/danmaku", None)
                    .unwrap(),
            );
        }
        let now = Instant::now();
        {
            let mut guard = tickets.0.lock().unwrap();
            for (ticket, grant) in guard.iter_mut() {
                // 除最后一张外全部过期。
                if ticket != issued.last().unwrap() {
                    grant.expires_at = now - std::time::Duration::from_secs(1);
                }
            }
        }
        let live = issued.last().unwrap().clone();
        assert!(tickets.consume(&live, &axum::http::Method::GET, "/v1/danmaku", None));
        assert!(
            tickets.0.lock().unwrap().is_empty(),
            "消费路径必须把过期票一起清掉，表里只剩这张已被消费的票"
        );
    }

    /// N2：过期票据即使没被清理也消费不了。
    #[test]
    fn ticket_expires_after_its_ttl() {
        let tickets = DesktopTickets::new();
        let ticket = tickets
            .issue(&axum::http::Method::GET, "/v1/ws/logs", None)
            .unwrap();
        {
            let mut guard = tickets.0.lock().unwrap();
            guard.get_mut(&ticket).unwrap().expires_at = Instant::now();
        }
        assert!(
            !tickets.consume(&ticket, &axum::http::Method::GET, "/v1/ws/logs", None),
            "TTL 到期后不能再消费"
        );
    }

    /// N2：同一张票被两个请求同时消费，只能有一个成功（单次原子消费）。
    #[tokio::test]
    async fn ticket_cannot_be_consumed_twice_concurrently() {
        let auth = DesktopAuthState {
            token: "tok".to_string(),
            tickets: DesktopTickets::new(),
        };
        let ticket = auth
            .tickets
            .issue(&axum::http::Method::GET, "/v1/danmaku", None)
            .unwrap();
        let app = Router::new()
            .route("/v1/danmaku", get(|| async { "sse" }))
            .layer(axum::middleware::from_fn_with_state(
                auth.clone(),
                require_desktop_token,
            ));
        let request = || {
            Request::builder()
                .uri(format!("/v1/danmaku?desktop_ticket={ticket}"))
                .body(Body::empty())
                .unwrap()
        };
        let (first, second) = tokio::join!(
            app.clone().oneshot(request()),
            app.clone().oneshot(request())
        );
        let statuses = [first.unwrap().status(), second.unwrap().status()];
        assert_eq!(
            statuses.iter().filter(|s| **s == StatusCode::OK).count(),
            1,
            "并发消费只允许一个成功：{statuses:?}"
        );
        assert_eq!(
            statuses
                .iter()
                .filter(|s| **s == StatusCode::UNAUTHORIZED)
                .count(),
            1
        );
    }

    /// N2：票据绑规范化查询串——参数顺序/编码可等价，改 ids / session / file 就拒绝且票即焚。
    #[test]
    fn desktop_ticket_is_bound_to_the_canonical_target_query() {
        assert_eq!(
            canonical_query(Some("ids=1%2C2&desktop_ticket=abc")).as_deref(),
            Some("ids=1%2C2")
        );
        assert_eq!(
            canonical_query(Some("file=a.log")),
            Some("file=a.log".into())
        );
        assert_eq!(
            canonical_query(Some("ids=1,2")),
            canonical_query(Some("ids=1%2C2"))
        );
        assert_eq!(
            canonical_query(Some("b=2&a=1")),
            canonical_query(Some("a=1&b=2")),
            "参数顺序不影响等价性"
        );
        assert_eq!(
            canonical_query(Some("file=a&file=b")),
            Some("file=a&file=b".into()),
            "重复参数必须保留"
        );
        assert_ne!(
            canonical_query(Some("ids=1,2")),
            canonical_query(Some("ids=1,3"))
        );

        let tickets = DesktopTickets::new();
        let ticket = tickets
            .issue(
                &axum::http::Method::GET,
                "/v1/danmaku",
                Some("ids=1%2C2&session=s1"),
            )
            .unwrap();
        // 顺序/编码等价：放行（票据一次性，这里只看结果）。
        assert!(tickets.consume(
            &ticket,
            &axum::http::Method::GET,
            "/v1/danmaku",
            Some("session=s1&ids=1,2&desktop_ticket=t")
        ));

        for changed in ["ids=1%2C3&session=s1", "ids=1%2C2&session=s2", "ids=1%2C2"] {
            let ticket = tickets
                .issue(
                    &axum::http::Method::GET,
                    "/v1/danmaku",
                    Some("ids=1%2C2&session=s1"),
                )
                .unwrap();
            assert!(
                !tickets.consume(
                    &ticket,
                    &axum::http::Method::GET,
                    "/v1/danmaku",
                    Some(changed)
                ),
                "{changed} 必须拒绝"
            );
            // 票已焚：改回原查询串也用不了。
            assert!(!tickets.consume(
                &ticket,
                &axum::http::Method::GET,
                "/v1/danmaku",
                Some("ids=1%2C2&session=s1")
            ));
        }
    }

    /// 换票端点会把目标 query 存进票据；消费时中继到目标 URL 的那一份必须对得上。
    #[tokio::test]
    async fn ticket_endpoint_binds_the_target_query_to_the_ticket() {
        let auth = DesktopAuthState {
            token: "tok".to_string(),
            tickets: DesktopTickets::new(),
        };
        let app = Router::new()
            .route("/v1/desktop-ticket", post(super::issue_desktop_ticket))
            .with_state(auth.clone());
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/desktop-ticket?method=GET&path=%2Fv1%2Fws%2Flogs&query=file%3Da.log")
                    .header("x-desktop-token", "tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let ticket = json["ticket"].as_str().unwrap();
        assert!(auth.tickets.consume(
            ticket,
            &axum::http::Method::GET,
            "/v1/ws/logs",
            Some("desktop_ticket=x&file=a.log")
        ));

        // 换一个目标文件：签发的票绑的是 a.log，b.log 不能复用。
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/desktop-ticket?method=GET&path=%2Fv1%2Fws%2Flogs&query=file%3Da.log")
                    .header("x-desktop-token", "tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let ticket = json["ticket"].as_str().unwrap();
        assert!(!auth.tickets.consume(
            ticket,
            &axum::http::Method::GET,
            "/v1/ws/logs",
            Some("file=b.log")
        ));
    }

    /// N2：换票 → 带票建连的完整链路：换票端点签出的票能且只能用一次，
    /// 目标查询串顺序不同也等价，改参数则拒绝。
    #[tokio::test]
    async fn ticket_issued_through_the_endpoint_unlocks_exactly_one_matching_request() {
        let auth = DesktopAuthState {
            token: "tok".to_string(),
            tickets: DesktopTickets::new(),
        };
        let app = Router::new()
            .route("/v1/ws/live-rates", get(|| async { "rates" }))
            .route("/v1/desktop-ticket", post(super::issue_desktop_ticket))
            .with_state(auth.clone())
            .layer(axum::middleware::from_fn_with_state(
                auth.clone(),
                require_desktop_token,
            ));

        let issue = |query: &'static str| {
            let app = app.clone();
            async move {
                let response = app
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri(format!(
                                "/v1/desktop-ticket?method=GET&path=%2Fv1%2Fws%2Flive-rates&query={query}"
                            ))
                            .header("x-desktop-token", "tok")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                axum::body::to_bytes(response.into_body(), 4096)
                    .await
                    .unwrap()
            }
        };
        let ticket_of = |body: bytes::Bytes| {
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            json["ticket"].as_str().unwrap().to_string()
        };

        // 签给 `session=a&open=1`，用顺序相反、编码不同的等价查询串建连：放行。
        let ticket = ticket_of(issue("session%3Da%26open%3D1").await);
        let ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/v1/ws/live-rates?open=1&session=a&desktop_ticket={ticket}"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        let replay = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/v1/ws/live-rates?session=a&open=1&desktop_ticket={ticket}"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::UNAUTHORIZED, "票只能用一次");

        // 签给 `session=a`，用 `session=b` 建连：拒绝，且票被烧掉。
        let ticket = ticket_of(issue("session%3Da").await);
        let wrong = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/v1/ws/live-rates?session=b&desktop_ticket={ticket}"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
        let burned = app
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/v1/ws/live-rates?session=a&desktop_ticket={ticket}"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            burned.status(),
            StatusCode::UNAUTHORIZED,
            "改 query 用过即焚"
        );
    }

    /// N2：查询串解析只认 desktop_ticket，不把别的参数当票。
    #[test]
    fn desktop_ticket_query_parsing() {
        assert_eq!(
            desktop_ticket_from_query(Some("ids=1,2&desktop_ticket=abc")),
            Some("abc")
        );
        assert_eq!(desktop_ticket_from_query(Some("desktop_ticket=")), None);
        assert_eq!(desktop_ticket_from_query(Some("ids=1")), None);
        assert_eq!(desktop_ticket_from_query(None), None);
    }

    /// N6：豁免路径必须精确到 /{id}/(cover|avatar)，宽前缀不能让别的路由偷渡。
    #[test]
    fn public_asset_paths_are_exact() {
        assert!(is_public_desktop_asset("/v1/streamers/1/cover"));
        assert!(is_public_desktop_asset("/v1/streamers/42/avatar"));
        assert!(!is_public_desktop_asset("/v1/streamers/1/x/cover"));
        assert!(!is_public_desktop_asset("/v1/streamers/1/cover/x"));
        assert!(!is_public_desktop_asset("/v1/streamers/abc/cover"));
        assert!(!is_public_desktop_asset("/v1/streamers/1/live"));
    }

    /// N10：401 响应必须带来源标记，且文案可被前端识别。
    #[test]
    fn desktop_unauthorized_response_is_tagged() {
        let response = desktop_token_required_response();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response
                .headers()
                .get("x-biliup-auth")
                .and_then(|value| value.to_str().ok()),
            Some("desktop-token")
        );
    }

    #[tokio::test]
    async fn development_cors_allows_credentialed_login_preflight() {
        let app = Router::new()
            .route("/v1/users/login", post(|| async { StatusCode::OK }))
            .layer(development_cors());
        let response = app
            .oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri("/v1/users/login")
                    .header(header::ORIGIN, "http://localhost:3000")
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                    .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "content-type")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers();
        assert_eq!(
            headers[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "http://localhost:3000"
        );
        assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_CREDENTIALS], "true");
        assert_eq!(
            headers[header::ACCESS_CONTROL_ALLOW_HEADERS],
            "content-type"
        );
        assert!(
            headers[header::ACCESS_CONTROL_ALLOW_METHODS]
                .to_str()
                .unwrap()
                .split(',')
                .any(|method| method == "POST")
        );
    }

    /// N10：开发前端与后端不同源，`x-biliup-auth` 必须在 `Access-Control-Expose-Headers` 里，
    /// 否则前端读不到 401 上的来源标记，会把「桌面令牌缺失」误判成会话失效跳登录页。
    #[tokio::test]
    async fn development_cors_exposes_the_desktop_auth_header() {
        let app = Router::new()
            .route("/v1/x", get(|| async { StatusCode::UNAUTHORIZED }))
            .layer(development_cors());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/v1/x")
                    .header(header::ORIGIN, "http://localhost:3000")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let exposed = response.headers()[header::ACCESS_CONTROL_EXPOSE_HEADERS]
            .to_str()
            .unwrap()
            .split(',')
            .map(str::trim)
            .collect::<Vec<_>>();
        assert!(
            exposed.contains(&"x-biliup-auth"),
            "expose_headers 必须含 x-biliup-auth：{exposed:?}"
        );
    }

    #[tokio::test]
    async fn development_cors_allows_session_cookie_only_for_development_origin() {
        let app = Router::new()
            .route(
                "/v1/users/login",
                post(|| async {
                    [(
                        header::SET_COOKIE,
                        "biliup.sid=test; HttpOnly; SameSite=Lax",
                    )]
                }),
            )
            .layer(development_cors());
        for origin in ["http://localhost:3000", "https://other.example"] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/users/login")
                        .header(header::ORIGIN, origin)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers()[header::SET_COOKIE],
                "biliup.sid=test; HttpOnly; SameSite=Lax"
            );
            if origin == "http://localhost:3000" {
                assert_eq!(
                    response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
                    origin
                );
                assert_eq!(
                    response.headers()[header::ACCESS_CONTROL_ALLOW_CREDENTIALS],
                    "true"
                );
            } else {
                assert!(
                    !response
                        .headers()
                        .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                );
            }
        }
    }

    async fn request_log_route(enable_login_guard: bool) -> StatusCode {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        let session_store = SqliteStore::new(pool.clone());
        session_store.migrate().await.unwrap();
        let auth_layer = AuthManagerLayerBuilder::new(
            Backend::new(pool),
            SessionManagerLayer::new(session_store).with_secure(false),
        )
        .build();
        let protected = Router::new().route("/v1/ws/logs", get(|| async { StatusCode::OK }));
        let app = with_optional_auth(protected, enable_login_guard).layer(auth_layer);

        app.oneshot(
            Request::builder()
                .uri("/v1/ws/logs")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
    }

    #[tokio::test]
    async fn log_websocket_route_is_protected_when_auth_is_enabled() {
        assert_eq!(request_log_route(true).await, StatusCode::UNAUTHORIZED);
        assert_eq!(request_log_route(false).await, StatusCode::OK);
    }
    /// Issues a real login-session `Set-Cookie` through the register endpoint
    /// and returns the raw header value.
    async fn session_set_cookie_header(secure_session_cookie: bool) -> String {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        let session_store = SqliteStore::new(pool.clone());
        session_store.migrate().await.unwrap();
        let auth_layer = AuthManagerLayerBuilder::new(
            Backend::new(pool),
            SessionManagerLayer::new(session_store).with_secure(secure_session_cookie),
        )
        .build();
        let app = auth::router().layer(auth_layer);

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/users/register")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"username":"biliup","password":"test-password"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        response
            .headers()
            .get(header::SET_COOKIE)
            .expect("login must establish a session cookie")
            .to_str()
            .unwrap()
            .to_string()
    }

    /// Direct HTTP access (the default deployment) must not mark the session
    /// cookie `Secure`, otherwise browsers on remote non-HTTPS origins drop it
    /// and every login silently bounces back to the login page.
    #[tokio::test]
    async fn session_cookie_secure_attribute_follows_configuration() {
        assert!(
            !session_set_cookie_header(false).await.contains("Secure"),
            "default session cookie must work over plain HTTP"
        );
        assert!(
            session_set_cookie_header(true).await.contains("Secure"),
            "--secure-session-cookie must mark the cookie Secure"
        );
    }
}
