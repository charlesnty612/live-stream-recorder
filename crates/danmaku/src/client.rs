//! Core danmaku client implementation.
//!
//! The [`DanmakuRecorder`] manages WebSocket connections, heartbeats,
//! message processing, and XML output for recording live stream chat.

use std::fs;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use rand::Rng;
use rustls_platform_verifier::BuilderVerifierExt;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::time::interval;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{Connector, connect_async_tls_with_config};
use tracing::{debug, error, info, warn};

use crate::error::{DanmakuError, Result};
use crate::message::DanmakuEvent;
use crate::output::xml::{XmlWriter, XmlWriterConfig};
use crate::protocols::{
    ConnectionInfo, ConnectionTransport, DecodeResult, HeartbeatData, Platform, PlatformContext,
    RegistrationData, create_platform,
};

/// 捕获平台解码器的 panic，降级为解码错误：
/// 录制任务在 tokio::spawn 中运行，panic 会直接杀死任务且没有任何
/// 重启机制，一条畸形消息就会让弹幕录制静默永久停止。
fn decode_message_guarded(
    platform: &dyn Platform,
    data: &[u8],
    platform_name: &str,
) -> Result<DecodeResult> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        platform.decode_message(data)
    }))
    .unwrap_or_else(|_| {
        error!(
            "{}: decoder panicked on a {}-byte message, skipping it",
            platform_name,
            data.len()
        );
        Err(DanmakuError::Decode("decoder panicked".to_string()))
    })
}

/// Configuration for the danmaku recorder.
#[derive(Debug, Clone)]
pub struct RecorderConfig {
    /// The live stream URL.
    pub url: String,
    /// Output file path template.
    pub output_file: PathBuf,
    /// Platform-specific context.
    pub context: PlatformContext,
    /// Whether to save raw message data.
    pub save_raw: bool,
    /// Whether to save detailed info.
    pub save_detail: bool,
    /// Optional live tee: every decoded event is also `send` to this broadcast channel
    /// (best effort — no subscribers or a full ring just drops the copy). Used by the
    /// web UI's live preview to overlay danmaku; never affects the XML recording.
    pub live_tx: Option<broadcast::Sender<DanmakuEvent>>,
}

impl RecorderConfig {
    /// Create a new recorder config.
    pub fn new(url: impl Into<String>, output_file: impl AsRef<Path>) -> Self {
        Self {
            url: url.into(),
            output_file: output_file.as_ref().to_path_buf(),
            context: PlatformContext::new(),
            save_raw: false,
            save_detail: false,
            live_tx: None,
        }
    }

    /// Also broadcast every decoded event to `tx` (see [`RecorderConfig::live_tx`]).
    pub fn with_live_tx(mut self, tx: broadcast::Sender<DanmakuEvent>) -> Self {
        self.live_tx = Some(tx);
        self
    }

    /// Set the platform context.
    pub fn with_context(mut self, context: PlatformContext) -> Self {
        self.context = context;
        self
    }

    /// Enable raw data saving.
    pub fn with_raw(mut self, save_raw: bool) -> Self {
        self.save_raw = save_raw;
        self
    }

    /// Enable detailed info saving.
    pub fn with_detail(mut self, save_detail: bool) -> Self {
        self.save_detail = save_detail;
        self
    }
}

/// Commands that can be sent to the recorder.
#[derive(Debug)]
enum RecorderCommand {
    /// Save current file and optionally rename.
    Rolling {
        new_file_name: Option<PathBuf>,
        done: oneshot::Sender<Result<bool>>,
    },
    /// Stop recording.
    Stop,
}

/// Handle for controlling a running recorder.
///
/// M37: the handle also reports the spawned task's terminal state. `start()`
/// used to be fire-and-forget — if the recorder died at startup (e.g. the
/// output directory was not writable) the caller never found out and
/// `stop()` still returned `Ok`.
#[derive(Clone)]
pub struct RecorderHandle {
    cmd_tx: mpsc::Sender<RecorderCommand>,
    stop_tx: watch::Sender<bool>,
    /// Terminal state of the spawned task: `None` while it runs,
    /// `Some("")` if it stopped cleanly, `Some(message)` if it ended with
    /// an error. Shared with every clone of this handle.
    terminal: Arc<std::sync::Mutex<Option<String>>>,
}

impl RecorderHandle {
    /// Whether the recorder task has finished (cleanly or with an error).
    pub fn is_finished(&self) -> bool {
        self.terminal.lock().map(|g| g.is_some()).unwrap_or(false)
    }

    /// The error that ended the recorder task, if it ended with one.
    /// `None` means it is still running or stopped cleanly.
    pub fn finish_error(&self) -> Option<String> {
        self.terminal
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .filter(|message| !message.is_empty())
    }

    /// Stop the recorder.
    ///
    /// M37: if the task has already finished, this returns
    /// [`DanmakuError::RecorderFinished`] instead of a misleading `Ok` —
    /// the caller can tell a dead recorder from a live one.
    pub async fn stop(&self) -> Result<()> {
        if let Some(message) = self.terminal.lock().ok().and_then(|g| g.clone()) {
            return Err(if message.is_empty() {
                DanmakuError::RecorderFinished("task already finished".to_string())
            } else {
                DanmakuError::RecorderFinished(format!("task already finished: {message}"))
            });
        }
        let _ = self.stop_tx.send(true);
        let _ = self.cmd_tx.send(RecorderCommand::Stop).await;
        Ok(())
    }

    /// Save current recording and optionally rename the file.
    pub async fn rolling(&self, new_file_name: Option<PathBuf>) -> Result<bool> {
        let (done, rx) = oneshot::channel();
        self.cmd_tx
            .send(RecorderCommand::Rolling {
                new_file_name,
                done,
            })
            .await
            .map_err(|_| DanmakuError::ChannelSend)?;
        rx.await.map_err(|_| DanmakuError::ChannelSend)?
    }
}

/// Danmaku recorder that manages the recording lifecycle.
pub struct DanmakuRecorder {
    config: RecorderConfig,
    platform: Arc<dyn Platform>,
}

impl DanmakuRecorder {
    /// Create a new recorder for the given URL.
    pub fn new(config: RecorderConfig) -> Result<Self> {
        let platform = create_platform(&config.url)?;
        Ok(Self {
            config,
            platform: Arc::from(platform),
        })
    }

    /// Tee one decoded event to the live broadcast, if configured. `send` never waits:
    /// with no receivers the copy is dropped, with a full ring the oldest is overwritten.
    fn emit_live(&self, event: &DanmakuEvent) {
        if let Some(tx) = &self.config.live_tx {
            let _ = tx.send(event.clone());
        }
    }

    /// Start recording in a background task.
    ///
    /// Returns a handle that can be used to control the recorder. The
    /// handle also reports the task's terminal state (M37): poll
    /// [`RecorderHandle::is_finished`] / [`RecorderHandle::finish_error`]
    /// instead of assuming a spawned recorder is alive.
    pub fn start(self) -> RecorderHandle {
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (stop_tx, stop_rx) = watch::channel(false);
        let terminal = Arc::new(std::sync::Mutex::new(None));

        let handle = RecorderHandle {
            cmd_tx,
            stop_tx: stop_tx.clone(),
            terminal: terminal.clone(),
        };

        tokio::spawn(async move {
            let result = self.run(cmd_rx, stop_rx).await;
            let message = match &result {
                Ok(()) => String::new(),
                // A stop request ends the run with `Stopped`; that is a
                // clean finish, not an error worth reporting.
                Err(DanmakuError::Stopped) => String::new(),
                Err(e) => e.to_string(),
            };
            if let Ok(mut guard) = terminal.lock() {
                *guard = Some(message);
            }
            if let Err(e) = result {
                error!("Recorder error: {}", e);
            }
        });

        handle
    }

