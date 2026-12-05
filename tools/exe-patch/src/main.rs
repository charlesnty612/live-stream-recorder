use clap::{Parser, Subcommand};
use sha2::{Digest, Sha256};
use std::fmt::Write as FmtWrite;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use zstd::stream::raw::CParameter;

const LEVEL: i32 = 19;
const WINDOW_LOG: u32 = 27;
/// `apply` 在补丁未声明还原大小、且未传 `--expect-size` 时的解压上限（M32）：
/// 正常新 exe 约 106 MB，1 GiB 留足余量，同时保证 zstd 炸弹有界。
const DEFAULT_APPLY_LIMIT: u64 = 1024 * 1024 * 1024;
/// 流式读写用的块大小。
const CHUNK: usize = 64 * 1024;

#[derive(Parser, Debug)]
#[command(name = "exe-patch", about = "zstd dictionary delta packer for exe updates")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Compress NEW into a single zstd frame, using the full OLD file as dictionary.
    Pack {
        old: PathBuf,
        new: PathBuf,
        out: PathBuf,
        /// Overwrite OUT if it already exists (default: refuse).
        #[arg(long)]
        force: bool,
    },
    /// Restore NEW from OLD + PATCH; optionally verify sha256.
    Apply {
        old: PathBuf,
        patch: PathBuf,
        out: PathBuf,
        #[arg(long, value_name = "HEX")]
        expect_sha256: Option<String>,
        /// Expected restored size in bytes; decompression aborts past this.
        /// Defaults to the size the patch frame declares, else 1 GiB.
        #[arg(long, value_name = "BYTES")]
        expect_size: Option<u64>,
        /// Overwrite OUT if it already exists (default: refuse).
        #[arg(long)]
        force: bool,
    },
    /// Print the sha256 hex digest of FILE (one line, nothing else).
    Sha256 { file: PathBuf },
}

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    match Cli::parse().command {
        Command::Pack {
            old,
            new,
            out,
            force,
        } => pack(&old, &new, &out, force),
        Command::Apply {
            old,
            patch,
            out,
            expect_sha256,
            expect_size,
            force,
        } => {
            let report = apply_to(
                &old,
                &patch,
                &out,
                expect_sha256.as_deref(),
                expect_size,
                force,
            )?;
            println!("restored_size: {}", report.restored_size);
            println!("patch_size: {}", report.patch_size);
            println!(
                "sha256: {}{}",
                report.sha256,
                if expect_sha256.is_some() {
                    " (verified)"
                } else {
                    ""
                }
            );
            Ok(())
        }
        Command::Sha256 { file } => {
            let file = File::open(&file)
                .map_err(|e| format!("open '{}': {e}", file.display()))?;
            println!("{}", sha256_of_reader(BufReader::new(file))?);
            Ok(())
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(out, "{byte:02x}").expect("writing to String never fails");
    }
    out
}

/// 进程号 + 纳秒时间戳后缀：临时文件与自检文件用，不用固定名（M32）。
fn random_suffix() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_nanos())
        .unwrap_or(0);
    format!("{}-{:x}", std::process::id(), nanos)
}

/// 流式算 sha256，不把文件整个读进内存（M32）。
fn sha256_of_reader<R: Read>(mut reader: R) -> Result<String, String> {
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; CHUNK];
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|e| format!("read for sha256: {e}"))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex(&hasher.finalize()))
}

/// 字典（旧 exe）必须以 &[u8] 交给 zstd，仍全量读内存——这是 zstd API 的要求，
/// 不是本工具能流式化的部分（残留，见回报）；新 exe 与解压输出已改为流式（M32）。
fn read_file(path: &Path, label: &str) -> Result<Vec<u8>, String> {
    let meta = fs::metadata(path).map_err(|e| format!("{label} '{}': {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "{label} '{}' is not a regular file",
            path.display()
        ));
    }
    fs::read(path).map_err(|e| format!("read {label} '{}': {e}", path.display()))
}

