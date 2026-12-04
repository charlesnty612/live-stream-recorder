//! 斗鱼网宿直链追加 `expire=0` 的拉流前探测。
//!
//! stream-gears 在自己的首连里处理 403（见 `stream_gears::connect`）；ffmpeg / mesio /
//! streamlink / 边录边传把直链交给外部进程或库，拿不到首连的状态码，所以在交出去之前
//! 先用同一组请求头探一次，确认网宿接受追加后的直链才用它，否则退回原直链。

use crate::server::common::construct_headers;
use biliup::downloader::live::strip_ws_expire_override;
use std::collections::HashMap;
use std::time::Duration;
use tracing::{info, warn};

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// 返回交给下载器的直链：不是追加过 `expire=0` 的网宿直链时原样返回、不发请求。
///
/// 探测必须用 HEAD：网宿的 token 一经 GET 成功就作废，同一直链再 GET 只回一个 GOP
/// 就断开；HEAD 照样校验签名（不通过即 403），却不消耗 token。只有 HEAD 返回 2xx
/// 才保留追加后的直链，403、其它状态码与网络错误一律退回原直链。
pub(crate) async fn resolve_ws_expire_override(
    url: String,
    headers: &HashMap<String, String>,
) -> String {
    let Some(original) = strip_ws_expire_override(&url) else {
        return url;
    };
    let original = original.to_string();
    let client = match construct_headers(headers).map(|headers| {
        reqwest::Client::builder()
            .default_headers(headers)
            .connect_timeout(PROBE_TIMEOUT)
            .timeout(PROBE_TIMEOUT)
            .build()
    }) {
        Ok(Ok(client)) => client,
        _ => return original,
    };
    match client.head(&url).send().await {
        Ok(response) if response.status().is_success() => {
            info!(status = %response.status(), "网宿接受追加 expire=0 的直链");
            url
        }
        Ok(response) => {
            warn!(
                status = %response.status(),
                "网宿拒绝了追加 expire=0 的直链，本次改用原直链，连接仍会按 expire 定时断开"
            );
            original
        }
        Err(e) => {
            warn!(error = %e, "探测追加 expire=0 的直链失败，本次改用原直链");
            original
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::extract::RawQuery;
    use axum::http::{HeaderMap, Method, StatusCode};
    use axum::routing::any;
    use std::sync::{Arc, Mutex};

    #[derive(Debug, PartialEq)]
    struct Hit {
        method: Method,
        user_agent: Option<String>,
    }

    struct Cdn {
        base: String,
        hits: Arc<Mutex<Vec<Hit>>>,
    }

    /// `reject_duplicate`：模拟网宿修掉重复参数的解析差异，带重复 expire 的一律 403
    async fn wangsu(reject_duplicate: bool, status_otherwise: StatusCode) -> Cdn {
        let hits = Arc::new(Mutex::new(Vec::new()));
        let seen = hits.clone();
        let app = Router::new().route(
            "/live/a.flv",
            any(
                move |method: Method, RawQuery(query): RawQuery, headers: HeaderMap| {
                    seen.lock().unwrap().push(Hit {
                        method,
                        user_agent: headers
                            .get("user-agent")
                            .map(|ua| ua.to_str().unwrap().to_string()),
                    });
                    async move {
                        let expires = query
                            .unwrap_or_default()
                            .split('&')
                            .filter(|pair| pair.starts_with("expire="))
                            .count();
                        if reject_duplicate && expires > 1 {
                            StatusCode::FORBIDDEN
                        } else {
                            status_otherwise
                        }
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Cdn {
            base: format!("http://{addr}/live/a.flv"),
            hits,
        }
    }

    fn headers() -> HashMap<String, String> {
        HashMap::from([("User-Agent".to_string(), "biliup-test".to_string())])
    }

    /// 追加 `expire=0` 的绕过已移除，因此本函数恒为「原样透传」：
    /// 既不改写平台下发的直链，也不再发 HEAD 探测。
    #[tokio::test]
    async fn platform_url_is_passed_through_without_probing() {
        let cdn = wangsu(false, StatusCode::OK).await;
        let signed = format!("{}?wsAuth=a&token=t&expire=300&fcdn=ws&expire=0", cdn.base);

        let url = resolve_ws_expire_override(signed.clone(), &headers()).await;

        assert_eq!(url, signed, "平台原始直链必须原样透传");
        assert!(
            cdn.hits.lock().unwrap().is_empty(),
            "不再发探测请求：绕过已移除，没有「待验证的追加参数」"
        );
    }

    /// 平台自己下发的 `expire=0`（网宿有时就这么给）也不允许被剥离或改写。
    #[tokio::test]
    async fn platform_provided_expire_zero_is_not_rewritten() {
        let cdn = wangsu(true, StatusCode::OK).await;
        let with_zero = format!("{}?wsAuth=a&expire=0", cdn.base);

        let url = resolve_ws_expire_override(with_zero.clone(), &headers()).await;

        assert_eq!(url, with_zero);
        assert!(cdn.hits.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn sends_nothing_for_urls_without_override() {
        let cdn = wangsu(true, StatusCode::OK).await;
        for url in [
            format!("{}?wsAuth=a&expire=300&fcdn=ws", cdn.base),
            format!("{}?wsAuth=a&expire=300&fcdn=hw&expire=0", cdn.base),
            "https://example.com/live.m3u8".to_string(),
        ] {
            assert_eq!(
                resolve_ws_expire_override(url.clone(), &headers()).await,
                url
            );
        }
        assert!(cdn.hits.lock().unwrap().is_empty());
    }
}