    /// Run the recorder loop.
    async fn run(
        self,
        mut cmd_rx: mpsc::Receiver<RecorderCommand>,
        mut stop_rx: watch::Receiver<bool>,
    ) -> Result<()> {
        let platform_name = self.platform.name();
        info!(
            "Starting danmaku recording for {} - {}",
            platform_name, self.config.url
        );

        let xml_config = XmlWriterConfig {
            save_raw: self.config.save_raw,
            save_detail: self.config.save_detail,
            save_interval: if self.config.save_raw { 300 } else { 10 },
        };

        // Create XML writer (I25/M38: never truncate an existing file;
        // pick the next free serialised name instead).
        let mut xml_writer = create_rolling_writer(&self.config.output_file, xml_config.clone())?;

        // Retain polling continuations across temporary connection failures.
        let mut polling_context = self.config.context.clone();
        // S2: consecutive poll failures are counted across reconnects; past
        // the threshold the stale continuation is dropped so the next
        // connection re-parses it from scratch.
        let mut consecutive_poll_failures = 0u32;
        // 跨重连持有的 WS 连续失败计数；连接成功后由 connect_and_run 清零。
        let mut consecutive_ws_failures = 0u32;
        loop {
            if stop_requested(&stop_rx) {
                break;
            }

            let result = if is_polling_url(&self.config.url) {
                self.poll_and_run(
                    &mut cmd_rx,
                    &mut stop_rx,
                    &mut xml_writer,
                    &xml_config,
                    &mut polling_context,
                    &mut consecutive_poll_failures,
                )
                .await
            } else {
                self.connect_and_run(
                    &mut cmd_rx,
                    &mut stop_rx,
                    &mut xml_writer,
                    &xml_config,
                    &mut consecutive_ws_failures,
                )
                .await
            };
            match result {
                Ok(()) | Err(DanmakuError::Stopped) => break,
                Err(e) => {
                    // 指数退避 + 抖动，避免固定 30s 之外的重连风暴。
                    consecutive_ws_failures = consecutive_ws_failures.saturating_add(1);
                    let delay = ws_reconnect_delay(consecutive_ws_failures);
                    if consecutive_ws_failures >= MAX_CONSECUTIVE_WS_FAILURES {
                        // 达到上限进入明确的封顶退避状态：error 级可见日志 + 计数钳制，
                        // 后续以最大间隔继续重试，平台恢复后 connect 成功会自动清零计数。
                        error!(
                            "{}: 连续 {} 次连接失败，进入封顶退避状态（每 {:?} 重试一次）: {}",
                            platform_name, consecutive_ws_failures, delay, e
                        );
                        consecutive_ws_failures = MAX_CONSECUTIVE_WS_FAILURES;
                    } else {
                        warn!(
                            "{}: Connection error: {} (连续第 {} 次). {:?} 后重连...",
                            platform_name, e, consecutive_ws_failures, delay
                        );
                    }

                    let mut reconnect_sleep = Box::pin(tokio::time::sleep(delay));
                    loop {
                        tokio::select! {
                            _ = &mut reconnect_sleep => break,
                            _ = stop_rx.changed() => {
                                if stop_requested(&stop_rx) {
                                    break;
                                }
                            }
                            Some(command) = cmd_rx.recv() => {
                                if handle_command(command, &self.config.output_file, &mut xml_writer, &xml_config)? {
                                    break;
                                }
                            }
                        }

                        if stop_requested(&stop_rx) {
                            break;
                        }
                    }
                }
            }
        }

        // Finish XML file
        let has_messages = xml_writer.has_messages();
        let final_path = xml_writer.finish()?;
        if !has_messages {
            let _ = fs::remove_file(&final_path);
        }
        info!(
            "{}: Recording finished. Output: {:?}",
            platform_name, final_path
        );

        Ok(())
    }

    /// Connect to WebSocket and process messages.
    ///
    /// S2: `consecutive_poll_failures` is owned by `run()` so it survives
    /// reconnects. Past [`MAX_CONSECUTIVE_POLL_FAILURES`] the continuation
    /// is dropped and an error is logged, forcing the next
    /// `get_connection_info` to re-parse it instead of retrying the same
    /// expired value forever.
    async fn poll_and_run(
        &self,
        cmd_rx: &mut mpsc::Receiver<RecorderCommand>,
        stop_rx: &mut watch::Receiver<bool>,
        xml_writer: &mut XmlWriter,
        xml_config: &XmlWriterConfig,
        context: &mut PlatformContext,
        consecutive_poll_failures: &mut u32,
    ) -> Result<()> {
        let platform_name = self.platform.name();
        let conn_info = until_stopped(
            self.platform.get_connection_info(&self.config.url, context),
            stop_rx,
        )
        .await?;
        let continuation = conn_info
            .ws_url
            .strip_prefix("poll://youtube?continuation=")
            .ok_or_else(|| DanmakuError::Decode("Invalid polling connection info".to_string()))?;
        context
            .extra
            .insert("continuation".to_string(), continuation.to_string());

        let mut ticker = interval(self.platform.poll_interval());
        info!("{}: Started polling danmaku", platform_name);

        loop {
            tokio::select! {
                _ = stop_rx.changed() => {
                    if stop_requested(stop_rx) {
                        return Err(DanmakuError::Stopped);
                    }
                }

                Some(command) = cmd_rx.recv() => {
                    if handle_command(command, &self.config.output_file, xml_writer, xml_config)? {
                        return Err(DanmakuError::Stopped);
                    }
                }

                _ = ticker.tick() => {
                    match until_stopped(
                        self.platform.poll_messages(&self.config.url, context),
                        stop_rx,
                    ).await {
                        Ok(events) => {
                            *consecutive_poll_failures = 0;
                            for event in events {
                                self.emit_live(&event);
                                if let Err(e) = xml_writer.write_event(&event) {
                                    warn!("Failed to write event: {}", e);
                                }
                            }
                        }
                        Err(DanmakuError::Stopped) => {
                            return Err(DanmakuError::Stopped);
                        }
                        Err(e) => {
                            *consecutive_poll_failures += 1;
                            if *consecutive_poll_failures >= MAX_CONSECUTIVE_POLL_FAILURES {
                                error!(
                                    "{}: poll failed {} times in a row; dropping the stored continuation so the next connection re-parses it",
                                    platform_name, *consecutive_poll_failures
                                );
                                context.extra.remove("continuation");
                                *consecutive_poll_failures = 0;
                            }
                            return Err(e);
                        }
                    }
                }
            }
        }
    }

    /// Connect to WebSocket and process messages.
    async fn connect_and_run(
        &self,
        cmd_rx: &mut mpsc::Receiver<RecorderCommand>,
        stop_rx: &mut watch::Receiver<bool>,
        xml_writer: &mut XmlWriter,
        xml_config: &XmlWriterConfig,
        consecutive_ws_failures: &mut u32,
    ) -> Result<()> {
        let platform_name = self.platform.name();

        // Get connection info
        let conn_info = until_stopped(
            self.platform
                .get_connection_info(&self.config.url, &self.config.context),
            stop_rx,
        )
        .await?;
        // 成功取得连接信息即视为本轮成功，重置连续失败计数，
        // 下次断线从最小退避重新开始（与 polling 策略一致）。
        *consecutive_ws_failures = 0;

        match conn_info.transport {
            ConnectionTransport::WebSocket => {
                self.run_websocket_connection(
                    conn_info,
                    cmd_rx,
                    stop_rx,
                    xml_writer,
                    xml_config,
                    platform_name,
                )
                .await
            }
            ConnectionTransport::Tcp => {
                self.run_tcp_connection(
                    conn_info,
                    cmd_rx,
                    stop_rx,
                    xml_writer,
                    xml_config,
                    platform_name,
                )
                .await
            }
        }
    }

