use crate::server::common::construct_headers;
use crate::server::core::downloader::{DownloadConfig, DownloadStatus, SegmentEvent, SegmentInfo};
use crate::server::errors::{AppError, AppResult};
use biliup::client::{FIRST_CONNECT_TIMEOUT, FirstConnectError, StatelessClient};
use biliup::downloader::flv_parser::header;
use biliup::downloader::httpflv::Connection;
use biliup::downloader::live::strip_ws_expire_override;
use biliup::downloader::preview::PreviewFormat;
use biliup::downloader::util::{LifecycleFile, Segmentable};
use biliup::downloader::{hls, httpflv};
use error_stack::{ResultExt, bail};
use nom::Err;
use reqwest::{Response, StatusCode};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

/// Stream-gears下载器实现
/// 使用stream-gears库进行直播流下载
pub struct StreamGears {
    /// 代理设置（可选）
    proxy: Option<String>,

    token: RwLock<CancellationToken>,
}

impl StreamGears {
    /// 创建新的Stream-gears下载器实例
    ///
    /// # 参数
    /// * `url` - 流URL
    /// * `header_map` - HTTP请求头
    /// * `file_name` - 输出文件名
    /// * `segment` - 分段配置
    /// * `proxy` - 代理设置（可选）
    pub fn new(proxy: Option<String>) -> Self {
        Self {
            proxy,
            token: RwLock::new(CancellationToken::new()),
        }
    }

    async fn start_download<'a>(
        &self,
        callback: Box<dyn FnMut(SegmentEvent) + Send + Sync + 'a>,
        download_config: DownloadConfig,
    ) -> AppResult<DownloadStatus> {
        // 开段与关段两个钩子共用同一个回调
        let callback = Arc::new(Mutex::new(callback));
        let file_name = download_config.recorder.filename_template();
        let headers_in = construct_headers(&download_config.headers).map_err(AppError::Custom)?;
        let proxy = self.proxy.clone();
        let segment = Segmentable::new(
            // 快到录制时间范围结束时会被裁短，使录制停在窗口边界
            download_config.segment_time_limit(),
            download_config.file_size,
        );

        // 创建HTTP客户端
        let client = StatelessClient::new(headers_in, proxy.as_deref());
        // 获取可重试的响应（首连只限「拿到响应头」，不掐断后续 FLV 长连接）
        let (url, response) = match connect(&client, download_config.url.clone()).await {
            Ok(pair) => pair,
            Err(error) => bail!(AppError::Custom(format!("连接直播流失败：{error}"))),
        };
        // 创建连接
        let mut connection = Connection::new(response);
        // 读取帧头
        let bytes = connection
            .read_frame(9)
            .await
            .change_context(AppError::Unknown)?;
        // let mut i = 0;
        // let mut prev_file_path = None;
        // 创建分段回调钩子
        let start_hook = {
            let callback = callback.clone();
            move |s: &str| {
                (callback.lock().unwrap_or_else(|error| error.into_inner()))(SegmentEvent::Start {
                    next_file_path: PathBuf::from(s),
                });
            }
        };
        let hook = {
            let mut i = 0;
            move |s: &str| {
                let file_path = PathBuf::from(s);

                let event = SegmentInfo {
                    prev_file_path: file_path,
                    danmaku_file_path: None,
                    next_file_path: None,
                    segment_index: i,
                    duration_secs: None,
                    size_bytes: None,
                    ready: None,
                };
                (callback.lock().unwrap_or_else(|error| error.into_inner()))(
                    SegmentEvent::Segment(event),
                );

                i += 1;
            }
        };
        // 解析流头部，判断流类型
        match header(&bytes) {
            Ok((_i, header)) => {
                debug!("header: {header:#?}");
                info!("Downloading {}...", url);
                // FLV流下载
                let file = LifecycleFile::with_hook(&file_name, "flv", hook)
                    .with_start_hook(start_hook)
                    .with_counter(download_config.bytes_written.clone())
                    .with_index_tap(download_config.index_tap.clone());
                // 直播预览：写入端与这一次拉流同寿命，拉流结束即 drop
                let preview = download_config.preview.attach(PreviewFormat::Flv);
                // 必须把错误传上去：写盘失败 / CDN 出错不能伪装成「主播下播了」，
                // 否则 execute() 会把它当成有进展并 0 延迟重试（磁盘满时变成高速空转）。
                httpflv::download(connection, file, segment.clone(), Some(preview))
                    .await
                    .change_context(AppError::Unknown)?;
            }
            Err(Err::Incomplete(needed)) => {
                bail!(AppError::Custom(format!(
                    "FLV 头部不完整（还需要 {needed:?} 字节），本次拉流按失败处理"
                )))
            }
            Err(e) => {
                error!("{e}");
                // HLS 流下载：容器（TS / fMP4）由播放列表决定，扩展名与预览格式都在
                // `hls::download` 里按容器定；这里给的 "ts" 只是解析播放列表之前的默认值
                let file = LifecycleFile::with_hook(&file_name, "ts", hook)
                    .with_start_hook(start_hook)
                    .with_counter(download_config.bytes_written.clone())
                    .with_index_tap(download_config.index_tap.clone());
                hls::download(
                    &url,
                    &client,
                    file,
                    segment.clone(),
                    Some(&download_config.preview),
                )
                .await
                .change_context(AppError::Unknown)?;
            }
        }
        Ok(DownloadStatus::StreamEnded)
    }
}

