use crate::downloader::flv_parser::{
    AACPacketType, AVCPacketType, CodecId, FrameType, ScriptData, SoundFormat, SoundRate,
    SoundSize, SoundType, TagHeader,
};

use crate::downloader::index_tap::FileTap;
use crate::downloader::util::{EmptyStreamPolicy, LifecycleFile};
use byteorder::{BigEndian, WriteBytesExt};
use bytes::Bytes;
use serde::Serialize;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tracing::{error, info, warn};

const FLV_HEADER: [u8; 9] = [
    0x46, // 'F'
    0x4c, //'L'
    0x56, //'V'
    0x01, //version
    0x05, //00000101  audio tag  and video tag
    0x00, 0x00, 0x00, 0x09, //flv header size
]; // 9

pub struct FlvFile<'a> {
    pub buf_writer: BufWriter<File>,
    pub file: LifecycleFile<'a>,
    /// 当前分段已交给 [`LifecycleFile::finish`]，`Drop` 不再重复改名、触发钩子。
    finished: bool,
    /// `create_new` 里建新文件失败后置真：旧分段已发布，`buf_writer` 仍指向它，
    /// 此后再写就是往已发布文件里追加脏数据（I4），必须明确失败而不是写进去。
    dead: bool,
    /// 停止标志（旧 M1 的最小可行方案）：调用方在停止时置真，写盘循环在每个 tag
    /// 写入前检查它，置真就返回 `Interrupted`，而不是等整个同步写盘段结束。
    /// 完整接线（把上层的取消 token 传进来）需要改 `parse_flv` 签名，涉及 biliup-cli
    /// 的调用方，留给总协调；这里先把「写盘可观测取消信号」的能力接好。
    stop_flag: Option<Arc<AtomicBool>>,
    /// 当前分段已写的字节数（含文件头），即下一个 tag 的偏移。
    pos: u64,
    index: Option<FileTap>,
    /// 零媒体数据的流的处理策略：默认 [`EmptyStreamPolicy::Error`]（空分段丢弃）。
    empty_stream_policy: EmptyStreamPolicy,
}

impl<'a> FlvFile<'a> {
    pub fn new(mut file: LifecycleFile<'a>) -> std::io::Result<Self> {
        // let file_name = util::format_filename(file_name);
        let path = file.create()?;
        let buf_writer = Self::create(path)?;
        let index = file.index.as_ref().map(|tap| tap.open(&file.path));
        let mut this = Self {
            buf_writer,
            file,
            finished: false,
            dead: false,
            stop_flag: None,
            pos: (FLV_HEADER.len() + 4) as u64,
            index,
            empty_stream_policy: EmptyStreamPolicy::default(),
        };
        // M4：文件实际建好之后再触发 start_hook，回调里 stat/open 一定能找到文件。
        this.file.notify_start();
        Ok(this)
    }

    /// 设置停止标志，见 [`Self::stop_flag`](FlvFile::stop_flag) 字段注释。
    pub fn with_stop_flag(mut self, flag: Arc<AtomicBool>) -> Self {
        self.stop_flag = Some(flag);
        self
    }

    /// 指定「零媒体数据的流」的处理策略，见 [`EmptyStreamPolicy`]。
    ///
    /// [`EmptyStreamPolicy::KeepFile`] 时不丢弃空分段：文件照常改名并触发完成回调
    /// （上游 Python API 的语义：空流也是一次成功的下载）。
    pub fn with_empty_stream_policy(mut self, policy: EmptyStreamPolicy) -> Self {
        self.empty_stream_policy = policy;
        self
    }

    /// 当前分段是否还可写：`finish` 已成功、或 `create_new` 建新文件失败后都不可写，
    /// `parse_flv` 收尾 drain 前凭它判断（I4）。
    pub fn is_open(&self) -> bool {
        !self.finished && !self.dead
    }

    fn mark_dead(&mut self) {
        self.dead = true;
    }

