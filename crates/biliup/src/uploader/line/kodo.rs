use crate::error::{Kind, Result};
use base64::{engine::general_purpose, Engine as _};
use futures::{Stream, StreamExt, TryStreamExt};
use reqwest::header::{HeaderMap, HeaderName, CONTENT_LENGTH};
use reqwest::{header, Body};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::str::FromStr;

use crate::client::StatelessClient;
use crate::retry;
use crate::uploader::bilibili::Video;

pub struct Kodo {
    client: StatelessClient,
    bucket: Bucket,
    url: String,
}

impl Kodo {
    pub async fn from(client: StatelessClient, bucket: Bucket) -> Result<Self> {
        let url = format!("https:{}/mkblk", bucket.endpoint); // 视频上传路径
        Ok(Kodo {
            client,
            bucket,
            url,
        })
    }

    pub async fn upload_stream<F, B>(
        self,
        // file: std::fs::File,
        stream: F,
        total_size: u64,
        limit: usize,
        // mut process: impl FnMut(usize) -> bool,
    ) -> Result<Video>
    where
        F: Stream<Item = Result<(B, usize)>>,
        B: Into<Body> + Clone,
    {
        // let total_size = file.metadata()?.len();
        let _chunk_size = 4194304;
        let mut parts = Vec::new();
        // let parts_cell = &RefCell::new(parts);
        let client = &self.client.client;
        let url = &self.url;
        let uptoken = &format!("UpToken {}", &self.bucket.uptoken);
        // let stream = read_chunk(file, chunk_size, process)
        let stream = stream
            // let mut chunks = read_chunk(file, chunk_size)
            .enumerate()
            .map(|(i, chunk)| async move {
                let (chunk, len) = chunk?;
                // let len = chunk.len();
                // println!("{}", len);
                let ctx: serde_json::Value = retry(|| async {
                    let url = format!("{url}/{len}");
                    let response = client
                        .post(url)
                        .header(CONTENT_LENGTH, len)
                        .header("Authorization", header::HeaderValue::try_from(uptoken)?)
                        .body(chunk.clone())
                        .send()
                        .await?;
                    response.error_for_status_ref()?;
                    let res = response.json().await?;
                    Ok::<_, Kind>(res)
                })
                .await?;

                Ok::<_, Kind>((
                    Ctx {
                        index: i,
                        ctx: ctx["ctx"].as_str().unwrap_or_default().into(),
                    },
                    len,
                ))
            })
            // limit=0 时 buffer_unordered 永不拉取分块，上传无声挂死；按 1 处理
            .buffer_unordered(limit.max(1));
        tokio::pin!(stream);
        while let Some((part, _size)) = stream.try_next().await? {
            parts.push(part);
        }
        parts.sort_by_key(|x| x.index);
        let key = general_purpose::URL_SAFE_NO_PAD.encode(self.bucket.key);
        self.client
            .client_with_middleware
            .post(format!(
                "https:{}/mkfile/{total_size}/key/{key}",
                self.bucket.endpoint,
            ))
            .header("Authorization", header::HeaderValue::try_from(uptoken)?)
            .body(
                parts
                    .iter()
                    .map(|x| &x.ctx[..])
                    .collect::<Vec<_>>()
                    .join(","),
            )
            .send()
            .await?
            .error_for_status_ref()?;
        let mut headers = HeaderMap::new();
        for (key, value) in self.bucket.fetch_headers {
            headers.insert(HeaderName::from_str(&key)?, value.parse()?);
        }
        // reqwest::header::HeaderName::
        let result: serde_json::Value = self
            .client
            .client_with_middleware
            .post(format!("https:{}", self.bucket.fetch_url))
            .headers(headers)
            .send()
            .await?
            .json()
            .await?;
        Ok(match result.get("OK") {
            Some(x) if x.as_i64().ok_or("kodo fetch err")? != 1 => {
                return Err(Kind::Custom(result.to_string()));
            }
            _ => {
                let filename = Path::new(&self.bucket.bili_filename)
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .ok_or_else(|| Kind::Custom("KODO 文件名不是有效的 UTF-8".into()))?;
                // B站限制分P视频标题不能超过80字符，需要截断filename字段
                let truncated_filename = if filename.chars().count() >= 80 {
                    Video::truncate_title(filename, 80)
                } else {
                    filename.to_string()
                };

                Video {
                    title: None,
                    filename: truncated_filename,
                    desc: "".into(),
                    cid: None,
                }
            }
        })
    }
}

#[derive(Serialize, Deserialize, Debug)]
struct Ctx {
    index: usize,
    ctx: String,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Bucket {
    bili_filename: String,
    fetch_url: String,
    endpoint: String,
    uptoken: String,
    key: String,
    fetch_headers: HashMap<String, String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_kodo() -> Kodo {
        Kodo {
            client: StatelessClient::default(),
            bucket: Bucket {
                bili_filename: "video.mp4".into(),
                fetch_url: String::new(),
                endpoint: String::new(),
                uptoken: String::new(),
                key: String::new(),
                fetch_headers: HashMap::new(),
            },
            url: String::new(),
        }
    }

    /// BUG-56：limit=0 时 buffer_unordered 永不拉取分块，有分块时上传无声挂死；
    /// 必须按 1 处理。错误分块流在修复后快速返回 Err，缺陷版会卡到超时。
    #[tokio::test]
    async fn zero_upload_limit_does_not_stall_a_nonempty_stream() {
        let kodo = test_kodo();
        let stream = futures::stream::iter(vec![Err::<(Vec<u8>, usize), _>(Kind::Custom(
            "boom".into(),
        ))]);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            kodo.upload_stream(stream, 0, 0),
        )
        .await;
        assert!(result.is_ok(), "limit=0 不应挂死，应快速返回错误");
        assert!(result.unwrap().is_err(), "报错分块应让上传返回错误");
    }
}