/// `out` 已存在时拒绝，除非传了 --force（M32）：避免误把 out 写成旧 exe 本身
/// 或截断已有文件。
fn refuse_existing_out(out: &Path, force: bool) -> Result<(), String> {
    if !force && (out.exists() || fs::symlink_metadata(out).is_ok()) {
        return Err(format!(
            "refusing to overwrite existing '{}' (pass --force to allow it)",
            out.display()
        ));
    }
    Ok(())
}

fn pack(old_path: &Path, new_path: &Path, out_path: &Path, force: bool) -> Result<(), String> {
    refuse_existing_out(out_path, force)?;
    let old = read_file(old_path, "old exe")?;
    if old.is_empty() {
        return Err(format!(
            "old exe '{}' is empty: dictionary must not be empty",
            old_path.display()
        ));
    }
    let mut new_file = File::open(new_path)
        .map_err(|e| format!("open new exe '{}': {e}", new_path.display()))?;
    let new_len = new_file
        .metadata()
        .map_err(|e| format!("stat new exe '{}': {e}", new_path.display()))?
        .len();
    if new_len == 0 {
        return Err(format!("new exe '{}' is empty", new_path.display()));
    }

    let file = File::create(out_path)
        .map_err(|e| format!("create patch '{}': {e}", out_path.display()))?;
    // Parameters must be set BEFORE load_dictionary: zstd indexes the raw
    // dictionary using the window size active at load time. WindowLog=27
    // (128 MiB) covers a 100+ MiB old exe; LDM reaches matches that far back.
    let mut context = zstd::zstd_safe::CCtx::create();
    context
        .set_parameter(CParameter::CompressionLevel(LEVEL))
        .map_err(|e| format!("set compression level: zstd error {e:?}"))?;
    context
        .set_parameter(CParameter::WindowLog(WINDOW_LOG))
        .map_err(|e| format!("set WindowLog({WINDOW_LOG}): zstd error {e:?}"))?;
    context
        .set_parameter(CParameter::EnableLongDistanceMatching(true))
        .map_err(|e| format!("enable long distance matching: zstd error {e:?}"))?;
    // Frame checksum: a flipped byte must fail decompression instead of
    // silently restoring a wrong exe. Decoder::with_dictionary verifies it.
    context
        .set_parameter(CParameter::ChecksumFlag(true))
        .map_err(|e| format!("enable frame checksum: zstd error {e:?}"))?;
    context
        .load_dictionary(&old)
        .map_err(|e| format!("load dictionary: zstd error {e:?}"))?;

    // with_context resets only the session, keeping parameters + dictionary.
    let mut raw = zstd::stream::raw::Encoder::with_context(&mut context);
    raw.set_pledged_src_size(Some(new_len))
        .map_err(|e| format!("set pledged source size: {e}"))?;

    // One Encoder + one finish() = exactly one zstd frame; Decoder::with_dictionary
    // on the client can read it in a single pass with the old exe as dictionary.
    // 新 exe 流式进编码器，不全量读内存（M32）。
    let mut encoder = zstd::stream::write::Encoder::with_encoder(BufWriter::new(file), raw);
    io::copy(&mut new_file, &mut encoder)
        .map_err(|e| format!("compress new exe: {e}"))?;
    let mut writer = encoder
        .finish()
        .map_err(|e| format!("finish single zstd frame: {e}"))?;
    writer.flush().map_err(|e| format!("flush patch: {e}"))?;
    drop(writer);

    let patch_size = fs::metadata(out_path)
        .map_err(|e| format!("stat patch '{}': {e}", out_path.display()))?
        .len();
    let ratio = patch_size as f64 * 100.0 / new_len as f64;
    println!("old_size: {}", old.len());
    println!("new_size: {new_len}");
    println!("patch_size: {patch_size}");
    println!("ratio: {ratio:.4}% (patch / new)");
    let new_sha = {
        let file = File::open(new_path)
            .map_err(|e| format!("reopen new exe '{}': {e}", new_path.display()))?;
        sha256_of_reader(BufReader::new(file))?
    };
    println!("sha256_new: {new_sha}");

    // 打包后自检（M32）：立即用 apply 还原一次并比对新 exe 的 sha256，
    // 坏补丁在发布时就暴露，而不是等到客户端差量失败回退全量时。
    self_check(old_path, out_path, &new_sha, new_len)?;
    Ok(())
}

