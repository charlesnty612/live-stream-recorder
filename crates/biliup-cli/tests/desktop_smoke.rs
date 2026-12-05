//! 1.0.2 复审修复的进程级冒烟：真实起服务、真实打 HTTP。
//!
//! 这里验证单测覆盖不到的「整条链路」行为，都在 `serve` 之下的真实路由栈里跑：
//!
//! - N10：令牌层 401 必须带 `x-biliup-auth: desktop-token` 标记头（前端据此不跳登录页）；
//! - P-E1：免令牌的 `<img>` 头像请求在缓存未命中时**不出站**，直接 404；
//! - P-B1/Q-B1：换票端点只认原生传输路由（含单房间 SSE），其它路径在发票前拒绝，且换票本身要令牌；
//! - P-B2：票据绑定签发时的规范化查询串，错查询也焚票，成功消费后也不能重复使用。
//!
//! 为什么只有一个 `#[tokio::test]`：`serve` 的 `work_dir` 切换的是**整个进程**的工作
//! 目录，`init_tracing_with` 也只能成功安装一次。多个测试并行会互相踩这两处，
//! 所以串成一个函数顺序跑完所有断言。

use std::time::Duration;

use biliup_cli::entry::{ServeOptions, init_tracing_with, serve};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const TOKEN: &str = "smoke-desktop-token";

/// 一条 HTTP/1.1 响应的解析结果。
struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// 发一条请求：额外头 + 可选 body，读完整响应并解析状态行/头/体。
async fn request(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> Option<Response> {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .ok()?;
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    head.push_str(body.unwrap_or_default());
    stream.write_all(head.as_bytes()).await.ok()?;

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.ok()?;
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|at| at + 4)?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.lines();
    let status = lines
        .next()?
        .split_whitespace()
        .nth(1)?
        .parse::<u16>()
        .ok()?;
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
        .collect();
    Some(Response {
        status,
        headers,
        body: raw[split..].to_vec(),
    })
}

