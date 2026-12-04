use biliup::client::StatelessClient;
use biliup::downloader::live::{LivePlugin, LiveStatus, builtin_plugins};
use biliup_cli::server::config::{Config, StreamerConfig};
use biliup_cli::server::core::live::{batch_check_request, live_request};
use biliup_cli::server::errors::{AppError, AppResult};
use biliup_cli::server::infrastructure::context::Worker;
use biliup_cli::server::infrastructure::models::live_streamer::LiveStreamer;
use clap::Parser;
use error_stack::{Report, bail};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::RwLock;
use std::time::Duration;

/// 单次检测调用的最长等待时间：探针是诊断工具，平台挂住时不能跟着卡死。
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);

/// 照抄 monitor 侧 `DownloadManager::matches` 的做法：单个插件的
/// `matches()` panic 只按「不匹配」处理，不能拖垮整个探针。
fn find_plugin<'a>(
    plugins: &'a [Arc<dyn LivePlugin + Send + Sync>],
    url: &str,
) -> Option<&'a Arc<dyn LivePlugin + Send + Sync>> {
    plugins.iter().find(|plugin| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| plugin.matches(url)))
            .unwrap_or_else(|_| {
                tracing::error!(
                    platform_name = plugin.name(),
                    url = url,
                    "插件 matches() panic，按不匹配处理"
                );
                false
            })
    })
}

#[derive(Parser)]
#[command(
    author,
    version,
    about = "Probe Rust download plugins with biliup 1.0.7 config files"
)]
struct Args {
    /// biliup 1.0.7 style config.toml/config.yaml
    #[arg(short, long, default_value = "config.toml")]
    config: PathBuf,
}

#[tokio::main]
async fn main() -> AppResult<()> {
    tracing_subscriber::fmt::init();

    let args = Args::parse();
    let config = Config::load(&args.config)?;
    if config.streamers.is_empty() {
        bail!(AppError::Custom(format!(
            "no streamers in {}",
            args.config.display()
        )));
    }

    let shared_config = Arc::new(RwLock::new(config.clone()));
    let plugins = builtin_plugins();

    let mut total = 0usize;
    let mut matched = 0usize;
    let mut live = 0usize;
    let mut offline = 0usize;
    let mut failed = 0usize;

    for (remark, streamer) in &config.streamers {
        for url in &streamer.url {
            total += 1;
            let Some(plugin) = find_plugin(&plugins, url) else {
                failed += 1;
                println!("[NO_MATCH] {remark} {url}");
                continue;
            };
            matched += 1;

            let worker = Worker::new(
                to_live_streamer(total as i64, remark, url, streamer)?,
                None,
                shared_config.clone(),
                StatelessClient::default(),
            );
            let request = live_request(&worker);

            match tokio::time::timeout(PROBE_TIMEOUT, plugin.check_stream(request)).await {
                Ok(Ok(LiveStatus::Live { stream })) => {
                    live += 1;
                    println!(
                        "[LIVE] plugin={} remark={} url={} title={} raw_url={} suffix={} headers={}",
                        plugin.name(),
                        remark,
                        url,
                        stream.title,
                        stream.raw_stream_url,
                        stream.suffix,
                        stream.stream_headers.len()
                    );
                }
                Ok(Ok(LiveStatus::Offline)) => {
                    offline += 1;
                    println!(
                        "[OFFLINE] plugin={} remark={} url={}",
                        plugin.name(),
                        remark,
                        url
                    );
                }
                Ok(Err(err)) => {
                    failed += 1;
                    println!(
                        "[ERROR] plugin={} remark={} url={} error={err:?}",
                        plugin.name(),
                        remark,
                        url
                    );
                }
                Err(_) => {
                    failed += 1;
                    println!(
                        "[TIMEOUT] plugin={} remark={} url={} check_stream 在 {} 秒内没有返回",
                        plugin.name(),
                        remark,
                        url,
                        PROBE_TIMEOUT.as_secs()
                    );
                }
            }
        }
    }

    println!(
        "summary: total={total} matched={matched} live={live} offline={offline} failed={failed}"
    );

    // 批量检测探针：对支持 batch_check 的平台（Twitch/Picarto）各发起一次批量请求，
    // 验证 monitor 侧走的批量通路可用。批量失败不计入 failed（可能因地域/风控），仅告警。
    let mut by_platform: HashMap<&'static str, Vec<String>> = HashMap::new();
    for (remark, streamer) in &config.streamers {
        for url in &streamer.url {
            if let Some(plugin) = find_plugin(&plugins, url)
                && plugin.supports_batch_check()
            {
                by_platform
                    .entry(plugin.name())
                    .or_default()
                    .push(url.to_string());
            }
            let _ = remark;
        }
    }
    for (platform_name, urls) in by_platform {
        let Some(plugin) = plugins.iter().find(|plugin| plugin.name() == platform_name) else {
            continue;
        };
        let worker = Worker::new(
            to_live_streamer(0, platform_name, &urls[0], &StreamerConfig::default())?,
            None,
            shared_config.clone(),
            StatelessClient::default(),
        );
        let request = batch_check_request(&worker, urls.clone());
        match tokio::time::timeout(PROBE_TIMEOUT, plugin.batch_check(request)).await {
            Ok(Ok(live_urls)) => println!(
                "[BATCH] plugin={platform_name} checked={} live={} live_urls={live_urls:?}",
                urls.len(),
                live_urls.len()
            ),
            Ok(Err(err)) => println!("[BATCH_WARN] plugin={platform_name} error={err:?}"),
            Err(_) => println!(
                "[BATCH_WARN] plugin={platform_name} batch_check 在 {} 秒内没有返回",
                PROBE_TIMEOUT.as_secs()
            ),
        }
    }

    if failed > 0 {
        return Err(Report::new(AppError::Custom(format!(
            "{failed} e2e probes failed"
        ))));
    }

    Ok(())
}

