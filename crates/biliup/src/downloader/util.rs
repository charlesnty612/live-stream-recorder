use crate::downloader::index_tap::IndexTap;
use chrono::format::{Item, StrftimeItems};
use chrono::{DateTime, Local};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use std::time::Duration;
use tokio::sync::Notify;
use tracing::{info, warn};

pub type CallbackFn<'a> = Box<dyn FnMut(&str) + Send + Sync + 'a>;

/// 「一个媒体数据都没有」的流该如何处理。
///
/// 两种调用方要的结论不同，所以把选择显式化，而不是让解析器替所有人决定：
///
/// - [`EmptyStreamPolicy::Error`]：录制链路。连接在 FLV 文件头之后就断了，
///   可能是磁盘满 / CDN 出错 / 地址不对。当成「主播下播」会引发 0 延迟空转重试，
///   而且只含文件头的空分段不该进上传与后处理，所以报错 + 丢弃空分段。
/// - [`EmptyStreamPolicy::KeepFile`]：Python API（`stream_gears`）。沿用上游语义：
///   下载成功、产出只含文件头的文件、并触发完成回调。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EmptyStreamPolicy {
    /// 零媒体的流算错误；只含文件头的空分段丢弃（不落盘、不触发完成回调）。
    #[default]
    Error,
    /// 零媒体的流算正常结束；空分段保留（改名并触发完成回调）。
    KeepFile,
}

/// 已写盘字节的原子累计，供录制线程之外（如 Web 接口）读取实时速率。
///
/// 写盘路径上只做一次 `fetch_add` 和一次原子读：不 await、不会失败，
/// 因此不改变录制的任何控制流。有人通过 [`ByteCounter::watch`] 等新数据时才顺带
/// 唤醒它们（这时才会碰 [`Notify`] 内部的锁），没人等时不加锁。
/// `Clone` 得到的是同一计数器的另一个句柄。
#[derive(Debug, Clone, Default)]
pub struct ByteCounter(Arc<CounterInner>);

#[derive(Debug, Default)]
struct CounterInner {
    total: AtomicU64,
    watchers: AtomicUsize,
    grown: Notify,
}

impl ByteCounter {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn add(&self, bytes: u64) {
        // 与 `ByteWatch::grown_since` 的「先登记再读总数」配对，两边都用 SeqCst，
        // 保证等待方要么读到新总数、要么被这里唤醒
        self.0.total.fetch_add(bytes, Ordering::SeqCst);
        if self.0.watchers.load(Ordering::SeqCst) > 0 {
            self.0.grown.notify_waiters();
        }
    }

    pub fn total(&self) -> u64 {
        self.0.total.load(Ordering::Relaxed)
    }

    /// 订阅「又写了新数据」的通知（DVR 回看跟随正在写的分段时用）。
    pub fn watch(&self) -> ByteWatch {
        self.0.watchers.fetch_add(1, Ordering::SeqCst);
        ByteWatch(self.0.clone())
    }
}

/// [`ByteCounter::watch`] 的句柄，drop 时退订。
#[derive(Debug)]
pub struct ByteWatch(Arc<CounterInner>);

impl ByteWatch {
    /// 等到累计字节数超过 `seen`，返回新的累计值；已经超过就立即返回。
    pub async fn grown_since(&self, seen: u64) -> u64 {
        loop {
            let notified = self.0.grown.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let total = self.0.total.load(Ordering::SeqCst);
            if total > seen {
                return total;
            }
            notified.await;
        }
    }

    pub fn total(&self) -> u64 {
        self.0.total.load(Ordering::Relaxed)
    }
}

impl Drop for ByteWatch {
    fn drop(&mut self) {
        self.0.watchers.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Debug)]
pub enum Segment {
    Time(Duration, Duration),
    Size(u64, u64),
    Never,
}

#[derive(Debug, Clone)]
pub struct Segmentable {
    time: Time,
    size: Size,
}

#[derive(Debug, Clone)]
struct Time {
    expected: Option<Duration>,
    start: Duration,
    current: Duration,
}

#[derive(Debug, Clone)]
struct Size {
    expected: Option<u64>,
    current: u64,
}

