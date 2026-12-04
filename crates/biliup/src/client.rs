use crate::{ReqwestClientBuilderExt, retry, retry_with_config};
use rand::Rng;
use reqwest::header::HeaderMap;
use reqwest::{Response, header};
use reqwest_cookie_store::CookieStoreMutex;
use reqwest_middleware::{ClientBuilder, ClientWithMiddleware};
use reqwest_retry::RetryTransientMiddleware;
use reqwest_retry::policies::ExponentialBackoff;
use std::sync::Arc;
use std::time::Duration;

/// 首连超时：只限制「拿到响应头」，不限制响应体。
///
/// FLV 是长连接，不能给请求设包含响应体的总超时（reqwest 的 `RequestBuilder::timeout`
/// 是 `TotalTimeoutBody`，到点会连同 body 一起判超时），否则录制会在 60 秒处被掐断。
pub const FIRST_CONNECT_TIMEOUT: Duration = Duration::from_secs(60);

/// [`StatelessClient::retryable_with_header_timeout`] 的失败：要么在时限内没拿到响应头，
/// 要么请求本身失败（沿用 reqwest 的错误，调用方仍可看状态码）。
#[derive(Debug)]
pub enum FirstConnectError {
    /// 时限内没有收到响应头。
    Timeout(Duration),
    /// 建连 / 请求错误（含非 2xx 状态）。
    Request(reqwest::Error),
}

impl std::fmt::Display for FirstConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout(timeout) => {
                write!(f, "连接超时：{} 秒内没有收到响应头", timeout.as_secs_f32())
            }
            Self::Request(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for FirstConnectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Timeout(_) => None,
            Self::Request(error) => Some(error),
        }
    }
}

#[derive(Debug, Clone)]
pub struct StatelessClient {
    pub client: reqwest::Client,
    pub client_with_middleware: ClientWithMiddleware,
    pub headers: HeaderMap,
}

impl StatelessClient {
    pub fn new(headers: HeaderMap, proxy: Option<&str>) -> Self {
        let client = build_client(
            headers,
            proxy,
            None,
            "Mozilla/5.0 (X11; Linux x86_64; rv:60.1) Gecko/20100101 Firefox/60.1",
        );
        let retry_policy = ExponentialBackoff::builder().build_with_max_retries(5);
        let client_with_middleware = ClientBuilder::new(client.clone())
            // Retry failed requests.
            .with(RetryTransientMiddleware::new_with_policy(retry_policy))
            .build();
        Self {
            client,
            client_with_middleware,
            headers: HeaderMap::new(),
        }
    }

    pub async fn retryable(&self, url: &str) -> reqwest::Result<Response> {
        let resp = retry(|| {
            self.client
                .get(url)
                .headers(self.headers.clone())
                // .header(ACCEPT, "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
                // .header(ACCEPT_ENCODING, "gzip, deflate")
                // .header(ACCEPT_LANGUAGE, "zh-CN,zh;q=0.8,en-US;q=0.5,en;q=0.3")
                // .header(USER_AGENT, "Mozilla/5.0 (X11; Linux x86_64; rv:38.0) Gecko/20100101 Firefox/38.0 Iceweasel/38.2.1")
                // .headers(headers.clone())
                .send()
        })
        .await?;
        resp.error_for_status_ref()?;
        Ok(resp)
    }

    /// 首连：只给「拿到响应头」设时限，响应体（FLV 长连接）不受这个时限约束。
    ///
    /// 不能用 [`Self::retryable_with_timeout`] 做首连：reqwest 的请求级 `timeout` 是
    /// 包含响应体的总超时（`TotalTimeoutBody`），长连接会在时限处被掐断。
    /// 这里 `tokio::time::timeout` 在 `send()` 返回 `Response` 后即被丢弃，body 继续读。
    pub async fn retryable_with_header_timeout(
        &self,
        url: &str,
        timeout: Duration,
    ) -> Result<Response, FirstConnectError> {
        match tokio::time::timeout(timeout, self.retryable(url)).await {
            Ok(result) => result.map_err(FirstConnectError::Request),
            Err(_) => Err(FirstConnectError::Timeout(timeout)),
        }
    }

    /// 带总超时的请求。播放列表 / 分片这类「整包读回来」的请求用它；
    /// 不能给整个 client 设 `timeout`：FLV 是长连接，会被一并掐断。
    pub async fn retryable_with_timeout(
        &self,
        url: &str,
        timeout: Duration,
    ) -> reqwest::Result<Response> {
        self.retryable_with_timeout_and_retries(url, timeout, 3)
            .await
    }

    /// 同 [`Self::retryable_with_timeout`]，但重试次数可配。
    ///
    /// 播放列表刷新这类高频请求用较少的重试次数（如 1 次）：默认 3 次重试时，
    /// 一次 `fetch` 最坏要 `60s 超时 × 4 次尝试 + 退避`≈ 4 分钟才把错误交回上层，
    /// 期间录制循环卡在同一次请求上、零产出也不触发上层重试（M2）。
    pub async fn retryable_with_timeout_and_retries(
        &self,
        url: &str,
        timeout: Duration,
        max_retries: usize,
    ) -> reqwest::Result<Response> {
        let resp = retry_with_config(
            || {
                self.client
                    .get(url)
                    .headers(self.headers.clone())
                    .timeout(timeout)
                    .send()
            },
            max_retries,
            None::<fn(&reqwest::Error) -> bool>,
        )
        .await?;
        resp.error_for_status_ref()?;
        Ok(resp)
    }
}