    /// 结束当前分段并开始下一个。当前分段 flush 失败时返回错误，不再开新文件。
    pub fn create_new(&mut self) -> std::io::Result<()> {
        self.finish()?;
        let path = match self.file.create() {
            Ok(path) => path,
            Err(error) => {
                // 旧分段已在 finish 里发布，buf_writer 仍指向它：标记 dead，
                // 后续 write_tag 明确失败，不往已发布文件里追加头部 tag（I4）。
                self.mark_dead();
                return Err(error);
            }
        };
        self.buf_writer = Self::create(path)?;
        self.finished = false;
        self.pos = (FLV_HEADER.len() + 4) as u64;
        self.index = self
            .file
            .index
            .as_ref()
            .map(|tap| tap.open(&self.file.path));
        // M4：新文件实际建好之后再触发 start_hook。
        self.file.notify_start();
        Ok(())
    }

    /// flush 并检查错误 → 去掉 `.part` → 触发钩子，见 [`LifecycleFile::finish`]。
    ///
    /// 只有文件头、一个 tag 都没写的分段直接丢弃：删 `.part`、不改名、不触发钩子（M5）。
    /// 钩子下游（上传/校验）不该为一个空分段跑一次完整流程。
    /// 策略为 [`EmptyStreamPolicy::KeepFile`] 时不丢弃：空流也是一次成功的下载，
    /// 文件照常改名并触发完成回调（上游 Python API 的语义）。
    ///
    /// 空不空按 flush 后落盘的实际大小判断，不只看 `pos`：`pos` 只统计经 `write_tag`
    /// 写进的字节，直接往 `buf_writer` 里写的字节不计入。
    fn finish(&mut self) -> std::io::Result<()> {
        self.finished = true;
        let flushed = self.buf_writer.flush();
        let on_disk = std::fs::metadata(&self.file.path)
            .map(|metadata| metadata.len())
            .unwrap_or(u64::MAX);
        if flushed.is_ok()
            && on_disk <= (FLV_HEADER.len() + 4) as u64
            && self.empty_stream_policy == EmptyStreamPolicy::Error
        {
            // 空分段：索引里也没有可建的关键帧，Opened 之后不再发 Closed，
            // 索引任务按「未正常关闭」走扫盘补齐（扫不到已删的文件，即无事可做）。
            let _ = self.index.take();
            if self.file.path.exists()
                && let Err(error) = std::fs::remove_file(&self.file.path)
            {
                warn!("删除空分段 {} 失败：{error}", self.file.path.display());
            }
            return Ok(());
        }
        // 先于改名钩子发出：录制器收到分段关闭时，索引任务队列里已有这个文件的全部事件
        if let Some(index) = self.index.take() {
            index.closed(self.pos);
        }
        self.file.finish(&mut self.buf_writer)
    }

    fn create<P: AsRef<std::path::Path>>(path: P) -> std::io::Result<BufWriter<File>> {
        let path = path.as_ref();
        let out = match File::create(path) {
            Ok(o) => o,
            Err(e) => {
                return Err(std::io::Error::new(
                    e.kind(),
                    format!("Unable to create flv file {}", path.display()),
                ));
            }
        };
        info!("create flv file {}", path.display());
        let mut buf_writer = BufWriter::new(out);
        buf_writer.write_all(&FLV_HEADER)?;
        Self::write_previous_tag_size(&mut buf_writer, 0)?;
        Ok(buf_writer)
    }