impl Segmentable {
    pub fn new(expected_time: Option<Duration>, expected_size: Option<u64>) -> Self {
        Self {
            time: Time {
                expected: expected_time,
                start: Duration::ZERO,
                current: Duration::ZERO,
            },
            size: Size {
                expected: expected_size,
                current: 0,
            },
        }
    }

    /// 检查是否需要分割 - 只要时间或大小任一条件满足就返回 true
    pub fn needed(&self) -> bool {
        let time_exceeded = self.time_needed();
        let size_exceeded = self.size_needed();
        let result = time_exceeded || size_exceeded;

        // 添加调试信息
        if result {
            self.log_segmentation_reason(time_exceeded, size_exceeded);
        }

        result
    }

    fn elapsed_time(&self) -> Duration {
        self.time.current.saturating_sub(self.time.start)
    }

    /// 检查单独的时间条件
    pub fn time_needed(&self) -> bool {
        if let Some(expected_time) = self.time.expected {
            self.elapsed_time() >= expected_time
        } else {
            false
        }
    }

    /// 检查单独的大小条件
    pub fn size_needed(&self) -> bool {
        if let Some(expected_size) = self.size.expected {
            self.size.current >= expected_size
        } else {
            false
        }
    }

    /// 记录分割原因的调试信息
    fn log_segmentation_reason(&self, time_exceeded: bool, size_exceeded: bool) {
        match (time_exceeded, size_exceeded) {
            (true, true) => {
                tracing::info!(
                    "Segmentation needed: Both time ({:?} >= {:?}) and size ({} >= {}) conditions met",
                    self.elapsed_time(),
                    self.time.expected.unwrap(),
                    self.size.current,
                    self.size.expected.unwrap()
                );
            }
            (true, false) => {
                tracing::info!(
                    "Segmentation needed: Time condition met ({:?} >= {:?})",
                    self.elapsed_time(),
                    self.time.expected.unwrap()
                );
            }
            (false, true) => {
                tracing::info!(
                    "Segmentation needed: Size condition met ({} >= {})",
                    self.size.current,
                    self.size.expected.unwrap()
                );
            }
            (false, false) => {} // 不应该到达这里，因为只有在需要分割时才调用
        }
    }

    /// 获取分割原因的描述
    pub fn get_segment_reason(&self) -> String {
        let time_exceeded = self.time_needed();
        let size_exceeded = self.size_needed();

        match (time_exceeded, size_exceeded) {
            (true, true) => "Time and size limits reached".to_string(),
            (true, false) => "Time limit reached".to_string(),
            (false, true) => "Size limit reached".to_string(),
            (false, false) => "No segmentation needed".to_string(),
        }
    }

    pub fn increase_time(&mut self, number: Duration) {
        self.time.current += number
    }

    pub fn set_time_position(&mut self, number: Duration) {
        self.time.current = number
    }

    pub fn set_start_time(&mut self, number: Duration) {
        self.time.start = number
    }

    pub fn increase_size(&mut self, number: u64) {
        self.size.current += number
    }

    pub fn set_size_position(&mut self, number: u64) {
        self.size.current = number
    }

    /// 重置计数器，通常在创建新分割后调用
    pub fn reset(&mut self) {
        self.size.current = 0;
        self.time.start = self.time.current; // 保持当前时间位置，但重置起始点
    }

    /// 完全重置所有状态
    pub fn full_reset(&mut self) {
        self.size.current = 0;
        self.time.current = Duration::ZERO;
        self.time.start = Duration::ZERO;
    }

    /// 格式化进度信息的通用方法
    fn format_progress<T>(
        label: &str,
        current: T,
        expected: Option<T>,
        unit: &str,
        format_fn: impl Fn(T) -> String,
    ) -> String
    where
        T: Copy + Into<f64>,
    {
        if let Some(expected_val) = expected {
            let current_f64 = current.into();
            let expected_f64 = expected_val.into();
            let percentage = (current_f64 / expected_f64 * 100.0).min(100.0);
            format!(
                "{}: {}/{} {} ({:.1}%)",
                label,
                format_fn(current),
                format_fn(expected_val),
                unit,
                percentage
            )
        } else {
            format!("{}: No limit", label)
        }
    }

