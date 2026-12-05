//! An isolated headless Chromium process for the shared preview/export layout code.
//! No Electron, user browser profile, Node runtime, or external page/network is used.
use base64::{Engine, engine::general_purpose::STANDARD};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    process::Stdio,
    sync::{Arc, LazyLock},
    time::Duration,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::{
    net::TcpStream,
    process::{Child, Command},
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message};
use tokio_util::sync::CancellationToken;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
pub struct Browser {
    child: Child,
    profile: tempfile::TempDir,
    socket: Socket,
    seq: u64,
    cancel: CancellationToken,
    media: Option<super::super::graphic_media::ProjectFrames>,
    context: Option<u64>,
    main_frame: Option<String>,
    /// BUG-37：持有全局并发额度到浏览器关闭，限制同时在跑的导出渲染器数量。
    _permit: OwnedSemaphorePermit,
    #[cfg(unix)]
    pgid: u32,
    /// Windows：作业对象句柄按 isize 存储，保证 Browser 仍是 Send——HANDLE 本身是
    /// *mut c_void 且不实现 Send，直接存字段会让所有跨 await 持有 Browser 的
    /// tokio::spawn 报 future not Send（BUG-37）。
    #[cfg(windows)]
    job: isize,
}

/// 同时存活的导出渲染器上限；超过后新导出排队等额度（BUG-37）。
const BROWSER_CONCURRENCY: usize = 2;
static BROWSER_SEMAPHORE: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(BROWSER_CONCURRENCY)));

pub fn executable() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("BILIUP_EDITOR_BROWSER") {
        let path = PathBuf::from(path);
        return path
            .is_file()
            .then_some(path)
            .ok_or("BILIUP_EDITOR_BROWSER 指定的浏览器不存在".into());
    }
    let mut paths = vec![];
    for root in ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"] {
        if let Some(root) = std::env::var_os(root) {
            for suffix in [
                "Google/Chrome/Application/chrome.exe",
                "Microsoft/Edge/Application/msedge.exe",
                "Chromium/Application/chrome.exe",
            ] {
                paths.push(PathBuf::from(&root).join(suffix));
            }
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            for file in [
                "chromium",
                "chromium-browser",
                "google-chrome",
                "google-chrome-stable",
                "chrome.exe",
                "msedge.exe",
            ] {
                paths.push(dir.join(file));
            }
        }
    }
    paths.into_iter().find(|path| path.is_file()).ok_or(
        "工程导出需要 Chromium、Chrome 或 Edge；可通过 BILIUP_EDITOR_BROWSER 指定可执行文件".into(),
    )
}

