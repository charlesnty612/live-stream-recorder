use super::{
    DownloaderHint, LiveError, LivePlugin, LiveRequest, LiveResult, LiveStatus, LiveStream,
    RuntimeOptions, YtDlpBackend, YtDlpOptions, is_http_url, media_ext_from_url, url_operand,
};
use crate::tools;
use async_trait::async_trait;
use chrono::Utc;
use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::process::Stdio;
use std::time::Duration;

pub struct General {
    re: Regex,
}

impl Default for General {
    fn default() -> Self {
        Self::new()
    }
}

impl General {
    pub fn new() -> Self {
        Self {
            re: Regex::new(r"https?://").unwrap(),
        }
    }
}

#[async_trait]
impl LivePlugin for General {
    fn name(&self) -> &'static str {
        "General"
    }

    fn matches(&self, url: &str) -> bool {
        self.re.is_match(url)
    }

    async fn check_stream(&self, request: LiveRequest) -> LiveResult<LiveStatus> {
        GeneralLive::new(request).check_stream().await
    }
}

struct GeneralLive {
    url: String,
    name: String,
}

#[derive(Clone)]
struct GeneralSelection {
    webpage_url: String,
    download_url: Option<String>,
    title: String,
    thumbnail: String,
    raw_stream_url: String,
    suffix: String,
    is_live: bool,
    use_stream_url: bool,
}

/// 探测类外部命令的单次超时：yt-dlp/streamlink 挂住时不能拖死监控循环。
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// 统一执行探测子进程：kill_on_drop(true) 让超时后 output() future 被 drop 时
/// 子进程一并被 kill（不留孤儿），超时上限防止探测永久挂死。
async fn run_probe(
    command: &mut tokio::process::Command,
    limit: Duration,
) -> std::io::Result<std::process::Output> {
    command.kill_on_drop(true);
    match tokio::time::timeout(limit, command.output()).await {
        Ok(result) => result,
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "探测子进程超时",
        )),
    }
}

impl GeneralLive {
    fn new(request: LiveRequest) -> Self {
        Self {
            url: request.url,
            name: request.name,
        }
    }

    async fn check_stream(&self) -> LiveResult<LiveStatus> {
        let info = self.extract_info(&self.url).await?;
        let selection = if let Some(info) = info
            && let Some(entry) = self.select_entry(&info)
        {
            let entry = self.resolve_entry(entry).await?;
            self.selection(&entry)
        } else if let Some(raw_stream_url) = self.streamlink_url().await {
            GeneralSelection {
                webpage_url: self.url.clone(),
                download_url: Some(self.url.clone()),
                title: self.name.clone(),
                thumbnail: String::new(),
                suffix: media_ext_from_url(&raw_stream_url).unwrap_or_else(|| "flv".to_string()),
                raw_stream_url,
                is_live: true,
                use_stream_url: true,
            }
        } else {
            return Ok(LiveStatus::Offline);
        };

        Ok(LiveStatus::Live {
            stream: Box::new(LiveStream {
                name: self.name.clone(),
                url: self.url.clone(),
                title: selection.title.clone(),
                date: Utc::now(),
                live_cover_url: selection.thumbnail.clone(),
                avatar_url: None,
                raw_stream_url: selection.raw_stream_url.clone(),
                platform: "general".to_string(),
                stream_headers: HashMap::new(),
                suffix: selection.suffix.clone(),
                danmaku: None,
                downloader_hint: if selection.use_stream_url {
                    DownloaderHint::StreamGears
                } else {
                    DownloaderHint::YtDlp
                },
                runtime_options: Some(RuntimeOptions::YtDlp(YtDlpOptions {
                    webpage_url: selection.webpage_url,
                    download_url: selection.download_url,
                    backend: YtDlpBackend::YtDlp,
                    is_live: selection.is_live,
                    use_live_cover: false,
                    cover_url: (!selection.thumbnail.is_empty()).then_some(selection.thumbnail),
                    cookies_file: None,
                    prefer_vcodec: None,
                    prefer_acodec: None,
                    max_filesize: None,
                    max_height: None,
                    download_archive: None,
                    extra_ytdlp_args: Vec::new(),
                })),
            }),
        })
    }

    async fn extract_info(&self, url: &str) -> LiveResult<Option<Value>> {
        let mut command = tools::command("yt-dlp");
        command
            .stdin(Stdio::null())
            .arg("--dump-single-json")
            .arg("--skip-download")
            .arg("--ignore-errors")
            .arg("--extractor-retries")
            .arg("0")
            .arg("--no-warnings")
            .args(url_operand(url));
        let output = run_probe(&mut command, PROBE_TIMEOUT)
            .await
            .map_err(|err| {
                LiveError::custom(format!("运行 yt-dlp 失败，请确认已安装并在 PATH 中: {err}"))
            })?;

        if !output.status.success() {
            return Ok(None);
        }

        parse_ytdlp_stdout(&output.stdout)
    }