    /// 获取当前状态信息
    pub fn get_status(&self) -> String {
        let time_info = Self::format_progress(
            "Time",
            self.elapsed_time().as_secs_f64(),
            self.time.expected.map(|d| d.as_secs_f64()),
            "s",
            |t| format!("{:.1}", t),
        );

        let size_info = Self::format_progress(
            "Size",
            self.size.current as f64,
            self.size.expected.map(|s| s as f64),
            "bytes",
            |s| format!("{}", s as u64),
        );

        format!("{}, {}", time_info, size_info)
    }
}

impl Default for Segmentable {
    fn default() -> Self {
        Segmentable {
            time: Time {
                expected: None,
                start: Duration::ZERO,
                current: Duration::ZERO,
            },
            size: Size {
                expected: None,
                current: 0,
            },
        }
    }
}

pub struct LifecycleFile<'a> {
    pub fmt_file_name: String,
    pub file_name: String,
    pub path: PathBuf,
    pub hook: CallbackFn<'a>,
    /// 每个分段文件 [`Self::create`] 时调用，参数是带 `.part` 的临时路径。
    pub start_hook: Option<CallbackFn<'a>>,
    pub extension: &'static str,
    /// 写入这一系列分段文件的字节累计（跨分段，不随 `create_new` 归零）。
    pub bytes_written: ByteCounter,
    /// 关键帧索引旁路：写盘处把每个分段写了什么交给索引任务，见 [`IndexTap`]。
    pub index: Option<IndexTap>,
}

impl<'a> LifecycleFile<'a> {
    pub fn new(fmt_file_name: &str, extension: &'static str) -> Self {
        Self::with_hook(fmt_file_name, extension, |_| {})
    }