    async fn run_websocket_connection(
        &self,
        conn_info: ConnectionInfo,
        cmd_rx: &mut mpsc::Receiver<RecorderCommand>,
        stop_rx: &mut watch::Receiver<bool>,
        xml_writer: &mut XmlWriter,
        xml_config: &XmlWriterConfig,
        platform_name: &str,
    ) -> Result<()> {
        // M36: connection URLs may carry a request signature in the query
        // string; log host/path only.
        debug!(
            "{}: Connecting to {}",
            platform_name,
            crate::protocols::url_without_query(&conn_info.ws_url)
        );

        // Connect
        let ws_stream =
            until_stopped(connect_websocket(&conn_info, platform_name), stop_rx).await?;
        let (mut ws_sink, mut ws_stream) = ws_stream.split();

        info!("{}: Connected to WebSocket", platform_name);

        // Send registration data
        for reg_data in &conn_info.registration_data {
            let msg = match reg_data {
                RegistrationData::Text(text) => Message::Text(text.clone().into()),
                RegistrationData::Binary(data) => Message::Binary(data.clone().into()),
            };
            until_stopped(async { Ok(ws_sink.send(msg).await?) }, stop_rx).await?;
        }

        // Get heartbeat config
        let heartbeat_config = self.platform.heartbeat_config();

        // Create heartbeat receiver
        let mut heartbeat_rx = if let Some(ref hb_data) = heartbeat_config.data {
            let hb_data = hb_data.clone();
            let interval_duration = heartbeat_config.interval;
            let (hb_tx, hb_rx) = mpsc::channel::<Message>(1);

            tokio::spawn(async move {
                let mut ticker = interval(interval_duration);
                loop {
                    ticker.tick().await;
                    let msg = match &hb_data {
                        HeartbeatData::Text(text) => Message::Text(text.clone().into()),
                        HeartbeatData::Binary(data) => Message::Binary(data.clone().into()),
                    };
                    if hb_tx.send(msg).await.is_err() {
                        break;
                    }
                }
            });

            Some(hb_rx)
        } else {
            None
        };

        let mut consecutive_decode_errors = 0u64;

        // Main message loop
        loop {
            tokio::select! {
                // Check stop signal
                _ = stop_rx.changed() => {
                    if stop_requested(stop_rx) {
                        return Err(DanmakuError::Stopped);
                    }
                }

                // Handle heartbeat
                hb_msg = async {
                    match heartbeat_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => futures::future::pending().await,
                    }
                } => {
                    if let Some(msg) = hb_msg {
                        ws_sink.send(msg).await?;
                    }
                }

                // Handle recorder commands
                Some(command) = cmd_rx.recv() => {
                    if handle_command(command, &self.config.output_file, xml_writer, xml_config)? {
                        return Err(DanmakuError::Stopped);
                    }
                }

                // Handle WebSocket message
                ws_msg = ws_stream.next() => {
                    match ws_msg {
                        Some(Ok(msg)) => {
                            let data = match msg {
                                Message::Text(text) => text.as_str().as_bytes().to_vec(),
                                Message::Binary(data) => data.to_vec(),
                                Message::Ping(data) => {
                                    ws_sink.send(Message::Pong(data)).await?;
                                    continue;
                                }
                                Message::Pong(_) => continue,
                                Message::Close(_) => {
                                    return Err(DanmakuError::ConnectionClosed);
                                }
                                _ => continue,
                            };

                            // Decode message
                            match decode_message_guarded(self.platform.as_ref(), &data, platform_name) {
                                Ok(result) => {
                                    consecutive_decode_errors = 0;
                                    // Write decoded events
                                    for event in result.events {
                                        self.emit_live(&event);
                                        if let Err(e) = xml_writer.write_event(&event) {
                                            warn!("Failed to write event: {}", e);
                                        }
                                    }

                                    // Send ack if needed
                                    if let Some(ack) = result.ack {
                                        if result.ack_is_text {
                                            let text = String::from_utf8(ack)
                                                .map_err(|e| DanmakuError::Decode(e.to_string()))?;
                                            ws_sink.send(Message::Text(text.into())).await?;
                                        } else {
                                            ws_sink.send(Message::Binary(ack.into())).await?;
                                        }
                                    }
                                }
                                Err(e) => {
                                    consecutive_decode_errors += 1;
                                    if consecutive_decode_errors == 1
                                        || consecutive_decode_errors.is_multiple_of(100)
                                    {
                                        warn!(
                                            platform = platform_name,
                                            consecutive_decode_errors,
                                            error = %e,
                                            "Danmaku decode error"
                                        );
                                    } else {
                                        debug!("{}: Decode error: {}", platform_name, e);
                                    }
                                }
                            }
                        }
                        Some(Err(e)) => {
                            return Err(DanmakuError::WebSocket(e));
                        }
                        None => {
                            return Err(DanmakuError::ConnectionClosed);
                        }
                    }
                }
            }
        }
    }

    async fn run_tcp_connection(
        &self,
        conn_info: ConnectionInfo,
        cmd_rx: &mut mpsc::Receiver<RecorderCommand>,
        stop_rx: &mut watch::Receiver<bool>,
        xml_writer: &mut XmlWriter,
        xml_config: &XmlWriterConfig,
        platform_name: &str,
    ) -> Result<()> {
        // M36: connection URLs may carry a request signature in the query
        // string; log host/path only.
        debug!(
            "{}: Connecting to {}",
            platform_name,
            crate::protocols::url_without_query(&conn_info.ws_url)
        );

        let mut tcp_stream = until_stopped(connect_tcp(&conn_info, platform_name), stop_rx).await?;
        info!("{}: Connected to TCP danmaku endpoint", platform_name);

        for reg_data in &conn_info.registration_data {
            match reg_data {
                RegistrationData::Text(text) => tcp_stream.write_all(text.as_bytes()).await?,
                RegistrationData::Binary(data) => tcp_stream.write_all(data).await?,
            }
        }

        let heartbeat_config = self.platform.heartbeat_config();
        let mut heartbeat_rx = if let Some(ref hb_data) = heartbeat_config.data {
            let hb_data = hb_data.clone();
            let interval_duration = heartbeat_config.interval;
            let (hb_tx, hb_rx) = mpsc::channel::<Vec<u8>>(1);

            tokio::spawn(async move {
                let mut ticker = interval(interval_duration);
                loop {
                    ticker.tick().await;
                    let data = match &hb_data {
                        HeartbeatData::Text(text) => text.as_bytes().to_vec(),
                        HeartbeatData::Binary(data) => data.clone(),
                    };
                    if hb_tx.send(data).await.is_err() {
                        break;
                    }
                }
            });

            Some(hb_rx)
        } else {
            None
        };

        let (mut tcp_reader, mut tcp_writer) = tcp_stream.into_split();
        let mut frame_reader = TcpFrameReader::default();

        let mut consecutive_decode_errors = 0u64;
        loop {
            tokio::select! {
                _ = stop_rx.changed() => {
                    if stop_requested(stop_rx) {
                        return Err(DanmakuError::Stopped);
                    }
                }

                hb_data = async {
                    match heartbeat_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => futures::future::pending().await,
                    }
                } => {
                    if let Some(data) = hb_data {
                        tcp_writer.write_all(&data).await?;
                    }
                }

                Some(command) = cmd_rx.recv() => {
                    if handle_command(command, &self.config.output_file, xml_writer, xml_config)? {
                        return Err(DanmakuError::Stopped);
                    }
                }

                frame = frame_reader.read_frame(&mut tcp_reader) => {
                    let frame = frame?;
                    match decode_message_guarded(self.platform.as_ref(), &frame, platform_name) {
                        Ok(result) => {
                            consecutive_decode_errors = 0;
                            for event in result.events {
                                self.emit_live(&event);
                                if let Err(e) = xml_writer.write_event(&event) {
                                    warn!("Failed to write event: {}", e);
                                }
                            }

                            if let Some(ack) = result.ack {
                                tcp_writer.write_all(&ack).await?;
                            }
                        }
                        Err(e) => {
                            consecutive_decode_errors += 1;
                            if consecutive_decode_errors == 1
                                || consecutive_decode_errors.is_multiple_of(100)
                            {
                                warn!(
                                    platform = platform_name,
                                    consecutive_decode_errors,
                                    error = %e,
                                    "Danmaku decode error"
                                );
                            } else {
                                debug!("{}: Decode error: {}", platform_name, e);
                            }
                        }
                    }
                }
            }
        }
    }
}

async fn connect_tcp(conn_info: &ConnectionInfo, platform_name: &str) -> Result<TcpStream> {
    let urls = std::iter::once(&conn_info.ws_url).chain(conn_info.fallback_ws_urls.iter());
    let mut last_error = None;

    for (index, tcp_url) in urls.enumerate() {
        let addr = parse_tcp_addr(tcp_url)?;
        debug!(
            "{}: Connecting to {}",
            platform_name,
            crate::protocols::url_without_query(tcp_url)
        );

        match tokio::time::timeout(TCP_CONNECT_TIMEOUT, TcpStream::connect(&addr)).await {
            Ok(Ok(stream)) => {
                if index > 0 {
                    warn!(
                        "{}: Primary TCP endpoint failed, fell back to {}",
                        platform_name,
                        crate::protocols::url_without_query(tcp_url)
                    );
                }
                return Ok(stream);
            }
            Ok(Err(err)) => {
                warn!(
                    "{}: TCP connect to {} failed: {}",
                    platform_name,
                    crate::protocols::url_without_query(tcp_url),
                    err
                );
                last_error = Some(err);
            }
            Err(_) => {
                let err = std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("TCP connect to {tcp_url} timed out after {TCP_CONNECT_TIMEOUT:?}"),
                );
                warn!("{}: {}", platform_name, err);
                last_error = Some(err);
            }
        }
    }

    Err(DanmakuError::Io(last_error.unwrap_or_else(|| {
        std::io::Error::other("no TCP endpoints configured")
    })))
}