    async fn streamlink_url(&self) -> Option<String> {
        let mut command = tools::command("streamlink");
        command
            .stdin(Stdio::null())
            .arg("--stream-url")
            .args(url_operand(&self.url))
            .arg("best");
        let output = run_probe(&mut command, PROBE_TIMEOUT).await.ok()?;

        if !output.status.success() {
            return None;
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        stdout
            .lines()
            .next()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_string)
    }

    fn select_entry<'a>(&self, value: &'a Value) -> Option<&'a Value> {
        let object = value.as_object()?;
        if self.entry_allowed(value) {
            return Some(value);
        }

        object
            .get("entries")
            .and_then(Value::as_array)
            .and_then(|entries| entries.iter().find_map(|entry| self.select_entry(entry)))
    }

    fn entry_allowed(&self, entry: &Value) -> bool {
        if entry.get("live_status").and_then(Value::as_str) == Some("is_upcoming") {
            return false;
        }
        if entry.get("_type").and_then(Value::as_str) == Some("playlist") {
            return false;
        }

        string_field(entry, &["webpage_url", "original_url", "url"]).is_some()
            || entry.get("formats").and_then(Value::as_array).is_some()
    }

    async fn resolve_entry(&self, entry: &Value) -> LiveResult<Value> {
        if entry.get("_type").and_then(Value::as_str) != Some("url") {
            return Ok(entry.clone());
        }

        let Some(url) = string_field(entry, &["webpage_url", "url"]).filter(|url| is_http_url(url))
        else {
            return Ok(entry.clone());
        };

        Ok(self
            .extract_info(&url)
            .await?
            .unwrap_or_else(|| entry.clone()))
    }

    fn selection(&self, entry: &Value) -> GeneralSelection {
        let webpage_url = string_field(entry, &["webpage_url", "original_url", "url"])
            .unwrap_or_else(|| self.url.clone());
        let title =
            string_field(entry, &["fulltitle", "title"]).unwrap_or_else(|| self.name.clone());
        let thumbnail = string_field(entry, &["thumbnail"]).unwrap_or_default();
        let is_live = entry.get("live_status").and_then(Value::as_str) == Some("is_live");
        let stream_url = is_live.then(|| self.stream_url(entry)).flatten();
        let use_stream_url = stream_url.is_some();
        let raw_stream_url = stream_url.unwrap_or_else(|| webpage_url.clone());
        let suffix = if use_stream_url {
            media_ext_from_url(&raw_stream_url).unwrap_or_else(|| "flv".to_string())
        } else {
            "mp4".to_string()
        };

        GeneralSelection {
            webpage_url: webpage_url.clone(),
            download_url: Some(webpage_url),
            title,
            thumbnail,
            raw_stream_url,
            suffix,
            is_live,
            use_stream_url,
        }
    }

    fn stream_url(&self, entry: &Value) -> Option<String> {
        if let Some(manifest_url) = entry.get("manifest_url").and_then(Value::as_str)
            && !manifest_url.is_empty()
        {
            return Some(manifest_url.to_string());
        }

        entry
            .get("formats")
            .and_then(Value::as_array)
            .and_then(|formats| {
                formats.iter().rev().find_map(|format| {
                    let protocol = format.get("protocol").and_then(Value::as_str).unwrap_or("");
                    if !protocol.contains("m3u8") {
                        return None;
                    }
                    format
                        .get("url")
                        .and_then(Value::as_str)
                        .filter(|url| !url.is_empty())
                        .map(str::to_string)
                })
            })
    }
}

fn parse_ytdlp_stdout(stdout: &[u8]) -> LiveResult<Option<Value>> {
    let stdout = String::from_utf8_lossy(stdout);
    let stdout = stdout.trim();
    if stdout.is_empty() || stdout == "null" {
        return Ok(None);
    }
    serde_json::from_str(stdout)
        .map(Some)
        .map_err(|err| LiveError::custom(format!("解析通用下载信息失败: {err}")))
}

fn string_field(entry: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        entry
            .get(*key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// BUG-57：挂死的探测命令必须被超时掐断，且 run_probe 会设置
    /// kill_on_drop(true)，超时后子进程随 future drop 一起被回收。
    #[tokio::test]
    async fn a_hung_probe_is_cut_off_and_child_reaped() {
        #[cfg(windows)]
        let mut command = {
            let mut c = tokio::process::Command::new("cmd");
            c.args(["/C", "ping", "-n", "60", "127.0.0.1"]);
            c
        };
        #[cfg(not(windows))]
        let mut command = {
            let mut c = tokio::process::Command::new("sleep");
            c.arg("60");
            c
        };
        let started = std::time::Instant::now();
        let result = run_probe(&mut command, Duration::from_millis(200)).await;
        assert!(result.is_err(), "挂死的探测命令应在超时后返回错误");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "超时掐断应在 10 秒内完成，实际 {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn matches_http_urls() {
        let plugin = General::new();

        assert!(plugin.matches("https://example.com/live"));
        assert!(plugin.matches("http://example.com/video"));
        assert!(!plugin.matches("rtmp://example.com/live"));
    }
}