    pub fn with_hook<F>(fmt_file_name: &str, extension: &'static str, hook: F) -> Self
    where
        F: FnMut(&str) + Send + Sync + 'a,
    {
        Self {
            fmt_file_name: fmt_file_name.to_string(),
            file_name: "".to_string(),
            path: Default::default(),
            hook: Box::new(hook),
            start_hook: None,
            extension,
            bytes_written: ByteCounter::new(),
            index: None,
        }
    }

    /// 开始写每个分段文件时回调（参数为 `.part` 临时路径）。
    ///
    /// hook 在文件**实际创建之后**才触发（由 [`FlvFile`](crate::downloader::flv_writer::FlvFile)
    /// / [`TsFile`](crate::downloader::hls::TsFile) 在 `File::create` 成功后调
    /// [`Self::notify_start`] 触发），回调里 `stat`/`open` 这个路径一定能找到文件。
    /// 以前 hook 在 `create()` 里、建文件之前就触发，回调拿到的是还不存在的路径（M4）。
    pub fn with_start_hook<F>(mut self, hook: F) -> Self
    where
        F: FnMut(&str) + Send + Sync + 'a,
    {
        self.start_hook = Some(Box::new(hook));
        self
    }

    /// 分段文件已经实际创建好之后，触发 `start_hook`（参数为 `.part` 临时路径）。
    ///
    /// 只由 `FlvFile` / `TsFile` 在真正建好文件后调用；直接调 [`Self::create`] 的
    /// 调用方（只做定名 + 探盘，不建文件）不会触发——hook 触发时文件一定已存在。
    pub fn notify_start(&mut self) {
        if let Some(hook) = self.start_hook.as_mut() {
            hook(&self.path.to_string_lossy());
        }
    }

    /// 让写盘字节累计到调用方持有的计数器上（例如按录制任务汇总速率）。
    pub fn with_counter(mut self, counter: ByteCounter) -> Self {
        self.bytes_written = counter;
        self
    }

    /// 边写边建关键帧索引，见 [`IndexTap`]。
    pub fn with_index_tap(mut self, index: Option<IndexTap>) -> Self {
        self.index = index;
        self
    }

    pub fn create(&mut self) -> Result<&Path, std::io::Error> {
        self.create_with_space_probe(available_space)
    }

    /// 同 [`Self::create`]，但磁盘可用空间可注入（测试用）。
    ///
    /// 硬底线在**每个分段创建前**检查，而不是只在整场录制开始前查一次：分段切分
    /// （按时间或体积）发生在下载器内部，开录时的剩余空间足够不代表下一次切段还够。
    /// 低于底线时直接失败，交给上层按错误处理，不在写盘写到一半时才发现盘满。
    pub fn create_with_space_probe(
        &mut self,
        available: impl FnOnce(&Path) -> std::io::Result<u64>,
    ) -> Result<&Path, std::io::Error> {
        // 构建最终文件名。模板只展开到秒：同一秒内切出的第二个分段、以及模板里不含
        // 时间占位符时，每一段都会撞名，而 `File::create` 会直接截断同名文件。
        // 这里按「存在即 +1」给出唯一基名，最多 10000 次，和 `Recorder::generate_filename_in` 同一策略。
        let base = format_filename(&self.fmt_file_name);
        let mut candidate = base.clone();
        let mut attempt = 0u32;
        while attempt < 10_000 {
            if !record_path_exists(&candidate, self.extension) {
                break;
            }
            attempt += 1;
            candidate = format!("{base}_{attempt}");
        }
        if attempt >= 10_000 {
            candidate = format!("{base}_{}", std::process::id());
        }
        self.file_name = format!("{}.{}", candidate, self.extension);

        // 临时文件 = 最终文件名 + `.part`。不能用 `PathBuf::set_extension`：
        // 基名里带点（`Mr.Beast`）时它会把最后一个点之后整段截掉。
        self.path = PathBuf::from(format!("{}.part", self.file_name));

        // 确保父目录存在
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                describe_disk_error(&format!("创建目录 {}", parent.display()), error)
            })?;
            // 相对文件名（没有父目录层）时 `parent` 是空路径，改为探测当前目录
            let probe_dir = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            ensure_recording_space_with(probe_dir, available)?;
        }

        info!("Save to {}", self.path.display());
        Ok(self.path.as_path())
    }

    /// 去掉 `.part` 后缀并触发钩子。
    ///
    /// 失败必须返回给调用方：以前只打一条日志，分段留在 `.part` 里，用户以为录下来了，
    /// 实际上既没进上传也没进后处理。Windows 上目标已存在时 `rename` 会直接失败
    /// （不像 Linux 会覆盖），所以先找唯一目标名，绝不覆盖已有分段。
    pub fn rename(&mut self) -> std::io::Result<()> {
        let suffix = format!(".{}", self.extension);
        let base = self
            .file_name
            .strip_suffix(&suffix)
            .unwrap_or(&self.file_name)
            .to_string();
        let mut target = PathBuf::from(&self.file_name);
        let mut attempt = 0u32;
        while target.exists() {
            attempt += 1;
            if attempt > 10_000 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!(
                        "无法为 {} 找到不重名的目标（已尝试 10000 次）",
                        self.file_name
                    ),
                ));
            }
            target = PathBuf::from(format!("{base}_{attempt}{suffix}"));
        }
        fs::rename(&self.path, &target).map_err(|e| {
            std::io::Error::new(
                e.kind(),
                format!(
                    "rename {} -> {}: {e}",
                    self.path.display(),
                    target.display()
                ),
            )
        })?;
        self.file_name = target.to_string_lossy().into_owned();
        (self.hook)(&self.file_name);
        Ok(())
    }

    /// 结束当前分段：先把 `writer` 缓冲的数据写进文件并检查错误，再去掉 `.part` 后缀、触发钩子，
    /// 钩子（上传、`FileValidator`）看到的文件大小即最终大小。
    ///
    /// flush 失败（如盘满）时，已经写进文件的部分照常改名交给钩子，不留下没人处理的 `.part`；
    /// 错误返回给调用方。改名失败也返回错误——静默丢分段比报错严重得多。
    pub fn finish(&mut self, writer: &mut impl Write) -> std::io::Result<()> {
        let flushed = writer
            .flush()
            .map_err(|error| describe_disk_error(&format!("flush {}", self.path.display()), error));
        let renamed = self.rename();
        match (flushed, renamed) {
            (Err(e), _) => Err(e),
            (Ok(()), Err(e)) => Err(e),
            (Ok(()), Ok(())) => Ok(()),
        }
    }
}

/// 这一段基名在磁盘上是否已经有主：成品或还没改名的 `.part` 都算。
fn record_path_exists(base: &str, extension: &str) -> bool {
    Path::new(&format!("{base}.{extension}")).exists()
        || Path::new(&format!("{base}.{extension}.part")).exists()
}