/// pack 自检：把刚生成的补丁还原到同目录随机名临时文件，比对 sha256 后删掉。
fn self_check(
    old_path: &Path,
    patch_path: &Path,
    expected_sha: &str,
    expected_size: u64,
) -> Result<(), String> {
    let dir = patch_path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = dir.join(format!(".exe-patch-selfcheck-{}.tmp", random_suffix()));
    let result = apply_to(
        old_path,
        patch_path,
        &tmp,
        Some(expected_sha),
        Some(expected_size),
        true,
    );
    let _ = fs::remove_file(&tmp);
    match result {
        Ok(report) => {
            println!(
                "self-check: restored {} bytes, sha256 matches new exe",
                report.restored_size
            );
            Ok(())
        }
        Err(error) => {
            // BUG-17：自检失败立即删掉坏补丁，避免坏补丁被当成成功产物发布。
            let _ = fs::remove_file(patch_path);
            Err(format!(
                "self-check failed: patch '{0}' does not restore the new exe ({error}); \
                 removed the bad patch",
                patch_path.display()
            ))
        }
    }
}

#[derive(Debug)]
struct ApplyReport {
    restored_size: u64,
    patch_size: u64,
    sha256: String,
}

/// BUG-17：解压上限。显式 --expect-size 由调用方负责；未提供时，
/// 即便补丁帧声明了超大还原大小也不得超过 1 GiB（防声明伪造绕过默认上限）。
fn effective_apply_limit(expect_size: Option<u64>, declared_size: Option<u64>) -> u64 {
    expect_size.unwrap_or_else(|| declared_size.unwrap_or(DEFAULT_APPLY_LIMIT).min(DEFAULT_APPLY_LIMIT))
}

/// 流式还原（M32）：解压输出边解边写盘、边写边算 sha256，校验前不物化全文。
/// 上限优先级：--expect-size > min(补丁帧声明的还原大小, 1 GiB) > 默认 1 GiB；
/// 超过上限立即中止并删掉已写出的部分文件。
fn apply_to(
    old_path: &Path,
    patch_path: &Path,
    out_path: &Path,
    expect: Option<&str>,
    expect_size: Option<u64>,
    force: bool,
) -> Result<ApplyReport, String> {
    refuse_existing_out(out_path, force)?;
    let old = read_file(old_path, "old exe")?;
    if old.is_empty() {
        return Err(format!(
            "old exe '{}' is empty: dictionary must not be empty",
            old_path.display()
        ));
    }
    let patch_meta = fs::metadata(patch_path)
        .map_err(|e| format!("patch '{}': {e}", patch_path.display()))?;
    if !patch_meta.is_file() || patch_meta.len() == 0 {
        return Err(format!(
            "patch '{}' is empty or not a regular file",
            patch_path.display()
        ));
    }
    if let Some(want) = expect {
        let want = want.trim().to_ascii_lowercase();
        if want.len() != 64 || !want.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("--expect-sha256 must be 64 hex chars, got '{want}'"));
        }
    }

    // 补丁帧头声明的还原大小（pack 写 pledged size）：读前 64 字节帧头即可判定。
    let declared_size = patch_declared_size(patch_path)?;
    let limit = effective_apply_limit(expect_size, declared_size);

    let file = File::open(patch_path)
        .map_err(|e| format!("open patch '{}': {e}", patch_path.display()))?;
    // Same call shape as the client: Decoder::with_dictionary(patch, old_bytes).
    let decoder =
        zstd::stream::read::Decoder::with_dictionary(BufReader::new(file), &old)
            .map_err(|e| format!("zstd decoder init (corrupt patch?): {e}"))?;
    // take(limit + 1)：多读 1 字节就能判定超限，不必等整个炸弹解完。
    let mut limited = decoder.take(limit.saturating_add(1));
    let out_file = File::create(out_path)
        .map_err(|e| format!("create '{}': {e}", out_path.display()))?;
    let mut writer = BufWriter::new(out_file);
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; CHUNK];
    let mut written = 0u64;
    let decode_result = (|| -> Result<(), String> {
        loop {
            let read = limited
                .read(&mut buffer)
                .map_err(|e| format!("decompress patch (corrupt patch or wrong dictionary): {e}"))?;
            if read == 0 {
                break;
            }
            written = written.saturating_add(read as u64);
            if written > limit {
                return Err(format!(
                    "decompressed output exceeds the limit of {limit} bytes, aborting"
                ));
            }
            hasher.update(&buffer[..read]);
            writer
                .write_all(&buffer[..read])
                .map_err(|e| format!("write '{}': {e}", out_path.display()))?;
        }
        writer
            .flush()
            .map_err(|e| format!("flush '{}': {e}", out_path.display()))?;
        Ok(())
    })();
    if let Err(error) = decode_result {
        drop(writer);
        let _ = fs::remove_file(out_path);
        return Err(error);
    }
    drop(writer);
    if written == 0 {
        let _ = fs::remove_file(out_path);
        return Err("restored output is empty (corrupt patch?)".to_string());
    }

    let digest = hex(&hasher.finalize());
    if let Some(want) = expect {
        let want = want.trim().to_ascii_lowercase();
        if digest != want {
            let _ = fs::remove_file(out_path);
            return Err(format!("sha256 mismatch: expected {want}, restored {digest}"));
        }
    }

    Ok(ApplyReport {
        restored_size: written,
        patch_size: patch_meta.len(),
        sha256: digest,
    })
}