fn parse_tcp_addr(url: &str) -> Result<String> {
    url.strip_prefix("tcp://")
        .filter(|addr| !addr.is_empty())
        .map(str::to_string)
        .ok_or_else(|| DanmakuError::Decode(format!("Invalid TCP endpoint: {url}")))
}

/// TCP 帧头：`u32 LE 长度 | u32 LE 长度 | u32 LE 类型`，长度不含自身的 4 字节。
const TCP_FRAME_HEADER_LEN: usize = 12;

/// 单帧长度上限。真实的斗鱼消息只有几百字节到几十 KB；长度字段是对端给的 u32，
/// 流一旦错位就是任意值，不能照着它缓冲/分配（最大可达 4 GiB）。
const MAX_TCP_FRAME_LEN: usize = 1 << 20;

/// 从 TCP 字节流中切出完整帧。
///
/// 读帧在 `select!` 里与心跳、命令分支竞争，随时可能被丢弃。`read_exact` 不是
/// 取消安全的：被抢先时已读进局部缓冲的半帧会丢失，之后的字节被当成帧头，整个
/// 流错位。这里把已读字节留在 `buf` 里，只在取消安全的 `read_buf` 上等待。
#[derive(Default)]
struct TcpFrameReader {
    buf: Vec<u8>,
}

impl TcpFrameReader {
    async fn read_frame<R: AsyncRead + Unpin>(&mut self, reader: &mut R) -> Result<Vec<u8>> {
        loop {
            if let Some(frame) = self.take_frame()? {
                return Ok(frame);
            }
            self.buf.reserve(8 * 1024);
            if reader.read_buf(&mut self.buf).await? == 0 {
                return Err(DanmakuError::ConnectionClosed);
            }
        }
    }

    /// 缓冲区里已有完整帧时取出它；帧还没收全时返回 `None`。
    fn take_frame(&mut self) -> Result<Option<Vec<u8>>> {
        if self.buf.len() < TCP_FRAME_HEADER_LEN {
            return Ok(None);
        }

        let length = u32::from_le_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]);
        let length = length as usize;
        if !(8..=MAX_TCP_FRAME_LEN).contains(&length) {
            return Err(DanmakuError::Decode(format!(
                "Invalid TCP frame length: {length}"
            )));
        }

        let total = 4 + length;
        if self.buf.len() < total {
            return Ok(None);
        }
        let rest = self.buf.split_off(total);
        Ok(Some(std::mem::replace(&mut self.buf, rest)))
    }
}

/// 是否应当停止录制。所有 [`RecorderHandle`] 都被丢弃（例如持有它的任务被 abort）
/// 后，`stop_rx.changed()` 每次都立即返回 `Err`，而 `borrow()` 仍是 `false`；
/// 只看 `borrow()` 会让 `select!` 循环在该分支上空转、永不让出线程。没有句柄就
/// 再也无法停止或滚动这个录制，按停止处理。
fn stop_requested(stop_rx: &watch::Receiver<bool>) -> bool {
    *stop_rx.borrow() || stop_rx.has_changed().is_err()
}

async fn until_stopped<T>(
    operation: impl Future<Output = Result<T>>,
    stop_rx: &mut watch::Receiver<bool>,
) -> Result<T> {
    if stop_requested(stop_rx) {
        return Err(DanmakuError::Stopped);
    }
    tokio::select! {
        biased;
        _ = stop_rx.changed() => Err(DanmakuError::Stopped),
        result = operation => result,
    }
}

fn platform_tls_connector() -> Result<Connector> {
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    let config = rustls::ClientConfig::builder_with_provider(provider.into())
        .with_safe_default_protocol_versions()
        .map_err(|e| DanmakuError::Decode(e.to_string()))?
        .with_platform_verifier()
        .map_err(|e| DanmakuError::Decode(e.to_string()))?
        .with_no_client_auth();
    Ok(Connector::Rustls(Arc::new(config)))
}

async fn connect_websocket(
    conn_info: &ConnectionInfo,
    platform_name: &str,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
> {
    let urls = std::iter::once(&conn_info.ws_url).chain(conn_info.fallback_ws_urls.iter());
    let mut last_error = None;

    for (index, ws_url) in urls.enumerate() {
        debug!(
            "{}: Connecting to {}",
            platform_name,
            crate::protocols::url_without_query(ws_url)
        );

        let mut request = ws_url
            .as_str()
            .into_client_request()
            .map_err(|e| DanmakuError::Decode(e.to_string()))?;

        for (key, value) in conn_info.headers.iter() {
            request.headers_mut().insert(key.clone(), value.clone());
        }

        let connector = if ws_url.starts_with("wss://") {
            Some(platform_tls_connector()?)
        } else {
            None
        };

        match tokio::time::timeout(
            WEBSOCKET_CONNECT_TIMEOUT,
            connect_async_tls_with_config(request, None, false, connector),
        )
        .await
        {
            Ok(Ok((ws_stream, _))) => {
                if index > 0 {
                    warn!(
                        "{}: Primary WebSocket failed, fell back to {}",
                        platform_name,
                        crate::protocols::url_without_query(ws_url)
                    );
                }
                return Ok(ws_stream);
            }
            Ok(Err(err)) => {
                warn!(
                    "{}: WebSocket connect to {} failed: {}",
                    platform_name,
                    crate::protocols::url_without_query(ws_url),
                    err
                );
                last_error = Some(err);
            }
            Err(_) => {
                let err = tokio_tungstenite::tungstenite::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "WebSocket connect to {} timed out after {WEBSOCKET_CONNECT_TIMEOUT:?}",
                        crate::protocols::url_without_query(ws_url)
                    ),
                ));
                warn!("{}: {}", platform_name, err);
                last_error = Some(err);
            }
        }
    }

    Err(DanmakuError::WebSocket(last_error.unwrap_or_else(|| {
        tokio_tungstenite::tungstenite::Error::Io(std::io::Error::other(
            "no WebSocket endpoints configured",
        ))
    })))
}

/// S2: after this many consecutive poll failures the stored continuation
/// is dropped so the next connection re-parses it from scratch instead of
/// retrying the same expired value forever.
const MAX_CONSECUTIVE_POLL_FAILURES: u32 = 3;

/// WS 连接失败指数退避（毫秒）。1s → 2s → 4s → 8s → 16s → 30s 封顶。
const WS_RECONNECT_BASE_MS: u64 = 1_000;
const WS_RECONNECT_MAX_MS: u64 = 30_000;
/// 连续失败上限，达到后停止重连并给出可见错误状态。
const MAX_CONSECUTIVE_WS_FAILURES: u32 = 6;

/// 指数退避 + 有界抖动（±25%），避免多实例同步重连风暴。
fn ws_reconnect_delay(consecutive_failures: u32) -> Duration {
    let exponent = consecutive_failures.saturating_sub(1).min(5);
    let base_ms = WS_RECONNECT_BASE_MS
        .saturating_mul(1u64 << exponent)
        .min(WS_RECONNECT_MAX_MS);
    let jitter = rand::thread_rng().gen_range(0..=(base_ms / 4));
    Duration::from_millis(base_ms + jitter)
}

/// I24: connection establishment must not hang forever on a black-holed
/// peer. TCP connect gets 15 s, WebSocket (TCP + TLS + HTTP upgrade) 30 s.
const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const WEBSOCKET_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// M38: cap on the serial suffix `create_rolling_writer` will try before giving
/// up with an explicit error instead of looping forever.
const MAX_OUTPUT_SERIAL: u32 = 10_000;

fn is_polling_url(url: &str) -> bool {
    url.contains("youtube.com") || url.contains("youtu.be")
}