/// 首连；斗鱼网宿直链追加的 `expire=0` 被 403 时，本次改用原直链再连一次。
/// 返回实际连上的直链。
///
/// 只给「拿到响应头」设时限（`FIRST_CONNECT_TIMEOUT`）：不能用请求级总超时，
/// 否则后续 FLV 长连接会在时限处被 reqwest 一并掐断（I1）。
async fn connect(
    client: &StatelessClient,
    url: String,
) -> Result<(String, Response), FirstConnectError> {
    match client
        .retryable_with_header_timeout(&url, FIRST_CONNECT_TIMEOUT)
        .await
    {
        Err(FirstConnectError::Request(e)) if e.status() == Some(StatusCode::FORBIDDEN) => {
            let Some(original) = strip_ws_expire_override(&url) else {
                return Err(FirstConnectError::Request(e));
            };
            warn!(
                "网宿拒绝了追加 expire=0 的直链（403），本次改用原直链，连接仍会按 expire 定时断开"
            );
            let original = original.to_string();
            let response = client
                .retryable_with_header_timeout(&original, FIRST_CONNECT_TIMEOUT)
                .await?;
            Ok((original, response))
        }
        result => result.map(|response| (url, response)),
    }
}

impl StreamGears {
    /// 开始下载流
    ///
    /// # 参数
    /// * `callback` - 分段完成时的回调函数
    pub(crate) async fn download<'a>(
        &self,
        callback: Box<dyn FnMut(SegmentEvent) + Send + Sync + 'a>,
        download_config: DownloadConfig,
    ) -> AppResult<DownloadStatus> {
        // 同一个下载器实例只服务一个 DownloadTask，停止是终态：这里不能替换 token。
        // 以前每次重试都换一个新 token，如果 stop() 恰好落在「重试循环检查完任务级
        // token」与「替换 token」之间，取消信号就发给了旧 token，新一次尝试会不受控地跑完。
        let token = self
            .token
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if token.is_cancelled() {
            bail!(AppError::Custom("StreamGears token cancelled".into()))
        }
        tokio::select! {
            _ = token.cancelled() => {
                bail!(AppError::Custom("StreamGears token cancelled".into()))
            }
            res = self.start_download(callback, download_config) => {res}
        }
    }

    /// 停止下载
    pub(crate) async fn stop(&self) -> AppResult<()> {
        // 发出取消信号；start_download 在 await 点上能观察到，同步写盘段要等这一小段结束。
        // 下载是否真正退出由 `DownloadTask::stop` 的 done_notify 兜底等待。
        self.token
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .cancel();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::extract::RawQuery;
    use axum::http::StatusCode as HttpStatus;
    use axum::routing::get;
    use reqwest::header::HeaderMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// 模拟网宿修掉重复参数的解析差异：带重复 expire 的一律 403，原直链 200
    async fn wangsu_rejecting_duplicate_expire() -> (String, Arc<AtomicUsize>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let app = Router::new().route(
            "/live/a.flv",
            get(move |RawQuery(query): RawQuery| {
                counter.fetch_add(1, Ordering::SeqCst);
                async move {
                    let expires = query
                        .unwrap_or_default()
                        .split('&')
                        .filter(|pair| pair.starts_with("expire="))
                        .count();
                    if expires > 1 {
                        (HttpStatus::FORBIDDEN, "Invalid Request")
                    } else {
                        (HttpStatus::OK, "FLV")
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/live/a.flv"), hits)
    }

    /// 不再追加 `expire=0`，所以 403 回退分支不会再被触发。
    /// 平台若因重复参数拒绝（本用例模拟），错误照实返回，只请求一次，不偷偷改用别的直链。
    #[tokio::test]
    async fn connect_does_not_fall_back_after_the_bypass_was_removed() {
        let (base, hits) = wangsu_rejecting_duplicate_expire().await;
        let original = format!("{base}?wsAuth=a&token=t&expire=300&fcdn=ws");
        let client = StatelessClient::new(HeaderMap::new(), None);

        let err = connect(&client, format!("{original}&expire=0"))
            .await
            .unwrap_err();

        match err {
            FirstConnectError::Request(error) => {
                assert_eq!(error.status(), Some(StatusCode::FORBIDDEN));
            }
            other => panic!("应当是带状态码的请求错误，实际：{other:?}"),
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1, "不得再发第二次请求");
    }

    #[tokio::test]
    async fn connect_does_not_retry_403_on_other_urls() {
        let (base, hits) = wangsu_rejecting_duplicate_expire().await;
        let client = StatelessClient::new(HeaderMap::new(), None);

        // 不是网宿直链：403 原样返回，不另发请求
        let err = connect(&client, format!("{base}?expire=300&fcdn=hw&expire=0"))
            .await
            .unwrap_err();

        match err {
            FirstConnectError::Request(error) => {
                assert_eq!(error.status(), Some(StatusCode::FORBIDDEN));
            }
            other => panic!("应当是带状态码的请求错误，实际：{other:?}"),
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    /// 只有 9 字节合法 FLV 头就断流：必须把错误传出来。
    ///
    /// 以前 stream-gears 的 FLV 分支吞掉一切错误、无条件报 `StreamEnded`，
    /// 磁盘满 / CDN 出错都被当成「主播下播了」，还会 0 延迟重试。
    #[tokio::test]
    async fn a_broken_flv_stream_surfaces_an_error_instead_of_stream_ended() {
        let app = Router::new().route(
            "/live/a.flv",
            get(|| async { (HttpStatus::OK, "FLV\x01\x01\x00\x00\x00\x09") }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let config = DownloadConfig {
            url: format!("http://{addr}/live/a.flv"),
            output_dir: dir.path().to_path_buf(),
            suffix: "flv".into(),
            ..Default::default()
        };

        let result = StreamGears::new(None)
            .download(Box::new(|_| {}), config)
            .await;
        assert!(
            result.is_err(),
            "坏 FLV 必须返回 Err，不能伪装成 StreamEnded：{result:?}"
        );
    }
}