impl Browser {
    pub async fn launch(cancel: &CancellationToken) -> Result<Self, String> {
        // BUG-37：先占一个全局并发额度；等待期间取消能及时打断，避免排队卡死导出。
        let permit = tokio::select! {
            _ = cancel.cancelled() => return Err("导出已取消".into()),
            p = BROWSER_SEMAPHORE.clone().acquire_owned() => p.map_err(|e| e.to_string())?,
        };
        let profile = tempfile::Builder::new()
            .prefix("biliup-editor-render-")
            .tempdir()
            .map_err(|e| e.to_string())?;
        let mut command = Command::new(executable()?);
        command
            .args([
                "--headless=new",
                "--enable-gpu",
                "--remote-debugging-port=0",
                "--remote-debugging-address=127.0.0.1",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--disable-component-update",
                "--disable-sync",
                "--disable-extensions",
                "--disable-dev-shm-usage",
                "--no-proxy-server",
            ])
            .arg(format!("--user-data-dir={}", profile.path().display()))
            .arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x08000000);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // BUG-37：让浏览器成为新进程组组长，Drop 时 killpg 能把整棵子进程树一起回收，
            // 只 kill 主进程会留下 Chromium 的 GPU/渲染子进程变孤儿。
            command.as_std_mut().process_group(0);
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("启动工程渲染器失败：{e}"))?;
        #[cfg(unix)]
        let pgid = child.id().ok_or("无法获取渲染器进程号")?;
        #[cfg(windows)]
        let job = unsafe { create_kill_on_close_job(&child) }? as isize;
        let connect = async {
            let client = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()
                .map_err(|e| e.to_string())?;
            loop {
                if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                    return Err(format!("工程渲染器提前退出：{status}"));
                }
                if let Ok(text) =
                    tokio::fs::read_to_string(profile.path().join("DevToolsActivePort")).await
                    && let Some(port) = text.lines().next().and_then(|p| p.parse::<u16>().ok())
                {
                    let targets: Value = client
                        .get(format!("http://127.0.0.1:{port}/json/list"))
                        .send()
                        .await
                        .map_err(|e| e.to_string())?
                        .json()
                        .await
                        .map_err(|e| e.to_string())?;
                    if let Some(url) = targets
                        .as_array()
                        .and_then(|pages| pages.iter().find(|p| p["type"] == "page"))
                        .and_then(|page| page["webSocketDebuggerUrl"].as_str())
                    {
                        return tokio_tungstenite::connect_async(url)
                            .await
                            .map(|(socket, _)| socket)
                            .map_err(|e| e.to_string());
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        let socket = tokio::select! {
            _ = cancel.cancelled() => return Err("导出已取消".into()),
            result = tokio::time::timeout(Duration::from_secs(30), connect) => result.map_err(|_| "启动渲染器超时")??,
        };
        let mut browser = Self {
            child,
            profile,
            socket,
            seq: 0,
            cancel: cancel.clone(),
            media: None,
            context: None,
            main_frame: None,
            _permit: permit,
            #[cfg(unix)]
            pgid,
            #[cfg(windows)]
            job,
        };
        browser.call("Page.enable", json!({})).await?;
        browser.main_frame =
            browser.call("Page.getFrameTree", json!({})).await?["frameTree"]["frame"]["id"]
                .as_str()
                .map(str::to_string);
        browser.call("Runtime.enable", json!({})).await?;
        browser
            .call(
                "Runtime.addBinding",
                json!({"name":"__biliup_graphic_media"}),
            )
            .await?;
        // Block requests at the protocol level as well as the page CSP. Only embedded data is drawn.
        browser
            .call("Fetch.enable", json!({"patterns":[{"urlPattern":"*"}]}))
            .await?;
        // A synthetic secure origin enables WebGPU without contacting a server or disabling security.
        browser
            .call(
                "Page.navigate",
                json!({"url":"https://biliup-editor.invalid/"}),
            )
            .await?;
        browser.eval("new Promise(resolve => document.readyState === 'complete' ? resolve(true) : window.addEventListener('load', () => resolve(true), {once:true}))").await?;
        browser
            .call(
                "Emulation.setDefaultBackgroundColorOverride",
                json!({"color":{"r":0,"g":0,"b":0,"a":0}}),
            )
            .await?;
        browser
            .eval(include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../resources/editor/export-runtime.js"
            )))
            .await?;
        Ok(browser)
    }

    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.seq += 1;
        let id = self.seq;
        self.socket
            .send(Message::Text(
                json!({"id":id,"method":method,"params":params})
                    .to_string()
                    .into(),
            ))
            .await
            .map_err(|e| e.to_string())?;
        let receive = async {
            let mut media_requests = 0;
            while let Some(message) = self.socket.next().await {
                let message = message.map_err(|e| e.to_string())?;
                let Message::Text(message) = message else {
                    continue;
                };
                let value: Value = serde_json::from_str(&message).map_err(|e| e.to_string())?;
                if value["method"] == "Runtime.executionContextCreated" {
                    let context = &value["params"]["context"];
                    if context["origin"] == "https://biliup-editor.invalid"
                        && context["auxData"]["isDefault"] == true
                        && context["auxData"]["frameId"].as_str() == self.main_frame.as_deref()
                    {
                        self.context = context["id"].as_u64();
                    }
                } else if value["method"] == "Runtime.bindingCalled"
                    && value["params"]["name"] == "__biliup_graphic_media"
                {
                    if self.context.is_none()
                        || value["params"]["executionContextId"].as_u64() != self.context
                    {
                        continue;
                    }
                    let Some(payload) = value["params"]["payload"]
                        .as_str()
                        .filter(|s| s.len() <= 2048)
                    else {
                        continue;
                    };
                    let Ok(payload) = serde_json::from_str::<Value>(payload) else {
                        continue;
                    };
                    let Some(seq) = payload["seq"]
                        .as_u64()
                        .filter(|v| *v <= 9_007_199_254_740_991)
                    else {
                        continue;
                    };
                    media_requests += 1;
                    let result = async {
                        if media_requests > 64 {
                            return Err("单帧请求的素材数量超过限制".to_string());
                        }
                        let request: super::super::graphic_media::Request =
                            serde_json::from_value(payload["request"].clone())
                                .map_err(|_| "图形素材请求无效")?;
                        let media = self.media.as_ref().ok_or("此图形没有关联工程素材")?;
                        media.picture(&request, &self.cancel).await
                    }
                    .await;
                    let reply = match result {
                        Ok(p) => {
                            json!({"bytes":STANDARD.encode(p.bytes.as_slice()),"type":p.mime,"width":p.width,"height":p.height})
                        }
                        Err(error) => json!({"error":error}),
                    };
                    self.seq += 1;
                    self.socket.send(Message::Text(json!({"id":self.seq,"method":"Runtime.evaluate","params":{"expression":format!("BiliupExport.graphicMediaReply({seq},{reply})"),"awaitPromise":false,"returnByValue":true}}).to_string().into())).await.map_err(|e|e.to_string())?;
                } else if value["method"] == "Fetch.requestPaused" {
                    self.seq += 1;
                    let request = &value["params"];
                    let (method, params) = if request["request"]["url"]
                        == "https://biliup-editor.invalid/"
                        && request["resourceType"] == "Document"
                    {
                        (
                            "Fetch.fulfillRequest",
                            json!({"requestId":request["requestId"],"responseCode":200,"responseHeaders":[{"name":"Content-Type","value":"text/html; charset=utf-8"}],"body":STANDARD.encode("<!doctype html><html><head></head><body></body></html>")}),
                        )
                    } else {
                        (
                            "Fetch.failRequest",
                            json!({"requestId":request["requestId"],"errorReason":"BlockedByClient"}),
                        )
                    };
                    self.socket
                        .send(Message::Text(
                            json!({"id":self.seq,"method":method,"params":params})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .map_err(|e| e.to_string())?;
                } else if value["id"] == id {
                    if !value["error"].is_null() {
                        return Err(format!("渲染器命令失败：{}", value["error"]));
                    }
                    return Ok(value["result"].clone());
                }
            }
            Err("工程渲染器已断开".into())
        };
        let cancel = self.cancel.clone();
        tokio::select! {
            _ = cancel.cancelled() => Err("导出已取消".into()),
            result = tokio::time::timeout(Duration::from_secs(60), receive) => result.map_err(|_| "工程渲染器无响应".to_string())?,
        }
    }

    pub async fn eval(&mut self, expression: &str) -> Result<Value, String> {
        let value = self
            .call(
                "Runtime.evaluate",
                json!({"expression":expression,"awaitPromise":true,"returnByValue":true}),
            )
            .await?;
        if !value["exceptionDetails"].is_null() {
            return Err(value["exceptionDetails"]["exception"]["description"]
                .as_str()
                .unwrap_or("工程渲染计算失败")
                .into());
        }
        Ok(value["result"]["value"].clone())
    }

    pub async fn viewport(&mut self, width: u32, height: u32) -> Result<(), String> {
        self.call(
            "Emulation.setDeviceMetricsOverride",
            json!({"width":width,"height":height,"deviceScaleFactor":1,"mobile":false}),
        )
        .await?;
        Ok(())
    }
    pub fn media(&mut self, project: &Value, paths: &std::collections::BTreeMap<String, String>) {
        self.media = Some(super::super::graphic_media::ProjectFrames::new(
            project, paths,
        ));
    }

    pub async fn png(&mut self) -> Result<Vec<u8>, String> {
        let value = self
            .call(
                "Page.captureScreenshot",
                json!({"format":"png","fromSurface":true,"captureBeyondViewport":false}),
            )
            .await?;
        STANDARD
            .decode(value["data"].as_str().ok_or("渲染器未返回图像")?)
            .map_err(|e| e.to_string())
    }
    pub async fn jpeg(&mut self) -> Result<Vec<u8>, String> {
        let value=self.call("Page.captureScreenshot",json!({"format":"jpeg","quality":85,"fromSurface":true,"captureBeyondViewport":false})).await?;
        STANDARD
            .decode(value["data"].as_str().ok_or("渲染器未返回图像")?)
            .map_err(|e| e.to_string())
    }

    pub async fn transparent_png(&mut self) -> Result<Vec<u8>, String> {
        self.call(
            "Emulation.setDefaultBackgroundColorOverride",
            json!({"color":{"r":0,"g":0,"b":0,"a":0}}),
        )
        .await?;
        let result = self.png().await;
        self.call("Emulation.setDefaultBackgroundColorOverride", json!({}))
            .await?;
        result
    }

    pub async fn close(mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        // Browser 实现了 Drop，不能把 profile 移出结构体；就地删除目录，
        // TempDir 随后的 Drop 会因目录已不存在而无害失败（BUG-37）。
        let profile = self.profile.path().to_path_buf();
        let _ = tokio::fs::remove_dir_all(&profile).await;
    }
}

