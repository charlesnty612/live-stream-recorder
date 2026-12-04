use futures::Stream;
use rand::distributions::uniform::{UniformFloat, UniformSampler};
use std::future::Future;
use std::time::Duration;
use tokio::time::sleep;
use tracing::info;
pub mod client;
pub mod downloader;
pub mod error;
pub mod tools;
pub mod uploader;

pub use uploader::bilibili;
pub use uploader::credential;

pub async fn retry<F, Fut, O, E: std::fmt::Display>(f: F) -> Result<O, E>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<O, E>>,
{
    retry_with_config(f, 3, None::<fn(&E) -> bool>).await
}

pub async fn retry_with_config<F, Fut, O, E, P>(
    mut f: F,
    max_retries: usize,
    should_retry: Option<P>,
) -> Result<O, E>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<O, E>>,
    E: std::fmt::Display,
    P: Fn(&E) -> bool,
{
    let mut retries = max_retries;
    let mut wait = 1;
    let mut jittered_wait_for;
    loop {
        match f().await {
            Err(e) if retries > 0 => {
                // 如果提供了 should_retry 条件，检查是否应该重试
                if let Some(ref predicate) = should_retry
                    && !predicate(&e)
                {
                    break Err(e);
                }

                retries -= 1;
                let jitter_factor =
                    UniformFloat::<f64>::sample_single(0., 1., &mut rand::thread_rng());
                wait *= 2;

                jittered_wait_for = f64::min(jitter_factor + (wait as f64), 64.);
                info!(
                    "Retry attempt #{}. Sleeping {:?} before the next attempt. {e}",
                    max_retries - retries,
                    jittered_wait_for
                );
                sleep(Duration::from_secs_f64(jittered_wait_for)).await;
            }
            res => break res,
        }
    }
}

/// 校验代理地址（只做协议/语法校验，不发网络请求）。
///
/// 客户端内部遇到非法代理会退回直连并记日志——对用来换出口 IP 的用户，
/// 这等于悄悄暴露真实地址。所以配置/启动边界要先校验一次、直接拒绝。
///
/// 报错文案不回显原始 URL：代理 URL 里可能含账密（`http://user:password@host:port`），
/// 原样写进日志/错误就是凭证泄露（M21）。
pub fn validate_proxy(proxy: &str) -> Result<(), String> {
    reqwest::Proxy::all(proxy)
        .map(|_| ())
        .map_err(|_| format!("代理地址无效：{}", sanitize_proxy_url(proxy)))
}

/// 记日志 / 报错时用的代理 URL：只留 scheme://host:port，密码一律打码。
///
/// 能解析成 URL 时保留用户名、把密码换成 `***`；解析失败时不回显原文，
/// 只说明无法解析（原文本身可能就是含账密的非法输入）。
pub fn sanitize_proxy_url(proxy_url: &str) -> String {
    match url::Url::parse(proxy_url) {
        Ok(mut url) => {
            if url.password().is_some() {
                let _ = url.set_password(Some("***"));
            }
            url.to_string()
        }
        Err(_) => "(无法解析的代理地址)".to_string(),
    }
}

trait ReqwestClientBuilderExt {
    fn proxy_builder<U: reqwest::IntoUrl>(proxy: Option<U>) -> reqwest::ClientBuilder;
}

impl ReqwestClientBuilderExt for reqwest::Client {
    fn proxy_builder<U: reqwest::IntoUrl>(proxy: Option<U>) -> reqwest::ClientBuilder {
        match proxy {
            Some(proxy) => {
                let proxy_url = proxy.as_str().to_owned();
                // 代理地址来自用户配置：非法时退回直连，不在构造客户端时 panic。
                // 日志里只记脱敏后的地址：代理 URL 可能含账密，原样记录会泄露凭证（M21）。
                let proxy_for_log = sanitize_proxy_url(&proxy_url);
                match reqwest::Proxy::all(proxy) {
                    Ok(proxy) => {
                        tracing::debug!(proxy = %proxy_for_log, "使用代理");
                        Self::builder().proxy(proxy)
                    }
                    Err(error) => {
                        tracing::error!(%error, proxy = %proxy_for_log, "代理地址无效，本次改为直连");
                        Self::builder()
                    }
                }
            }
            None => Self::builder(),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::uploader::bilibili::Vid;
    use std::str::FromStr;
    use tracing::Level;
    use tracing_subscriber::FmtSubscriber;
    use url::Url;

    #[test]
    fn it_works() {
        assert_eq!(Ok(Vid::Aid(10)), Vid::from_str("10"));
        assert_eq!(Ok(Vid::Aid(971158452)), Vid::from_str("971158452"));
        assert_eq!(Ok(Vid::Aid(971158452)), Vid::from_str("av971158452"));
        assert_eq!(
            Ok(Vid::Bvid("BV1ip4y1x7Gi".into())),
            Vid::from_str("BV1ip4y1x7Gi")
        );
    }

    #[test]
    fn proxy_validation_accepts_urls_and_rejects_garbage() {
        assert!(super::validate_proxy("http://127.0.0.1:7890").is_ok());
        assert!(super::validate_proxy("socks5://127.0.0.1:1080").is_ok());
        assert!(super::validate_proxy("not a url").is_err());
        assert!(super::validate_proxy("http://").is_err());
    }

    #[test]
    fn proxy_url_with_credentials_is_redacted_in_logs_and_errors() {
        let redacted = super::sanitize_proxy_url("http://user:s3cret@127.0.0.1:7890");
        assert!(!redacted.contains("s3cret"), "{redacted}");
        assert!(redacted.contains("127.0.0.1:7890"), "{redacted}");
        assert!(redacted.contains("***"), "{redacted}");
        // 无账密的地址原样保留（只留 scheme://host:port 形态）
        assert_eq!(
            super::sanitize_proxy_url("http://127.0.0.1:7890"),
            "http://127.0.0.1:7890/"
        );
        // 非法代理的报错文案也不回显含账密的原文
        let err =
            super::validate_proxy("http://user:s3cret@not a host").expect_err("非法代理应当被拒绝");
        assert!(!err.contains("s3cret"), "{err}");
    }

    /// M2：重试次数可配——`max_retries = 1` 时一共只尝试 2 次（首试 + 1 次重试），
    /// 而不是默认的 4 次；高频的播放列表刷新用它，报错最多约 2 个总超时就交回上层。
    #[tokio::test]
    async fn retry_with_config_honors_a_smaller_max_retries() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let attempts = AtomicUsize::new(0);
        let result: Result<(), String> = super::retry_with_config(
            || {
                attempts.fetch_add(1, Ordering::SeqCst);
                async { Err("boom".to_string()) }
            },
            1,
            None::<fn(&String) -> bool>,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn try_clone_stream() {
        let subscriber = FmtSubscriber::builder()
            .with_max_level(Level::INFO)
            .finish();
        tracing::subscriber::set_global_default(subscriber)
            .expect("setting default subscriber failed");
        Url::parse("https://bilibili.com/").unwrap();
        let chunks: Vec<Result<_, ::std::io::Error>> = vec![Ok("hello"), Ok(" "), Ok("world")];
        let _stream = futures::stream::iter(chunks);
    }
}