/// 磁盘满的判定：Unix `ENOSPC`；Windows `ERROR_DISK_FULL` / `ERROR_HANDLE_DISK_FULL`。
/// 没有 errno 的实现再退回错误文案匹配。
///
/// 沿 `source()` 链一路找：[`describe_disk_error`] 包装过的错误原始 errno 藏在链里，
/// 只看最外层 `raw_os_error()` 会漏掉（M7）。
pub fn is_disk_full(error: &std::io::Error) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(err) = current {
        if let Some(io_err) = err.downcast_ref::<std::io::Error>()
            && let Some(errno) = io_err.raw_os_error()
        {
            #[cfg(unix)]
            if errno == 28 {
                return true;
            }
            #[cfg(windows)]
            if errno == 112 || errno == 39 {
                return true;
            }
        }
        current = err.source();
    }
    matches!(error.kind(), std::io::ErrorKind::StorageFull)
        || error.to_string().to_ascii_lowercase().contains("no space")
}

/// 写盘错误的上下文包装：原始错误留在 `source()` 链里，`raw_os_error()` 不丢。
///
/// 以前用 `io::Error::new(kind, format!(...))` 新建错误，原始 errno 被丢掉，
/// 下游按 errno 判磁盘满时对包装过的错误失效（M7）。`kind` 与 message 都保持原样，
/// 调用方的重试逻辑不受影响。
#[derive(Debug)]
struct DiskErrorContext {
    context: String,
    source: std::io::Error,
}

impl std::fmt::Display for DiskErrorContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.context, self.source)
    }
}

impl std::error::Error for DiskErrorContext {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// 给写盘错误补上中文说明：磁盘满时说清楚是空间不足，
/// 而不是让用户对着 `os error 112` 猜。错误类型保持原样，调用方的重试逻辑不受影响。
pub fn describe_disk_error(context: &str, error: std::io::Error) -> std::io::Error {
    let kind = error.kind();
    let context = if is_disk_full(&error) {
        format!("磁盘空间不足（{context}）")
    } else {
        context.to_string()
    };
    std::io::Error::new(
        kind,
        DiskErrorContext {
            context,
            source: error,
        },
    )
}

/// 录制写盘要求的最低可用空间：低于它就不开始新分段，而不是写到一半才发现盘满。
///
/// 这是**非破坏性**硬底线：只阻止继续写盘，不删除任何已有录像。自动删除旧分段仍只由
/// 用户配置的 `min_free_space` 水位决定（见 `retention::enforce_free_space`）。
pub const MIN_FREE_RECORDING_BYTES: u64 = 512 * 1024 * 1024;

/// 开始一个分段前检查磁盘空间。查询失败（权限、非本地盘等）不拦录制。
pub fn ensure_recording_space(dir: &Path) -> io::Result<()> {
    ensure_recording_space_with(dir, available_space)
}

fn ensure_recording_space_with(
    dir: &Path,
    available: impl FnOnce(&Path) -> io::Result<u64>,
) -> io::Result<()> {
    match available(dir) {
        Ok(bytes) if bytes < MIN_FREE_RECORDING_BYTES => Err(io::Error::new(
            io::ErrorKind::StorageFull,
            format!(
                "磁盘可用空间只剩 {} MiB，低于录制所需的 {} MiB",
                bytes / 1024 / 1024,
                MIN_FREE_RECORDING_BYTES / 1024 / 1024
            ),
        )),
        _ => Ok(()),
    }
}

/// 目录所在磁盘对当前用户可用的字节数。
#[cfg(unix)]
pub fn available_space(dir: &Path) -> io::Result<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c_path = CString::new(dir.as_os_str().as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: c_path 是以 NUL 结尾的路径，stat 是足够大的输出缓冲
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[allow(clippy::unnecessary_cast)]
    Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

/// 目录所在磁盘对当前用户可用的字节数。
#[cfg(windows)]
pub fn available_space(dir: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            directory: *const u16,
            free_to_caller: *mut u64,
            total: *mut u64,
            total_free: *mut u64,
        ) -> i32;
    }
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free_to_caller = 0u64;
    // SAFETY: wide 以 NUL 结尾；不需要的输出参数传空指针是 API 允许的
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_to_caller,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(free_to_caller)
}