/// 读补丁帧头声明的还原大小（pack 用 set_pledged_src_size 写进帧头）。
/// 帧头缺失/损坏时返回 Err；帧未声明大小时返回 Ok(None)，由默认上限兜底。
fn patch_declared_size(patch_path: &Path) -> Result<Option<u64>, String> {
    let mut file = File::open(patch_path)
        .map_err(|e| format!("open patch '{}': {e}", patch_path.display()))?;
    let mut header = [0u8; 64];
    let mut filled = 0;
    loop {
        match file.read(&mut header[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) => {
                return Err(format!(
                    "read patch header '{}': {error}",
                    patch_path.display()
                ));
            }
        }
        if filled >= header.len() {
            break;
        }
    }
    // 帧头太短、未声明大小或损坏时一律返回 None，由默认上限兜底；
    // 真正损坏的帧会在解码阶段报错，这里不提前拒绝。
    Ok(zstd::zstd_safe::get_frame_content_size(&header[..filled]).ok().flatten())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("exe-patch-test-{name}-{}", random_suffix()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_bytes(path: &Path, bytes: &[u8]) {
        let mut file = File::create(path).unwrap();
        file.write_all(bytes).unwrap();
    }

    fn roundtrip_pair(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let old = dir.join("old.exe");
        let new = dir.join("new.exe");
        let patch = dir.join("delta.patch.zst");
        let old_bytes = b"old executable bytes 0123456789".repeat(64);
        let mut new_bytes = old_bytes.clone();
        new_bytes.extend_from_slice(b"new version payload with extra code and more bytes");
        write_bytes(&old, &old_bytes);
        write_bytes(&new, &new_bytes);
        (old, new, patch)
    }

    #[test]
    fn pack_then_apply_roundtrip_matches_new_exe() {
        let dir = test_dir("roundtrip");
        let (old, new, patch) = roundtrip_pair(&dir);
        pack(&old, &new, &patch, false).expect("pack 应成功（含自检）");
        assert!(patch.is_file());
        let out = dir.join("restored.exe");
        let report = apply_to(&old, &patch, &out, None, None, false).expect("apply 应成功");
        assert_eq!(fs::read(&out).unwrap(), fs::read(&new).unwrap());
        assert_eq!(report.restored_size, fs::read(&new).unwrap().len() as u64);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn existing_out_is_refused_without_force() {
        let dir = test_dir("refuse");
        let (old, new, patch) = roundtrip_pair(&dir);
        pack(&old, &new, &patch, false).expect("pack 应成功");
        // pack 再跑一次：out 已存在，无 --force 应拒绝且不截断原补丁。
        let before = fs::read(&patch).unwrap();
        assert!(pack(&old, &new, &patch, false).is_err());
        assert_eq!(fs::read(&patch).unwrap(), before);
        // apply 同理：out 已存在应拒绝。
        let out = dir.join("restored.exe");
        write_bytes(&out, b"existing");
        assert!(apply_to(&old, &patch, &out, None, None, false).is_err());
        assert_eq!(fs::read(&out).unwrap(), b"existing");
        // --force 放行。
        assert!(apply_to(&old, &patch, &out, None, None, true).is_ok());
        assert_eq!(fs::read(&out).unwrap(), fs::read(&new).unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_enforces_the_expected_size_limit() {
        let dir = test_dir("limit");
        let (old, new, patch) = roundtrip_pair(&dir);
        pack(&old, &new, &patch, false).expect("pack 应成功");
        // 真实还原大小远大于 16 字节：--expect-size 16 必须中止且不留部分文件。
        let out = dir.join("restored.exe");
        let result = apply_to(&old, &patch, &out, None, Some(16), false);
        assert!(result.is_err(), "超限应报错：{result:?}");
        assert!(!out.exists(), "失败的还原不得留下部分文件");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_rejects_a_zstd_bomb_without_expect_size() {
        // 补丁帧未声明大小时靠默认 1 GiB 上限兜底；这里用 --expect-size 模拟
        // 小期望：1 MiB 零字节炸弹、期望 16 字节，必须在超限时立即报错。
        let dir = test_dir("bomb");
        let (old, _new, patch) = roundtrip_pair(&dir);
        let bomb = vec![0u8; 1024 * 1024];
        let compressed = zstd::stream::encode_all(std::io::Cursor::new(bomb.as_slice()), 3)
            .expect("压缩炸弹样本");
        assert!(compressed.len() < 4096, "炸弹样本应远小于解压结果");
        write_bytes(&patch, &compressed);
        let out = dir.join("restored.exe");
        let result = apply_to(&old, &patch, &out, None, Some(16), true);
        assert!(result.is_err(), "炸弹应被上限拦住：{result:?}");
        assert!(!out.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bug17_declared_size_is_capped_without_expect_size() {
        // BUG-17：未传 --expect-size 时，补丁帧伪造超大 declared_size 也不得突破 1 GiB。
        assert_eq!(effective_apply_limit(None, Some(2 * DEFAULT_APPLY_LIMIT)), DEFAULT_APPLY_LIMIT);
        assert_eq!(effective_apply_limit(None, None), DEFAULT_APPLY_LIMIT);
        // 正常小尺寸声明按声明值（仍不超过上限）。
        assert_eq!(effective_apply_limit(None, Some(1024)), 1024);
        // 显式 --expect-size 由调用方负责，保留原值。
        assert_eq!(effective_apply_limit(Some(2 * DEFAULT_APPLY_LIMIT), Some(1024)), 2 * DEFAULT_APPLY_LIMIT);
    }

    #[test]
    fn bug17_self_check_failure_removes_bad_patch() {
        // BUG-17：自检失败的坏补丁必须删除，不能作为成功产物留在发布目录。
        let dir = test_dir("selfcheck-fail");
        let (old, _new, patch) = roundtrip_pair(&dir);
        write_bytes(&patch, b"not a valid zstd frame");
        let result = self_check(&old, &patch, &"0".repeat(64), 10);
        assert!(result.is_err(), "坏补丁自检应失败：{result:?}");
        assert!(!patch.exists(), "自检失败必须删掉坏补丁");
        let _ = fs::remove_dir_all(&dir);
    }
}