fn handle_command(
    command: RecorderCommand,
    template: &Path,
    xml_writer: &mut XmlWriter,
    xml_config: &XmlWriterConfig,
) -> Result<bool> {
    match command {
        RecorderCommand::Rolling {
            new_file_name,
            done,
        } => {
            let result = roll_writer(xml_writer, template, xml_config, new_file_name);
            let _ = done.send(result);
            Ok(false)
        }
        RecorderCommand::Stop => Ok(true),
    }
}

fn roll_writer(
    xml_writer: &mut XmlWriter,
    template: &Path,
    xml_config: &XmlWriterConfig,
    new_file_name: Option<PathBuf>,
) -> Result<bool> {
    let current_path = xml_writer.file_path().to_path_buf();
    // Sample existence BEFORE creating the new writer: if the current
    // file was deleted externally, the new writer claims the same name,
    // and a later check would wrongly report it as "the old file exists"
    // and rename the new segment away.
    let current_exists = current_path.exists();
    // S3: create the new writer FIRST. If that fails, the old writer is
    // still open and recording continues; previously it had already been
    // finalized, and every later event was appended past its `</i>`.
    let new_writer = create_rolling_writer(template, xml_config.clone())?;
    // Close the old file, but keep recording on the new writer even if
    // closing fails — the caller still gets the error.
    let finalize_result = xml_writer.finalize();
    *xml_writer = new_writer;
    finalize_result?;

    if !current_exists {
        return Ok(false);
    }

    if let Some(new_path) = new_file_name
        && !is_same_file(&current_path, &new_path)
    {
        if let Some(parent) = new_path.parent() {
            fs::create_dir_all(parent)?;
        }
        // I25: never delete the destination before renaming.
        crate::output::xml::rename_replace(&current_path, &new_path)?;
    }

    Ok(true)
}