#[cfg(not(any(unix, windows)))]
pub fn available_space(_dir: &Path) -> io::Result<u64> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

pub fn format_filename(file_name: &str) -> String {
    format_template(&Local::now(), file_name)
}

/// 用 strftime 模板格式化时间，非法占位符不 panic。
///
/// chrono 的 `format(...).to_string()` 遇到无法识别的占位符（`%Q`、行尾单个 `%`）会直接 panic，
/// 而这个模板来自用户配置。这里先扫一遍 `StrftimeItems`：有 `Item::Error` 就按字面量输出
/// （`%` 转义成 `%%`），至少还能继续录制，同时打一条 warn。
pub fn format_template<Tz>(date: &DateTime<Tz>, template: &str) -> String
where
    Tz: chrono::TimeZone,
    Tz::Offset: std::fmt::Display,
{
    if has_invalid_strftime_item(template) {
        warn!(
            template,
            "时间模板含非法占位符，本次按字面量输出（请检查 %Q 或行尾单个 % 之类的写法）"
        );
        return date.format(&escape_percent(template)).to_string();
    }
    date.format(template).to_string()
}

/// 校验用户填写的文件名模板能否被 chrono 展开。返回的文案直接展示给用户。
pub fn validate_filename_template(template: &str) -> Result<(), String> {
    if has_invalid_strftime_item(template) {
        Err("文件名模板里的时间占位符无效（例如 %Q 或行尾单个 %）。\
可用写法如 %Y-%m-%dT%H_%M_%S；要输出字面量 % 请写 %%"
            .to_string())
    } else {
        Ok(())
    }
}

fn has_invalid_strftime_item(template: &str) -> bool {
    StrftimeItems::new(template).any(|item| matches!(item, Item::Error))
}