fn to_live_streamer(
    id: i64,
    remark: &str,
    url: &str,
    streamer: &StreamerConfig,
) -> AppResult<LiveStreamer> {
    // override_cfg 解析失败时直接报错退出：静默丢掉覆写配置会让探针跑在
    // 「没有覆写的房间」上，结果有误导性。
    let override_cfg = streamer
        .override_cfg
        .clone()
        .map(|cfg| {
            serde_json::from_value(serde_json::Value::Object(cfg.into_iter().collect())).map_err(
                |e| {
                    Report::new(AppError::Custom(format!(
                        "房间 {remark} 的 override_cfg 解析失败：{e}，请检查配置"
                    )))
                },
            )
        })
        .transpose()?;
    Ok(LiveStreamer {
        id,
        url: url.to_string(),
        remark: remark.to_string(),
        filename_prefix: streamer
            .filename_prefix
            .clone()
            .or_else(|| streamer.title.clone()),
        time_range: streamer.time_range.clone(),
        upload_streamers_id: None,
        format: streamer.format.clone(),
        override_cfg,
        preprocessor: streamer.preprocessor.clone(),
        segment_processor: streamer.segment_processor.clone(),
        downloaded_processor: streamer.downloaded_processor.clone(),
        postprocessor: streamer.postprocessor.clone(),
        opt_args: streamer
            .opt_args
            .as_ref()
            .map(|args| serde_json::Value::Array(args.iter().cloned().map(Into::into).collect())),
        excluded_keywords: streamer.excluded_keywords.as_ref().map(|keywords| {
            serde_json::Value::Array(keywords.iter().cloned().map(Into::into).collect())
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn override_cfg_parse_failure_is_an_error_not_a_silent_drop() {
        // file_size 是 ConfigPatch 的已知字段（数字）；给它一个字符串，
        // 解析必须失败，而不是静默丢掉整个覆写配置。
        let mut streamer = StreamerConfig::default();
        streamer.override_cfg = Some(
            [("file_size".to_string(), json!("not-a-number"))]
                .into_iter()
                .collect(),
        );
        let err =
            to_live_streamer(1, "demo", "https://example.invalid/live", &streamer).unwrap_err();
        assert!(
            err.to_string().contains("override_cfg"),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn override_cfg_without_overrides_stays_none() {
        let streamer = StreamerConfig::default();
        let live = to_live_streamer(1, "demo", "https://example.invalid/live", &streamer).unwrap();
        assert!(live.override_cfg.is_none());
        assert_eq!(live.url, "https://example.invalid/live");
        assert_eq!(live.remark, "demo");
    }
}