/// Windows：把浏览器进程放进带 KILL_ON_JOB_CLOSE 的作业对象。关闭最后一个作业句柄时，
/// Windows 会终止作业内所有进程——Chromium 的子进程树随之一起回收（BUG-37）。
#[cfg(windows)]
unsafe fn create_kill_on_close_job(
    child: &Child,
) -> Result<windows_sys::Win32::Foundation::HANDLE, String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
    if job.is_null() {
        return Err(format!(
            "创建渲染器作业对象失败：{}",
            std::io::Error::last_os_error()
        ));
    }
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let ok = SetInformationJobObject(
        job,
        JobObjectExtendedLimitInformation,
        &info as *const _ as *const core::ffi::c_void,
        std::mem::size_of_val(&info) as u32,
    );
    if ok == 0 {
        CloseHandle(job);
        return Err(format!(
            "设置渲染器作业对象失败：{}",
            std::io::Error::last_os_error()
        ));
    }
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };
    // tokio::process::Child 在 Windows 上不实现 AsRawHandle，用 pid 打开进程句柄。
    let pid = child.id().ok_or("无法获取渲染器进程号")?;
    let handle = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
    if handle.is_null() {
        CloseHandle(job);
        return Err(format!(
            "打开渲染器进程失败：{}",
            std::io::Error::last_os_error()
        ));
    }
    let ok = AssignProcessToJobObject(job, handle);
    // 作业对象自己持有进程引用，这里打开的句柄用完即关，避免泄漏。
    CloseHandle(handle);
    if ok == 0 {
        CloseHandle(job);
        return Err(format!(
            "把渲染器加入作业对象失败：{}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(job)
}

impl Drop for Browser {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            if self.pgid > 0 {
                // process_group(0) 让 pgid == 浏览器主进程号；killpg 连同所有子进程回收，
                // 只 kill 主进程会留下 Chromium 的 GPU/渲染子进程变孤儿（BUG-37）。
                libc::killpg(self.pgid as i32, libc::SIGKILL);
            }
        }
        #[cfg(windows)]
        unsafe {
            if self.job != 0 {
                // KILL_ON_JOB_CLOSE：关闭最后一个作业句柄即终止作业内所有进程（BUG-37）。
                windows_sys::Win32::Foundation::CloseHandle(
                    self.job as windows_sys::Win32::Foundation::HANDLE,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 全局浏览器并发闸门必须有上限且可释放（BUG-37）
    #[tokio::test]
    async fn browser_semaphore_bounds_concurrency() {
        let mut held = Vec::new();
        for _ in 0..BROWSER_CONCURRENCY {
            held.push(
                tokio::time::timeout(
                    Duration::from_secs(1),
                    BROWSER_SEMAPHORE.clone().acquire_owned(),
                )
                .await
                .expect("闸门应可获取")
                .expect("闸门未关闭"),
            );
        }
        assert!(BROWSER_SEMAPHORE.try_acquire().is_err(), "超过上限应被拒绝");
        drop(held);
        assert!(BROWSER_SEMAPHORE.try_acquire().is_ok(), "释放后应可再获取");
    }
}