/// 换一张票；返回 `(状态码, ticket 或错误体)`。
async fn issue_ticket(port: u16, query: &str, with_token: bool) -> (u16, String) {
    let path = format!("/v1/desktop-ticket?{query}");
    let headers: &[(&str, &str)] = if with_token {
        &[("X-Desktop-Token", TOKEN)]
    } else {
        &[]
    };
    let response = request(port, "POST", &path, headers, None)
        .await
        .expect("换票端点要有响应");
    let body = response.text();
    let ticket = body
        .split("\"ticket\":\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap_or_default()
        .to_string();
    (response.status, ticket)
}

#[tokio::test(flavor = "multi_thread")]
async fn desktop_token_layer_end_to_end() {
    let work_dir = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    // 日志层在这个测试二进制里只装一次；已装过时 init_tracing_with 会返回已有的 handle，
    // 不会失败（只有「外部装过别的订阅器」才会报错，测试里不存在这种情况）。
    let logging = init_tracing_with("warn", false).expect("init tracing");
    tokio::spawn(serve(ServeOptions {
        bind: "127.0.0.1".into(),
        port: 1,
        auth: false,
        secure_session_cookie: false,
        desktop_token: Some(TOKEN.to_string()),
        config: None,
        proxy: None,
        user_cookie: "cookies.json".into(),
        work_dir: Some(work_dir.path().to_path_buf()),
        log_handle: logging.handle(),
        listener: Some(listener),
        shutdown: Some(Box::pin(async move {
            let _ = stopped.await;
        })),
        ffmpeg: None,
        render_tools_dir: None,
        fleet: Default::default(),
    }));

    // 等服务真的能应答。
    let mut ready = false;
    for _ in 0..100 {
        if request(port, "GET", "/", &[], None).await.is_some() {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(ready, "服务在 10 秒内没有应答");
    assert!(
        work_dir.path().join("data/data.sqlite3").exists(),
        "工作目录下应建好数据库"
    );

    // ---- N10：401 带来源标记；带令牌放行 ----
    let denied = request(port, "GET", "/v1/streamers", &[], None)
        .await
        .expect("无令牌要有响应");
    assert_eq!(denied.status, 401, "无令牌访问 /v1 必须 401");
    assert_eq!(
        denied.header("x-biliup-auth"),
        Some("desktop-token"),
        "401 必须带 x-biliup-auth 标记，否则前端会误跳登录页"
    );

    let allowed = request(
        port,
        "GET",
        "/v1/streamers",
        &[("X-Desktop-Token", TOKEN)],
        None,
    )
    .await
    .expect("带令牌要有响应");
    assert_ne!(allowed.status, 401, "带正确令牌不该 401");

    // ---- P-E1：免令牌头像在缓存未命中时 404，且不等出站下载 ----
    let created = request(
        port,
        "POST",
        "/v1/streamers",
        &[
            ("X-Desktop-Token", TOKEN),
            ("Content-Type", "application/json"),
        ],
        Some(r#"{"url":"http://127.0.0.1:1/smoke","remark":"smoke"}"#),
    )
    .await
    .expect("建房间要有响应");
    assert!(
        (200..300).contains(&created.status),
        "建房间应成功，实际 {}：{}",
        created.status,
        created.text()
    );
    let created_body = created.text();
    let id = created_body
        .split("\"id\":")
        .nth(1)
        .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
        .filter(|digits| !digits.is_empty())
        .expect("建房间的响应里应有 id")
        .to_string();

    let started = std::time::Instant::now();
    let avatar = request(
        port,
        "GET",
        &format!("/v1/streamers/{id}/avatar"),
        &[],
        None,
    )
    .await
    .expect("头像请求要有响应");
    let elapsed = started.elapsed();
    assert_eq!(avatar.status, 404, "缓存未命中的免令牌头像必须 404");
    assert!(
        elapsed < Duration::from_secs(3),
        "免令牌头像不该等待出站下载，实际耗时 {elapsed:?}"
    );
    assert!(
        !avatar.body.starts_with(&[0x89, b'P', b'N', b'G']),
        "404 响应不应是图片数据"
    );

    // 带令牌的同一请求走另一条分支（允许出站），不该被令牌层拦成 401。
    let authorized_avatar = request(
        port,
        "GET",
        &format!("/v1/streamers/{id}/avatar"),
        &[("X-Desktop-Token", TOKEN)],
        None,
    )
    .await
    .expect("头像请求要有响应");
    assert_ne!(
        authorized_avatar.status, 401,
        "带令牌的头像请求不该被令牌层拒绝"
    );

    // ---- P-B1：换票白名单 ----
    let (status, _) = issue_ticket(port, "method=GET&path=%2Fv1%2Fstreamers", true).await;
    assert_eq!(status, 400, "/v1/streamers 不在白名单内，应 400");

    // Q-B1：单房间 SSE 也是 EventSource，必须能换到票（形状不对的变体仍拒绝）。
    let (status, _) = issue_ticket(
        port,
        "method=GET&path=%2Fv1%2Fstreamers%2F1%2Fdanmaku",
        true,
    )
    .await;
    assert_eq!(status, 200, "单房间 SSE 应能换到票");
    let (status, _) = issue_ticket(
        port,
        "method=GET&path=%2Fv1%2Fstreamers%2Fabc%2Fdanmaku",
        true,
    )
    .await;
    assert_eq!(status, 400, "非数字 id 的单房间 SSE 不该换票");

    let (status, ticket) = issue_ticket(
        port,
        "method=GET&path=%2Fv1%2Fdanmaku&query=ids%3D1%2C2",
        true,
    )
    .await;
    assert_eq!(status, 200, "白名单内的 /v1/danmaku 应换到票");
    assert!(!ticket.is_empty(), "换票响应的 ticket 不应为空");

    let (status, _) = issue_ticket(port, "method=GET&path=%2Fv1%2Fdanmaku", false).await;
    assert_eq!(status, 401, "没有桌面令牌不该换到票");

    // ---- P-B2：票据绑定查询串、一次性 ----
    // 错误查询：必须拒绝，并且这张票当场焚掉。
    let (_, bound) = issue_ticket(
        port,
        "method=GET&path=%2Fv1%2Fdanmaku&query=ids%3D1%2C2",
        true,
    )
    .await;
    let wrong = request(
        port,
        "GET",
        &format!("/v1/danmaku?ids=1,3&desktop_ticket={bound}"),
        &[],
        None,
    )
    .await
    .expect("消费要有响应");
    assert_eq!(wrong.status, 401, "查询串不匹配时票据必须被拒绝");

    let reused_after_failure = request(
        port,
        "GET",
        &format!("/v1/danmaku?ids=1,2&desktop_ticket={bound}"),
        &[],
        None,
    )
    .await
    .expect("消费要有响应");
    assert_eq!(
        reused_after_failure.status, 401,
        "错误查询的一经出示即焚，正确查询也不能再用"
    );

    // 成功消费：先通过令牌层（业务层没有弹幕时是 404），再原样重放必须 401。
    // 只有这条重放才证明「成功消费后不能复用」；上面那条只能证明失败尝试焚了票。
    let (_, fresh) = issue_ticket(
        port,
        "method=GET&path=%2Fv1%2Fdanmaku&query=ids%3D1%2C2",
        true,
    )
    .await;
    let accepted = request(
        port,
        "GET",
        &format!("/v1/danmaku?ids=1,2&desktop_ticket={fresh}"),
        &[],
        None,
    )
    .await
    .expect("消费要有响应");
    assert_eq!(
        accepted.status,
        404,
        "有效票据应通过令牌层，落到「没有可用弹幕」的业务结果，实际 {}：{}",
        accepted.status,
        accepted.text()
    );

    let replayed = request(
        port,
        "GET",
        &format!("/v1/danmaku?ids=1,2&desktop_ticket={fresh}"),
        &[],
        None,
    )
    .await
    .expect("重放要有响应");
    assert_eq!(replayed.status, 401, "成功消费过的票据不能再复用");

    let _ = stop.send(());
}