    pub fn write_tag(
        &mut self,
        tag_header: &TagHeader,
        body: &Bytes,
        previous_tag_size: &[u8],
    ) -> std::io::Result<usize> {
        // 已关闭 / 已失效的分段拒绝写入：不往已发布的文件里追加数据（I4）。
        if !self.is_open() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "FlvFile 已关闭或已失效，拒绝继续写入",
            ));
        }
        // 停止信号在每个 tag 写入前可观测（旧 M1）：同步写盘段不再是完全不可中断的黑盒。
        if let Some(flag) = &self.stop_flag
            && flag.load(Ordering::Relaxed)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "录制已停止，写盘中断",
            ));
        }
        self.write_tag_header(tag_header)?;
        self.buf_writer.write_all(body)?;
        // write 允许部分写入，短写会静默丢字节并破坏 FLV 结构，必须用 write_all
        self.buf_writer.write_all(previous_tag_size)?;
        let len = (11 + body.len() + previous_tag_size.len()) as u64;
        self.file.bytes_written.add(len);
        if let Some(index) = &self.index {
            index.flv_tag(
                self.pos,
                tag_header.tag_type as u8,
                tag_header.timestamp,
                body,
            );
        }
        self.pos += len;
        Ok(previous_tag_size.len())
    }

    pub fn write_tag_header(&mut self, tag_header: &TagHeader) -> std::io::Result<()> {
        self.buf_writer.write_u8(tag_header.tag_type as u8)?;
        self.buf_writer
            .write_u24::<BigEndian>(tag_header.data_size)?;
        self.buf_writer
            .write_u24::<BigEndian>(tag_header.timestamp & 0xffffff)?;
        let timestamp_ext = ((tag_header.timestamp >> 24) & 0xff) as u8;
        self.buf_writer.write_u8(timestamp_ext)?;
        self.buf_writer.write_u24::<BigEndian>(tag_header.stream_id)
    }

    pub fn write_previous_tag_size(
        writer: &mut impl Write,
        previous_tag_size: u32,
    ) -> std::io::Result<usize> {
        let bytes = previous_tag_size.to_be_bytes();
        writer.write_all(&bytes)?;
        Ok(bytes.len())
    }
}

/// 分段没正常收尾就被丢弃（断流、出错、录制被停止）时照常收尾：flush、去掉 `.part`、触发钩子。
///
/// **未完成的录像一律保留，不删除**：FLV 截断后前面的内容仍可播放，删掉就等于丢掉这一段录像；
/// 读到一半断开的最后一个 tag 在 `httpflv` 里已经丢弃，不会写进文件。
impl Drop for FlvFile<'_> {
    fn drop(&mut self) {
        if !self.finished
            && let Err(e) = self.finish()
        {
            error!("{e}");
        }
    }
}

#[derive(Debug, PartialEq, Serialize)]
pub struct FlvTag<'a> {
    pub header: TagHeader,
    pub data: TagDataHeader<'a>,
}

pub fn to_json<T: ?Sized + Serialize>(mut writer: impl Write, t: &T) -> std::io::Result<usize> {
    serde_json::to_writer(&mut writer, t)?;
    writer.write_all(b"\n")?;
    Ok(1)
}