/// `Path` 的相等比较保留开头的 `.`，`./x.xml` 和 `x.xml` 会被当成两个文件；
/// 这时 `roll_writer` 会把目标（其实就是当前文件）删掉，再改名就失败了。
fn is_same_file(a: &Path, b: &Path) -> bool {
    fn lexical(path: &Path) -> PathBuf {
        path.components()
            .filter(|component| !matches!(component, Component::CurDir))
            .collect()
    }

    if lexical(a) == lexical(b) {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// M38: create a writer at the next free output name. Candidates are tried
/// in order and `XmlWriter::new` claims one atomically with `create_new`,
/// so two recorders sharing a template cannot truncate each other's file.
/// Gives up with an explicit error once `MAX_OUTPUT_SERIAL` names are
/// exhausted instead of looping forever.
fn create_rolling_writer(template: &Path, xml_config: XmlWriterConfig) -> Result<XmlWriter> {
    for index in 0..=MAX_OUTPUT_SERIAL {
        let path = numbered_output_path(template, index);
        match XmlWriter::new(&path, xml_config.clone()) {
            Ok(writer) => return Ok(writer),
            // Only a candidate that actually exists means another
            // recorder claimed it; `AlreadyExists` from creating the
            // parent directory (e.g. the parent is a regular file) is a
            // real error and must not spin through all serials.
            Err(DanmakuError::Io(ref err))
                if err.kind() == std::io::ErrorKind::AlreadyExists && path.exists() =>
            {
                continue;
            }
            Err(err) => return Err(err),
        }
    }
    Err(DanmakuError::Decode(format!(
        "no free danmaku output name for template {template:?}: first {} serials all exist",
        MAX_OUTPUT_SERIAL + 1
    )))
}

/// The output name for a template with serial `index` (`0` is the plain
/// formatted name, `1..` append `_{index}`).
fn numbered_output_path(template: &Path, index: u32) -> PathBuf {
    let output_path = format_output_path(template);
    if index == 0 {
        return output_path;
    }

    let parent = output_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let stem = output_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "danmaku".to_string());

    parent.join(format!("{stem}_{index}.xml"))
}

/// Format output path with timestamp substitution.
///
/// 模板来自用户配置。chrono 遇到无法识别的占位符（`%Q`、行尾单个 `%`）时
/// `to_string()` 会 panic，这里先检查一遍，有非法项就按字面量输出。
fn format_output_path(template: &Path) -> PathBuf {
    let now = chrono::Local::now();
    let path_str = template.to_string_lossy();
    let safe: std::borrow::Cow<'_, str> = if chrono::format::StrftimeItems::new(&path_str)
        .any(|item| matches!(item, chrono::format::Item::Error))
    {
        tracing::warn!(
            template = %path_str,
            "弹幕文件名模板含非法时间占位符，本次按字面量使用"
        );
        std::borrow::Cow::Owned(path_str.replace('%', "%%"))
    } else {
        path_str
    };

    // Replace strftime-like patterns
    let formatted = now.format(&safe).to_string();

    PathBuf::from(formatted).with_extension("xml")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_without_messages_renames_current_xml() {
        let dir = std::env::temp_dir().join(format!(
            "danmaku-roll-empty-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let template = dir.join("danmaku");
        let new_path = dir.join("segment.xml");
        let config = XmlWriterConfig::default();
        let mut writer = XmlWriter::new(format_output_path(&template), config.clone()).unwrap();
        let current_path = writer.file_path().to_path_buf();

        assert!(roll_writer(&mut writer, &template, &config, Some(new_path.clone())).unwrap());

        assert!(!current_path.exists());
        assert!(new_path.exists());
        let content = std::fs::read_to_string(&new_path).unwrap();
        // The recording origin is stored on the root element. Check the XML
        // structure rather than the old literal spelling of its opening tag.
        let mut reader = quick_xml::Reader::from_str(&content);
        let mut root_seen = false;
        let mut root_closed = false;
        loop {
            match reader.read_event().unwrap() {
                quick_xml::events::Event::Start(root) => {
                    assert_eq!(root.name().as_ref(), b"i");
                    assert!(!root_seen, "an empty segment must contain only its root");
                    let origin = root
                        .attributes()
                        .map(|attr| attr.unwrap())
                        .find(|attr| attr.key.as_ref() == b"recording_start_time_ms")
                        .expect("rolling preserves the XML clock origin");
                    assert!(origin.unescape_value().unwrap().parse::<i64>().unwrap() > 0);
                    root_seen = true;
                }
                quick_xml::events::Event::End(root) => {
                    assert_eq!(root.name().as_ref(), b"i");
                    root_closed = true;
                }
                quick_xml::events::Event::Eof => break,
                _ => {}
            }
        }
        assert!(root_seen && root_closed, "rolling finalizes the empty XML");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rolling_missing_current_xml_is_not_an_error() {
        let dir = std::env::temp_dir().join(format!(
            "danmaku-roll-missing-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let template = dir.join("danmaku");
        let new_path = dir.join("segment.xml");
        let config = XmlWriterConfig::default();
        let mut writer = XmlWriter::new(format_output_path(&template), config.clone()).unwrap();
        let current_path = writer.file_path().to_path_buf();
        std::fs::remove_file(&current_path).unwrap();

        assert!(roll_writer(&mut writer, &template, &config, Some(new_path.clone())).is_ok());

        assert!(!new_path.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn dot_prefixed_path_is_the_same_file() {
        assert!(is_same_file(Path::new("./x.xml"), Path::new("x.xml")));
        assert!(is_same_file(Path::new("x.xml"), Path::new("./x.xml")));
        assert!(is_same_file(Path::new("./a/x.xml"), Path::new("a/x.xml")));
        assert!(!is_same_file(Path::new("./x.xml"), Path::new("y.xml")));
        assert!(!is_same_file(Path::new("a/x.xml"), Path::new("b/x.xml")));
    }

    fn write_one_chat(writer: &mut XmlWriter) {
        let chat = crate::message::ChatMessage::new("hello".to_string()).with_name("user");
        writer.write_event(&DanmakuEvent::Chat(chat)).unwrap();
    }

    /// 视频分段路径带 `./`、当前 XML 路径不带时，分段不能把当前 XML 删掉。
    #[test]
    fn rolling_onto_dot_prefixed_current_path_keeps_the_xml() {
        // 相对路径才能复现：绝对路径中间的 `.` 在 `Path` 比较时本来就会被忽略
        let dir = PathBuf::from(format!(
            "danmaku-roll-dot-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let template = dir.join("danmaku");
        let config = XmlWriterConfig::default();
        let mut writer = XmlWriter::new(format_output_path(&template), config.clone()).unwrap();
        write_one_chat(&mut writer);
        let current_path = writer.file_path().to_path_buf();
        let dotted = Path::new(".").join(&current_path);
        assert_ne!(current_path, dotted);

        let rolled = roll_writer(&mut writer, &template, &config, Some(dotted.clone()));

        let content = std::fs::read_to_string(&current_path);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(rolled.unwrap());
        let content = content.unwrap();
        assert!(content.contains("hello"));
        assert!(content.trim_end().ends_with("</i>"));
    }

    #[test]
    fn rolling_onto_another_spelling_of_the_current_path_keeps_the_xml() {
        let dir = std::env::temp_dir().join(format!(
            "danmaku-roll-alias-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let template = dir.join("danmaku");
        let config = XmlWriterConfig::default();
        let mut writer = XmlWriter::new(format_output_path(&template), config.clone()).unwrap();
        write_one_chat(&mut writer);
        let current_path = writer.file_path().to_path_buf();
        let alias = dir
            .join("sub")
            .join("..")
            .join(current_path.file_name().unwrap());

        assert!(roll_writer(&mut writer, &template, &config, Some(alias)).unwrap());

        let content = std::fs::read_to_string(&current_path).unwrap();
        assert!(content.contains("hello"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rolling_replaces_a_different_existing_target() {
        let dir = std::env::temp_dir().join(format!(
            "danmaku-roll-replace-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let template = dir.join("danmaku");
        let new_path = dir.join("segment.xml");
        std::fs::write(&new_path, "stale").unwrap();
        let config = XmlWriterConfig::default();
        let mut writer = XmlWriter::new(format_output_path(&template), config.clone()).unwrap();
        write_one_chat(&mut writer);
        let current_path = writer.file_path().to_path_buf();

        assert!(roll_writer(&mut writer, &template, &config, Some(new_path.clone())).unwrap());

        assert!(!current_path.exists());
        let content = std::fs::read_to_string(&new_path).unwrap();
        assert!(content.contains("hello"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn test_format_output_path() {
        let template = PathBuf::from("/tmp/test_%Y%m%d");
        let result = format_output_path(&template);
        assert!(result.to_string_lossy().contains("/tmp/test_"));
        assert!(result.extension().map(|e| e == "xml").unwrap_or(false));
    }

    fn test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "danmaku-{tag}-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct PendingPlatform {
        entered: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl Platform for PendingPlatform {
        fn name(&self) -> &'static str {
            "Pending"
        }

        async fn get_connection_info(
            &self,
            _url: &str,
            _context: &PlatformContext,
        ) -> Result<ConnectionInfo> {
            self.entered.notify_one();
            futures::future::pending().await
        }

        fn heartbeat_config(&self) -> crate::protocols::HeartbeatConfig {
            crate::protocols::HeartbeatConfig::none()
        }

        fn decode_message(&self, _data: &[u8]) -> Result<DecodeResult> {
            Ok(DecodeResult::empty())
        }
    }

    #[tokio::test]
    async fn stop_cancels_pending_connection_setup_and_finalizes_output() {
        let dir = test_dir("pending-stop");
        let entered = Arc::new(tokio::sync::Notify::new());
        let recorder = DanmakuRecorder {
            config: RecorderConfig::new("https://example.invalid/room", dir.join("danmaku")),
            platform: Arc::new(PendingPlatform {
                entered: entered.clone(),
            }),
        };
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (stop_tx, stop_rx) = watch::channel(false);
        let recording = tokio::spawn(recorder.run(cmd_rx, stop_rx));
        entered.notified().await;
        stop_tx.send(true).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), recording)
                .await
                .unwrap()
                .unwrap()
                .is_ok()
        );
        assert!(!dir.join("danmaku.xml").exists());
        drop(cmd_tx);
        let _ = fs::remove_dir_all(dir);
    }

    struct FlakyPollingPlatform {
        attempts: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Platform for FlakyPollingPlatform {
        fn name(&self) -> &'static str {
            "FlakyPolling"
        }

        async fn get_connection_info(
            &self,
            _url: &str,
            context: &PlatformContext,
        ) -> Result<ConnectionInfo> {
            let continuation = context
                .extra
                .get("continuation")
                .map_or("initial", String::as_str);
            Ok(ConnectionInfo::new(format!(
                "poll://youtube?continuation={continuation}"
            )))
        }

        fn heartbeat_config(&self) -> crate::protocols::HeartbeatConfig {
            crate::protocols::HeartbeatConfig::none()
        }

        fn decode_message(&self, _data: &[u8]) -> Result<DecodeResult> {
            Ok(DecodeResult::empty())
        }

        async fn poll_messages(
            &self,
            _url: &str,
            context: &mut PlatformContext,
        ) -> Result<Vec<DanmakuEvent>> {
            let attempt = self
                .attempts
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if attempt == 1 {
                return Err(DanmakuError::ConnectionClosed);
            }
            if attempt > 1 {
                assert_eq!(
                    context.extra.get("continuation").map(String::as_str),
                    Some("next")
                );
            }
            context
                .extra
                .insert("continuation".to_string(), "next".to_string());
            Ok(vec![DanmakuEvent::Chat(crate::message::ChatMessage::new(
                format!("message-{attempt}"),
            ))])
        }
    }

    #[tokio::test(start_paused = true)]
    async fn polling_reconnects_after_failure_without_losing_continuation() {
        let dir = test_dir("polling-reconnect");
        let (live_tx, mut live_rx) = broadcast::channel(16);
        let recorder = DanmakuRecorder {
            config: RecorderConfig::new("https://youtube.com/watch?v=test", dir.join("danmaku"))
                .with_live_tx(live_tx),
            platform: Arc::new(FlakyPollingPlatform {
                attempts: std::sync::atomic::AtomicUsize::new(0),
            }),
        };
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (stop_tx, stop_rx) = watch::channel(false);
        let recording = tokio::spawn(recorder.run(cmd_rx, stop_rx));
        for expected in ["message-0", "message-2"] {
            let event = tokio::time::timeout(Duration::from_secs(60), live_rx.recv())
                .await
                .unwrap()
                .unwrap();
            let DanmakuEvent::Chat(chat) = event else {
                panic!("expected chat")
            };
            assert_eq!(chat.content, expected);
        }
        stop_tx.send(true).unwrap();
        assert!(recording.await.unwrap().is_ok());
        let content = fs::read_to_string(dir.join("danmaku.xml")).unwrap();
        assert!(content.trim_end().ends_with("</i>"));
        drop(cmd_tx);
        let _ = fs::remove_dir_all(dir);
    }

    /// 退避严格递增、抖动有界（不超过 base 的 25%）、封顶不越界。
    #[test]
    fn ws_reconnect_backoff_is_exponential_bounded_and_jittered() {
        let mut previous_max = 0u64;
        for failures in 1..=10u32 {
            let exponent = failures.saturating_sub(1).min(5);
            let base = WS_RECONNECT_BASE_MS
                .saturating_mul(1u64 << exponent)
                .min(WS_RECONNECT_MAX_MS);
            // 多次采样，验证抖动落在 [base, base + base/4]
            for _ in 0..20 {
                let delay = ws_reconnect_delay(failures).as_millis() as u64;
                assert!(delay >= base, "delay {delay} < base {base}");
                assert!(
                    delay <= base + base / 4,
                    "delay {delay} 抖动越界 (base {base})"
                );
            }
            previous_max = previous_max.max(base);
        }
        assert!(previous_max <= WS_RECONNECT_MAX_MS);
        // 前 6 次严格递增（取 base 下界比较，避免抖动干扰）
        let b1 = WS_RECONNECT_BASE_MS;
        let b2 = WS_RECONNECT_BASE_MS * 2;
        let b3 = WS_RECONNECT_BASE_MS * 4;
        assert!(b1 < b2 && b2 < b3);
        assert!(b3 <= b2 * 2);
    }

    /// 连续失败的平台不会以固定 30s 空转——退避从 1s 起步。
    /// 用 paused time 推进，统计短时间内发生的连接尝试次数应受退避约束，
    /// 且能进入封顶状态后继续重试（恢复后能重连）。
    struct BackoffCountingPlatform {
        attempts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        fail_until: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl Platform for BackoffCountingPlatform {
        fn name(&self) -> &'static str {
            "BackoffCounting"
        }

        async fn get_connection_info(
            &self,
            _url: &str,
            _context: &PlatformContext,
        ) -> Result<ConnectionInfo> {
            let attempt = self
                .attempts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let fail_until = self.fail_until.load(std::sync::atomic::Ordering::SeqCst);
            if attempt < fail_until {
                return Err(DanmakuError::ConnectionClosed);
            }
            Ok(ConnectionInfo::new("wss://example.invalid/ws"))
        }

        fn heartbeat_config(&self) -> crate::protocols::HeartbeatConfig {
            crate::protocols::HeartbeatConfig::none()
        }

        fn decode_message(&self, _data: &[u8]) -> Result<DecodeResult> {
            Ok(DecodeResult::empty())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ws_backoff_bounds_retry_storm_and_recovers_after_failures() {
        let dir = test_dir("ws-backoff");
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (live_tx, _live_rx) = broadcast::channel(16);
        let recorder = DanmakuRecorder {
            config: RecorderConfig::new("wss://example.invalid/room", dir.join("danmaku"))
                .with_live_tx(live_tx),
            // 前 3 次连接信息获取失败，之后"恢复"（能拿到连接信息）。
            platform: Arc::new(BackoffCountingPlatform {
                attempts: attempts.clone(),
                fail_until: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(3)),
            }),
        };
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (stop_tx, stop_rx) = watch::channel(false);
        let recording = tokio::spawn(recorder.run(cmd_rx, stop_rx));

        // 推进时间让退避等待完成。3 次失败分别等待 ~1s/~2s/~4s，总计 <10s。
        for _ in 0..40 {
            tokio::time::advance(std::time::Duration::from_millis(250)).await;
            tokio::task::yield_now().await;
        }
        let tried = attempts.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            tried >= 4,
            "恢复后应继续重连（尝试次数 {tried}），退避阻塞了恢复"
        );
        assert!(
            tried < 40,
            "连续失败触发重连风暴（尝试次数 {tried}），退避未生效"
        );

        stop_tx.send(true).unwrap();
        let _ = recording.await.unwrap();
        drop(cmd_tx);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 连接总是失败的平台：录制器会一直停在 30s 重连等待里。
    struct UnreachablePlatform;

    #[async_trait::async_trait]
    impl Platform for UnreachablePlatform {
        fn name(&self) -> &'static str {
            "Unreachable"
        }

        async fn get_connection_info(
            &self,
            _url: &str,
            _context: &PlatformContext,
        ) -> Result<ConnectionInfo> {
            Err(DanmakuError::ConnectionClosed)
        }

        fn heartbeat_config(&self) -> crate::protocols::HeartbeatConfig {
            crate::protocols::HeartbeatConfig::none()
        }

        fn decode_message(&self, _data: &[u8]) -> Result<DecodeResult> {
            Ok(DecodeResult::empty())
        }
    }

    /// 所有 RecorderHandle 被丢弃（例如持有它的下载任务被 abort）后，
    /// `stop_rx.changed()` 每次都立即返回 Err。修复前只看 `borrow()`（仍为 false），
    /// `select!` 在这个分支上空转：任务永不让出工作线程、永不结束。
    #[test]
    fn dropping_every_handle_stops_the_recorder() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let dir = test_dir("handle-dropped");
        let recorder = DanmakuRecorder {
            config: RecorderConfig::new("https://example.invalid/room", dir.join("danmaku")),
            platform: Arc::new(UnreachablePlatform),
        };
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (stop_tx, stop_rx) = watch::channel(false);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        rt.spawn(async move {
            let result = recorder.run(cmd_rx, stop_rx).await;
            let _ = done_tx.send(result.is_ok());
        });

        // 等录制器进入重连等待，再丢掉全部句柄
        std::thread::sleep(Duration::from_millis(200));
        drop(cmd_tx);
        drop(stop_tx);

        let finished = done_rx.recv_timeout(Duration::from_secs(5));
        // 修复前任务在空转，不能等它让出线程
        rt.shutdown_background();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            finished,
            Ok(true),
            "recorder kept running after every handle was dropped"
        );
    }

    /// 斗鱼式 TCP 帧：`len | len | type | body`，len = 8 + body.len()（小端）。
    fn tcp_frame(body: &[u8]) -> Vec<u8> {
        let len = (8 + body.len()) as u32;
        let mut frame = Vec::new();
        frame.extend_from_slice(&len.to_le_bytes());
        frame.extend_from_slice(&len.to_le_bytes());
        frame.extend_from_slice(&690u32.to_le_bytes());
        frame.extend_from_slice(body);
        frame
    }

    #[tokio::test]
    async fn tcp_frame_reader_splits_coalesced_frames_and_survives_cancellation() {
        let (mut server, mut client) = tokio::io::duplex(1024);
        let first = tcp_frame(b"first-body");
        let second = tcp_frame(b"second");
        let mut reader = TcpFrameReader::default();

        // 半帧到达后读 future 被丢弃（模拟 select! 里其它分支抢先）
        server.write_all(&first[..15]).await.unwrap();
        let cancelled =
            tokio::time::timeout(Duration::from_millis(20), reader.read_frame(&mut client)).await;
        assert!(cancelled.is_err());

        // 剩余部分与下一帧粘在一起到达
        let mut rest = first[15..].to_vec();
        rest.extend_from_slice(&second);
        server.write_all(&rest).await.unwrap();
        assert_eq!(reader.read_frame(&mut client).await.unwrap(), first);
        assert_eq!(reader.read_frame(&mut client).await.unwrap(), second);

        drop(server);
        assert!(matches!(
            reader.read_frame(&mut client).await,
            Err(DanmakuError::ConnectionClosed)
        ));
    }

    #[test]
    fn tcp_frame_reader_rejects_bogus_lengths_without_buffering_them() {
        for length in [0u32, 7, u32::MAX] {
            let mut header = Vec::new();
            header.extend_from_slice(&length.to_le_bytes());
            header.extend_from_slice(&length.to_le_bytes());
            header.extend_from_slice(&690u32.to_le_bytes());
            let mut reader = TcpFrameReader { buf: header };
            assert!(
                matches!(reader.take_frame(), Err(DanmakuError::Decode(_))),
                "length {length} accepted"
            );
        }
    }

    /// 走 TCP 传输、心跳极频繁的平台；每帧解出一条正文为帧体的弹幕。
    struct TcpEchoPlatform {
        addr: String,
    }

    #[async_trait::async_trait]
    impl Platform for TcpEchoPlatform {
        fn name(&self) -> &'static str {
            "TcpEcho"
        }

        async fn get_connection_info(
            &self,
            _url: &str,
            _context: &PlatformContext,
        ) -> Result<ConnectionInfo> {
            Ok(ConnectionInfo::new(format!("tcp://{}", self.addr)).with_tcp_transport())
        }

        fn heartbeat_config(&self) -> crate::protocols::HeartbeatConfig {
            crate::protocols::HeartbeatConfig::binary(b"hb".to_vec(), Duration::from_millis(5))
        }

        fn decode_message(&self, data: &[u8]) -> Result<DecodeResult> {
            let body = String::from_utf8_lossy(&data[12..]).into_owned();
            Ok(DecodeResult::with_events(vec![DanmakuEvent::Chat(
                crate::message::ChatMessage::new(body),
            )]))
        }
    }

    /// 一帧分两次到达、中间心跳分支抢先完成时，读帧 future 被 `select!` 丢弃。
    /// 修复前用 `read_exact` 读进局部缓冲的半帧随之丢失，后续字节被当成帧头，
    /// 流整体错位（这里错位后的“长度”为 1，连接报错并进入 30s 重连）。
    #[tokio::test]
    async fn tcp_frame_split_across_heartbeats_is_not_lost() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let first_body = b"AA\x01\x00\x00\x00-first";
        let first = tcp_frame(first_body);
        let second = tcp_frame(b"second");
        let server = {
            let (first, second) = (first.clone(), second.clone());
            tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                // 帧头 + 2 字节正文先到，剩余部分在若干次心跳之后才到
                socket.write_all(&first[..14]).await.unwrap();
                tokio::time::sleep(Duration::from_millis(150)).await;
                socket.write_all(&first[14..]).await.unwrap();
                socket.write_all(&second).await.unwrap();
                // 保持连接直到测试结束
                tokio::time::sleep(Duration::from_secs(10)).await;
            })
        };

        let dir = test_dir("tcp-split");
        let (live_tx, mut live_rx) = broadcast::channel(16);
        let recorder = DanmakuRecorder {
            config: RecorderConfig::new("tcp-echo", dir.join("danmaku")).with_live_tx(live_tx),
            platform: Arc::new(TcpEchoPlatform { addr }),
        };
        let handle = recorder.start();

        let mut received = Vec::new();
        for _ in 0..2 {
            match tokio::time::timeout(Duration::from_secs(5), live_rx.recv()).await {
                Ok(Ok(DanmakuEvent::Chat(chat))) => received.push(chat.content),
                _ => break,
            }
        }

        handle.stop().await.unwrap();
        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            received,
            vec![
                String::from_utf8(first_body.to_vec()).unwrap(),
                "second".to_string()
            ]
        );
    }

    /// S3: creating the new segment file fails (its parent is a regular
    /// file). The old writer must stay usable and the old file must stay
    /// well-formed instead of being finalized and then appended past `</i>`.
    #[test]
    fn rolling_when_new_writer_creation_fails_keeps_old_writer_usable() {
        let dir = test_dir("roll-new-fails");
        let template = dir.join("danmaku");
        let config = XmlWriterConfig::default();
        let mut writer = XmlWriter::new(format_output_path(&template), config.clone()).unwrap();
        write_one_chat(&mut writer);
        let current_path = writer.file_path().to_path_buf();

        let blocker = dir.join("blocker");
        std::fs::write(&blocker, "not a directory").unwrap();
        let bad_template = blocker.join("danmaku");
        roll_writer(&mut writer, &bad_template, &config, None).unwrap_err();

        // The old writer was never finalized: it still accepts events.
        write_one_chat(&mut writer);
        let final_path = writer.finish().unwrap();
        assert_eq!(final_path, current_path);
        let content = std::fs::read_to_string(&current_path).unwrap();
        assert_eq!(content.matches("hello").count(), 2);
        assert!(content.trim_end().ends_with("</i>"));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// M38: the rolling writer claims the next free serial and refuses to
    /// loop forever once every serial is taken.
    #[test]
    fn rolling_writer_claims_next_free_serial_and_caps() {
        let dir = test_dir("rolling-serial");
        let template = dir.join("danmaku");
        let config = XmlWriterConfig::default();
        assert_eq!(
            numbered_output_path(&template, 0),
            format_output_path(&template)
        );
        assert_eq!(
            numbered_output_path(&template, 1),
            dir.join("danmaku_1.xml")
        );

        std::fs::write(dir.join("danmaku.xml"), "taken").unwrap();
        std::fs::write(dir.join("danmaku_1.xml"), "taken").unwrap();
        let writer = create_rolling_writer(&template, config.clone()).unwrap();
        assert_eq!(writer.file_path(), dir.join("danmaku_2.xml"));
        drop(writer);

        for index in 2..=MAX_OUTPUT_SERIAL {
            std::fs::write(dir.join(format!("danmaku_{index}.xml")), "taken").unwrap();
        }
        let err = create_rolling_writer(&template, config)
            .err()
            .expect("all serials are taken")
            .to_string();
        assert!(err.contains("no free danmaku output name"), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// S2: a platform whose polls keep failing with a continuation error.
    /// The recorder must drop the stored continuation after
    /// `MAX_CONSECUTIVE_POLL_FAILURES` failures so the next connection
    /// re-parses it, instead of retrying the same expired value forever.
    struct ExpiringPollingPlatform {
        /// Whether `continuation` was present at each `get_connection_info`.
        connections: Arc<std::sync::Mutex<Vec<bool>>>,
        polls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Platform for ExpiringPollingPlatform {
        fn name(&self) -> &'static str {
            "ExpiringPolling"
        }

        async fn get_connection_info(
            &self,
            _url: &str,
            context: &PlatformContext,
        ) -> Result<ConnectionInfo> {
            let had_continuation = context.extra.contains_key("continuation");
            self.connections.lock().unwrap().push(had_continuation);
            let continuation = context
                .extra
                .get("continuation")
                .cloned()
                .unwrap_or_else(|| "initial".to_string());
            Ok(ConnectionInfo::new(format!(
                "poll://youtube?continuation={continuation}"
            )))
        }

        fn heartbeat_config(&self) -> crate::protocols::HeartbeatConfig {
            crate::protocols::HeartbeatConfig::none()
        }

        fn decode_message(&self, _data: &[u8]) -> Result<DecodeResult> {
            Ok(DecodeResult::empty())
        }

        async fn poll_messages(
            &self,
            _url: &str,
            context: &mut PlatformContext,
        ) -> Result<Vec<DanmakuEvent>> {
            let attempt = self
                .polls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if attempt < MAX_CONSECUTIVE_POLL_FAILURES as usize {
                // Models an expired continuation; deliberately does NOT
                // clear it here, so the test proves the recorder's own
                // failure counter does the recovery.
                return Err(DanmakuError::Decode(
                    "YouTube live chat continuation missing".to_string(),
                ));
            }
            context
                .extra
                .insert("continuation".to_string(), "fresh".to_string());
            Ok(vec![DanmakuEvent::Chat(crate::message::ChatMessage::new(
                "recovered".to_string(),
            ))])
        }
    }

    #[tokio::test(start_paused = true)]
    async fn polling_drops_stale_continuation_after_repeated_failures() {
        let dir = test_dir("polling-expired");
        let connections = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (live_tx, mut live_rx) = broadcast::channel(16);
        let recorder = DanmakuRecorder {
            config: RecorderConfig::new("https://youtube.com/watch?v=test", dir.join("danmaku"))
                .with_live_tx(live_tx),
            platform: Arc::new(ExpiringPollingPlatform {
                connections: connections.clone(),
                polls: std::sync::atomic::AtomicUsize::new(0),
            }),
        };
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (stop_tx, stop_rx) = watch::channel(false);
        let recording = tokio::spawn(recorder.run(cmd_rx, stop_rx));

        let event = tokio::time::timeout(Duration::from_secs(300), live_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let DanmakuEvent::Chat(chat) = event else {
            panic!("expected chat");
        };
        assert_eq!(chat.content, "recovered");
        // Connections 1-3 saw the stale continuation; the 4th (after the
        // threshold) re-parsed and saw none.
        assert_eq!(*connections.lock().unwrap(), vec![false, true, true, false]);

        stop_tx.send(true).unwrap();
        assert!(recording.await.unwrap().is_ok());
        drop(cmd_tx);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// M37: a recorder that dies at startup (unwritable output directory)
    /// must be visible through the handle, and `stop()` must not claim
    /// success afterwards.
    #[tokio::test]
    async fn start_reports_startup_failure_and_stop_refuses_finished_recorder() {
        let dir = test_dir("startup-failure");
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, "not a directory").unwrap();
        let recorder = DanmakuRecorder {
            config: RecorderConfig::new(
                "https://youtube.com/watch?v=test",
                blocker.join("danmaku"),
            ),
            platform: Arc::new(UnreachablePlatform),
        };
        let handle = recorder.start();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(handle.is_finished());
        let error = handle.finish_error().expect("startup error is reported");
        assert!(!error.is_empty(), "{error}");
        let err = handle.stop().await.unwrap_err();
        assert!(
            matches!(err, DanmakuError::RecorderFinished(_)),
            "unexpected {err:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// M37: while the recorder runs, `stop()` succeeds; once it has
    /// finished, a second `stop()` is a distinguishable error.
    #[tokio::test]
    async fn stop_succeeds_while_running_then_reports_finished() {
        let dir = test_dir("stop-twice");
        let recorder = DanmakuRecorder {
            config: RecorderConfig::new("https://example.invalid/room", dir.join("danmaku")),
            platform: Arc::new(UnreachablePlatform),
        };
        let handle = recorder.start();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!handle.is_finished());
        handle.stop().await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(handle.is_finished());
        assert!(handle.finish_error().is_none());
        let err = handle.stop().await.unwrap_err();
        assert!(
            matches!(err, DanmakuError::RecorderFinished(_)),
            "unexpected {err:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