fn escape_percent(template: &str) -> String {
    template.replace('%', "%%")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    #[test]
    fn it_works() -> Result<(), Box<dyn std::error::Error>> {
        let mut p = PathBuf::from("/feel/the");

        p.set_extension("force");
        assert_eq!(Path::new("/feel/the.force"), p.as_path());

        p.set_extension("");
        assert_eq!(Path::new("/feel/the"), p.as_path());

        Ok(())
    }

    #[test]
    fn byte_counter_clones_share_one_total() {
        let counter = ByteCounter::new();
        let handle = counter.clone();
        counter.add(10);
        handle.add(5);
        assert_eq!(counter.total(), 15);
        assert_eq!(handle.total(), 15);

        let file = LifecycleFile::new("x", "flv").with_counter(counter.clone());
        file.bytes_written.add(1);
        assert_eq!(counter.total(), 16);
    }

    /// 低于硬底线时不创建分段、不触发 `start_hook`，并给出可识别的磁盘满错误。
    #[test]
    fn a_new_segment_is_rejected_before_the_hard_floor() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let temp = tempfile::tempdir().unwrap();
        let started = Arc::new(AtomicBool::new(false));
        let started_by_hook = Arc::clone(&started);
        let template = temp.path().join("segment").to_string_lossy().into_owned();
        let mut file = LifecycleFile::new(&template, "flv")
            .with_start_hook(move |_| started_by_hook.store(true, Ordering::SeqCst));

        let error = file
            .create_with_space_probe(|_| Ok(MIN_FREE_RECORDING_BYTES - 1))
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::StorageFull);
        assert!(!started.load(Ordering::SeqCst));
        assert!(!file.path.exists());
    }

    /// 探测本身失败（权限、非本地盘）不能拦录制，沿用「查不到就放行」。
    #[test]
    fn a_space_probe_failure_does_not_block_a_segment() {
        let temp = tempfile::tempdir().unwrap();
        let template = temp.path().join("segment").to_string_lossy().into_owned();
        let mut file = LifecycleFile::new(&template, "flv");
        file.create_with_space_probe(|_| {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        })
        .unwrap();
        assert_eq!(file.path.extension().unwrap(), "part");
    }

    #[tokio::test]
    async fn byte_watch_wakes_on_growth_and_unsubscribes_on_drop() {
        let counter = ByteCounter::new();
        counter.add(3);
        let watch = counter.watch();
        assert_eq!(watch.grown_since(0).await, 3);

        let writer = counter.clone();
        let waiter = tokio::spawn(async move { watch.grown_since(3).await });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        writer.add(4);
        let total = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("add 之后应当被唤醒")
            .unwrap();
        assert_eq!(total, 7);
        assert_eq!(counter.0.watchers.load(Ordering::SeqCst), 0);

        let watch = counter.watch();
        let waiter = tokio::spawn(async move { watch.grown_since(10).await });
        writer.add(2);
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished(), "还没超过给定的门槛");
        writer.add(2);
        let total = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(total, 11);
    }

    /// flush 失败时不再静默：错误返回给调用方，已写入的部分照常改名交给钩子。
    #[test]
    fn finish_reports_a_failed_flush_and_still_hands_the_file_over() {
        struct FullDisk;
        impl std::io::Write for FullDisk {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::StorageFull.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::ErrorKind::StorageFull.into())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let hooked: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let mut file = LifecycleFile::with_hook(dir.path().join("rec").to_str().unwrap(), "flv", {
            let hooked = hooked.clone();
            move |name: &str| hooked.lock().unwrap().push(name.to_string())
        });
        let part = file.create().unwrap().to_path_buf();
        fs::write(&part, b"FLV").unwrap();

        let err = file.finish(&mut FullDisk).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::StorageFull);
        assert!(err.to_string().contains("rec.flv.part"), "{err}");
        assert!(!part.exists());
        assert_eq!(*hooked.lock().unwrap(), vec![file.file_name.clone()]);
        assert_eq!(fs::read(&file.file_name).unwrap(), b"FLV");
    }

    /// 包装过的磁盘满错误仍能按 errno 认出来：原始错误留在 `source()` 链里（M7）。
    ///
    /// `28` 是 Unix 的 ENOSPC；Windows 的磁盘满 errno 是 112/39，所以这条只在 Unix 跑。
    #[cfg(unix)]
    #[test]
    fn a_wrapped_disk_full_error_keeps_its_errno_in_the_source_chain() {
        use std::error::Error as _;
        let raw = std::io::Error::from_raw_os_error(28);
        let wrapped = describe_disk_error("flush /tmp/rec.flv.part", raw);
        assert_eq!(wrapped.kind(), std::io::ErrorKind::StorageFull);
        assert!(is_disk_full(&wrapped), "{wrapped}");
        assert!(wrapped.to_string().contains("磁盘空间不足"), "{wrapped}");
        assert!(wrapped.to_string().contains("rec.flv.part"), "{wrapped}");
        // 链里能找到原始 errno
        let mut found_raw = false;
        let mut current = wrapped.source();
        while let Some(err) = current {
            if let Some(io_err) = err.downcast_ref::<std::io::Error>()
                && io_err.raw_os_error() == Some(28)
            {
                found_raw = true;
            }
            current = err.source();
        }
        assert!(found_raw, "source 链里应当保留原始 ENOSPC 错误");
        // 非磁盘满的错误包装后仍不是磁盘满
        let other = describe_disk_error("flush x", std::io::Error::from_raw_os_error(13));
        assert!(!is_disk_full(&other), "{other}");
    }

    /// 平台无关版本：包装后 kind / 文案 / source 链都保留（M7）。
    /// Windows 的磁盘满 errno 是 112/39，不能像 Unix 那样直接构造 28，这里只校验
    /// `ErrorKind::StorageFull` 这条各平台都成立的路径。
    #[test]
    fn a_wrapped_disk_full_error_keeps_kind_and_context() {
        let raw = std::io::Error::new(std::io::ErrorKind::StorageFull, "no space left on device");
        let wrapped = describe_disk_error("flush rec.flv.part", raw);
        assert_eq!(wrapped.kind(), std::io::ErrorKind::StorageFull);
        assert!(is_disk_full(&wrapped), "{wrapped}");
        assert!(wrapped.to_string().contains("磁盘空间不足"), "{wrapped}");
        assert!(wrapped.to_string().contains("rec.flv.part"), "{wrapped}");
        assert!(
            wrapped.to_string().contains("no space left on device"),
            "原始错误文案应当保留在 source 链里：{wrapped}"
        );

        let other = describe_disk_error(
            "flush x",
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"),
        );
        assert_eq!(other.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(!is_disk_full(&other), "{other}");
    }

    #[test]
    fn invalid_strftime_template_is_literal_instead_of_panicking() {
        let now = Local::now();
        // 非法占位符 / 行尾单个 %：按字面量输出，不能 panic
        assert_eq!(format_template(&now, "%Q"), "%Q");
        assert_eq!(format_template(&now, "100%"), "100%");
        assert_eq!(format_template(&now, "a%Qb"), "a%Qb");
        // 合法模板照常展开
        assert_eq!(format_template(&now, "%Y"), now.format("%Y").to_string());
        assert!(validate_filename_template("%Q").is_err());
        assert!(validate_filename_template("100%").is_err());
        assert!(validate_filename_template("%Y-%m-%dT%H_%M_%S").is_ok());
        assert!(validate_filename_template("{streamer}%Y-%m-%d").is_ok());
        // 字面量 % 的正确写法
        assert!(validate_filename_template("100%%").is_ok());
    }

    #[test]
    fn segments_with_a_static_template_do_not_overwrite_each_other() {
        let dir = tempfile::tempdir().unwrap();
        // 模板里没有时间占位符：每一段展开后都叫同一个名字。
        // 以前 `File::create` 会截断同名文件，整场直播只剩最后一段。
        let base = dir.path().join("rec").to_string_lossy().into_owned();
        let mut file = LifecycleFile::new(&base, "flv");
        let first = file.create().unwrap().to_path_buf();
        fs::write(&first, b"first").unwrap();
        file.rename().unwrap();
        let first_final = file.file_name.clone();

        let second = file.create().unwrap().to_path_buf();
        assert_ne!(first, second, "第二个分段不能复用第一个的文件名");
        fs::write(&second, b"second").unwrap();
        file.finish(&mut std::io::sink()).unwrap();
        let second_final = file.file_name.clone();

        assert_ne!(first_final, second_final);
        assert_eq!(fs::read(first_final).unwrap(), b"first");
        assert_eq!(fs::read(second_final).unwrap(), b"second");
    }

    #[test]
    fn rename_never_overwrites_an_existing_segment() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("rec").to_string_lossy().into_owned();
        let mut file = LifecycleFile::new(&base, "flv");
        let part = file.create().unwrap().to_path_buf();
        fs::write(&part, b"new").unwrap();
        // 目标名被占（例如上次异常退出留下的同名文件）：改名到唯一名，不覆盖旧内容
        let occupied = dir.path().join("rec.flv");
        fs::write(&occupied, b"old").unwrap();

        file.finish(&mut std::io::sink()).unwrap();

        assert_eq!(fs::read(&occupied).unwrap(), b"old");
        assert_eq!(fs::read(&file.file_name).unwrap(), b"new");
        assert_ne!(file.file_name, occupied.to_string_lossy());
    }

    #[test]
    fn test_segmentation_logic() -> Result<(), Box<dyn std::error::Error>> {
        // 测试时间分割
        let mut seg = Segmentable::new(Some(Duration::from_secs(10)), None);
        assert!(!seg.needed());

        seg.increase_time(Duration::from_secs(15));
        assert!(seg.needed());
        assert!(seg.time_needed());
        assert!(!seg.size_needed());

        // 测试大小分割
        let mut seg = Segmentable::new(None, Some(1024));
        assert!(!seg.needed());

        seg.increase_size(2048);
        assert!(seg.needed());
        assert!(!seg.time_needed());
        assert!(seg.size_needed());

        // 测试双重条件
        let mut seg = Segmentable::new(Some(Duration::from_secs(10)), Some(1024));
        assert!(!seg.needed());

        // 只满足时间条件
        seg.increase_time(Duration::from_secs(15));
        assert!(seg.needed());

        // 重置并只满足大小条件
        seg.full_reset();
        seg.increase_size(2048);
        assert!(seg.needed());

        // 同时满足两个条件
        seg.increase_time(Duration::from_secs(15));
        assert!(seg.needed());
        assert!(seg.time_needed());
        assert!(seg.size_needed());

        Ok(())
    }
}