/// 构造 HTTP client。代理地址非法时 reqwest 会拒绝构造；
/// 以前这里是 `.unwrap()`（`proxy_builder` 里也是），用户填错代理就直接 panic。
/// 现在退回直连并记错误日志，至少还能继续用并看到原因。
fn build_client(
    headers: HeaderMap,
    proxy: Option<&str>,
    cookie_store: Option<Arc<CookieStoreMutex>>,
    user_agent: &str,
) -> reqwest::Client {
    let build = |proxy: Option<&str>| {
        let mut builder = reqwest::Client::proxy_builder(proxy)
            .user_agent(user_agent)
            .default_headers(headers.clone())
            .connect_timeout(Duration::from_secs(60));
        if let Some(store) = &cookie_store {
            builder = builder.cookie_provider(Arc::clone(store));
        }
        builder.build()
    };
    match build(proxy) {
        Ok(client) => client,
        Err(error) => {
            tracing::error!(%error, "HTTP 客户端构造失败（代理地址可能非法），本次改为直连");
            build(None).unwrap_or_else(|error| {
                tracing::error!(%error, "直连客户端也构造失败，使用 reqwest 默认配置");
                reqwest::Client::new()
            })
        }
    }
}

#[derive(Debug)]
pub struct StatefulClient {
    pub client: reqwest::Client,
    pub cookie_store: Arc<CookieStoreMutex>,
    pub buvid: String,
}

impl StatefulClient {
    pub fn new(headers: HeaderMap, proxy: Option<&str>) -> Self {
        let cookie_store = reqwest_cookie_store::CookieStore::default();
        let cookie_store = CookieStoreMutex::new(cookie_store);
        let cookie_store = Arc::new(cookie_store);
        StatefulClient {
            client: build_client(
                headers,
                proxy,
                Some(Arc::clone(&cookie_store)),
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/63.0.3239.108",
            ),
            cookie_store,
            buvid: generate_buvid(),
        }
    }
}

impl Default for StatelessClient {
    fn default() -> Self {
        Self::new(header::HeaderMap::new(), None)
    }
}

// ref: https://github.com/SocialSisterYi/bilibili-API-collect
fn generate_buvid() -> String {
    let mut rng = rand::thread_rng();

    let dummy_md5 = (0..32).map(|_| rng.gen_range(0..0xf)).collect::<Vec<u8>>();
    let prefix = [2, 12, 22].map(|i| dummy_md5[i]);

    let hash_string = [prefix.as_slice(), dummy_md5.as_slice()]
        .map(|array| {
            array
                .iter()
                .map(|n| format!("{n:X}"))
                .collect::<Vec<_>>()
                .join("")
        })
        .join("");

    format!("Y{hash_string}")
}

#[cfg(test)]
mod tests {
    use super::{FirstConnectError, StatelessClient};
    use std::time::Duration;

    /// 首连挂死（接受 TCP 连接、永远不发响应头）时，首连必须在时限内返回超时，
    /// 而不是像无超时的 `retryable()` 那样无限期等下去（I1）。
    ///
    /// 本地只接受连接、不写任何字节的 TCP 服务，模拟对端黑洞。
    #[tokio::test]
    async fn a_hung_first_connection_errors_within_the_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((socket, _)) => {
                        // 拿住连接，永远不发响应头。
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        drop(socket);
                    }
                    Err(_) => break,
                }
            }
        });
        let client = StatelessClient::default();
        let url = format!("http://{addr}/");
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            client.retryable_with_header_timeout(&url, Duration::from_millis(200)),
        )
        .await;
        assert!(result.is_ok(), "请求本身应当在 10 秒内返回");
        assert!(
            matches!(result.unwrap(), Err(FirstConnectError::Timeout(_))),
            "挂死的首连应当报首连超时"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "200ms 首连超时不该拖几秒：{:?}",
            started.elapsed()
        );
    }

    /// 首连超时只包住「拿到响应头」：服务端立刻回头、之后每 200ms 才发一个字节，
    /// 总时长约 2 秒远超 1 秒首连超时，body 仍必须能完整读出来（I1）。
    ///
    /// 这条测试锁住不能用 `RequestBuilder::timeout`（包含 body 的总超时）做首连。
    #[tokio::test]
    async fn a_header_timeout_does_not_cut_the_response_body() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            use std::io::Write as _;
            let Ok((mut socket, _)) = listener.accept() else {
                return;
            };
            // 必须先读完请求再回响应。请求还在写的时候抢发响应，hyper 客户端会
            // 以 UnexpectedMessage 报错（不是超时），这条测试就变成随调度变化的随机红。
            // 用裸 reqwest::Client 同样复现，可见与服务端实现无关，纯粹是会话顺序错了。
            use std::io::Read as _;
            let mut request = Vec::new();
            let mut buf = [0u8; 512];
            loop {
                match std::io::Read::read(&mut socket, &mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        request.extend_from_slice(&buf[..n]);
                        if request.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            if socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n")
                .is_err()
            {
                return;
            }
            for _ in 0..10 {
                std::thread::sleep(Duration::from_millis(200));
                if socket.write_all(b"x").is_err() {
                    return;
                }
            }
            // 明确发 FIN，别让 drop 时的 RST 把最后几个字节冲掉。
            let _ = socket.shutdown(std::net::Shutdown::Write);
            std::thread::sleep(Duration::from_millis(50));
        });
        let client = StatelessClient::default();
        let url = format!("http://{addr}/");
        let response = client
            .retryable_with_header_timeout(&url, Duration::from_secs(1))
            .await
            .expect("响应头应当立刻返回");
        let body = tokio::time::timeout(Duration::from_secs(5), response.bytes())
            .await
            .expect("读取 body 不应挂死")
            .expect("首连超时不应该作用于响应体");
        assert_eq!(&body[..], b"xxxxxxxxxx");
    }
}