#[derive(Debug, PartialEq, Serialize)]
pub enum TagDataHeader<'a> {
    Audio {
        sound_format: SoundFormat,
        sound_rate: SoundRate,
        sound_size: SoundSize,
        sound_type: SoundType,
        packet_type: Option<AACPacketType>,
    },
    Video {
        frame_type: FrameType,
        codec_id: CodecId,
        packet_type: Option<AVCPacketType>,
        composition_time: Option<i32>,
        /// Enhanced-FLV（E-RTMP）的 FourCC；老式 FLV tag 没有这个字段。
        #[serde(skip_serializing_if = "Option::is_none")]
        fourcc: Option<&'a str>,
    },
    Script(ScriptData<'a>),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 模拟每次调用最多接受 1 字节的 Writer。
    /// 对这类 Writer，`write` 只写入部分数据也返回 Ok，必须用 `write_all` 才能保证完整写入。
    struct ShortWriter(Vec<u8>);

    impl Write for ShortWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let take = buf.len().min(1);
            self.0.extend_from_slice(&buf[..take]);
            Ok(take)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn previous_tag_size_is_fully_written_even_on_short_writes() {
        let mut writer = ShortWriter(Vec::new());
        let written = FlvFile::write_previous_tag_size(&mut writer, 0x0102_0304).unwrap();
        assert_eq!(written, 4);
        assert_eq!(writer.0, [0x01, 0x02, 0x03, 0x04]);
    }

    #[test]
    fn to_json_writes_trailing_newline_even_on_short_writes() {
        let mut writer = ShortWriter(Vec::new());
        to_json(&mut writer, &serde_json::json!({"k": "v"})).unwrap();
        assert!(writer.0.ends_with(b"\n"));
    }

    /// M4：`start_hook` 触发时文件已经实际创建，回调里能 stat 到它。
    #[test]
    fn start_hook_fires_only_after_the_file_exists() {
        use crate::downloader::util::LifecycleFile;
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().unwrap();
        let seen: Arc<Mutex<Vec<bool>>> = Arc::default();
        let seen_hook = seen.clone();
        let file = LifecycleFile::new(dir.path().join("rec").to_str().unwrap(), "flv")
            .with_start_hook(move |path| {
                seen_hook
                    .lock()
                    .unwrap()
                    .push(std::path::Path::new(path).exists());
            });
        let flv = FlvFile::new(file).unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![true]);
        drop(flv);
    }

    /// I4：`create_new` 建新文件失败后文件被标记 dead，后续写盘明确失败，
    /// 不往已经发布的旧分段里追加数据。
    #[test]
    fn a_dead_file_refuses_further_writes() {
        use crate::downloader::flv_parser::TagType;
        use crate::downloader::util::LifecycleFile;

        let dir = tempfile::tempdir().unwrap();
        let file = LifecycleFile::new(dir.path().join("rec").to_str().unwrap(), "flv");
        let mut flv = FlvFile::new(file).unwrap();
        assert!(flv.is_open());
        flv.mark_dead();
        assert!(!flv.is_open());
        let header = TagHeader {
            tag_type: TagType::Video,
            data_size: 1,
            timestamp: 0,
            stream_id: 0,
        };
        let err = flv
            .write_tag(&header, &Bytes::from_static(&[0x17]), &[0, 0, 0, 0])
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Other);
    }

    /// M5：一个 tag 都没写的分段被 drop 时直接删 `.part`，不改名、不触发钩子。
    #[test]
    fn an_empty_segment_is_discarded_instead_of_published() {
        use crate::downloader::util::LifecycleFile;
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().unwrap();
        let hooked: Arc<Mutex<Vec<String>>> = Arc::default();
        let hooked_by_hook = hooked.clone();
        let file = LifecycleFile::with_hook(dir.path().join("rec").to_str().unwrap(), "flv", {
            move |name: &str| hooked_by_hook.lock().unwrap().push(name.to_string())
        });
        let flv = FlvFile::new(file).unwrap();
        assert!(flv.file.path.exists(), "刚建好的 .part 应当存在");
        drop(flv);
        assert!(hooked.lock().unwrap().is_empty(), "空分段不该触发钩子");
        assert!(!dir.path().join("rec.flv").exists());
        assert!(!dir.path().join("rec.flv.part").exists());
    }

    /// 旧 M1：停止标志置真后，下一个 tag 写入返回 `Interrupted`，而不是等写盘段结束。
    #[test]
    fn a_set_stop_flag_interrupts_the_next_write() {
        use crate::downloader::flv_parser::TagType;
        use crate::downloader::util::LifecycleFile;

        let dir = tempfile::tempdir().unwrap();
        let file = LifecycleFile::new(dir.path().join("rec").to_str().unwrap(), "flv");
        let flag = Arc::new(AtomicBool::new(false));
        let mut flv = FlvFile::new(file)
            .unwrap()
            .with_stop_flag(Arc::clone(&flag));
        let header = TagHeader {
            tag_type: TagType::Video,
            data_size: 1,
            timestamp: 0,
            stream_id: 0,
        };
        assert!(
            flv.write_tag(&header, &Bytes::from_static(&[0x17]), &[0, 0, 0, 0])
                .is_ok()
        );
        flag.store(true, Ordering::SeqCst);
        let err = flv
            .write_tag(&header, &Bytes::from_static(&[0x17]), &[0, 0, 0, 0])
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
    }
}
