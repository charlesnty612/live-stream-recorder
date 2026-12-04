//! 更新清单的 Ed25519 签名/验签工具。
//!
//! 清单由发布脚本生成（`latest.json` 的本机版本），本工具对「规范化后的字段集合」签名，
//! 结果写入同一份 JSON 的 `signature` 字段（hex），并另存为 `latest-signed.json`。
//! 客户端内置公钥，只接受验签通过的清单——清单源失守时无法让客户端执行任意 exe（S1）。
//!
//! 规范化格式（`amb-update-manifest-v1`）是固定字段顺序的紧凑 JSON：
//! version / exe_name / mandatory / min_supported_version /
//! message / notes / pub_date / full{url,sha256,size} / deltas[{from,url,sha256,size}]（按 from 排序）。
//! 双向兼容：platform/arch 保留在 manifest JSON 中由客户端验签后单独校验；
//! 它们不参与签名字节(v1 scheme)，已部署的旧客户端才能验签新版清单，避免升级链断裂。
//! 客户端 `tauri-app/src-tauri/src/update.rs` 必须构造完全相同的字节序列；
//! 两边各有一条 golden 测试锁住这一点。
//!
//! 用法：
//!   update-sign keygen <key-file> [--force]
//!   update-sign pubkey <key-file>
//!   update-sign sign <key-file> <manifest-in.json> <manifest-out.json>
//!   update-sign verify <pubkey-hex> <manifest.json>
//!
//! `sign` / `verify` 在签名前后都会跑一遍业务校验（N15），且比客户端更严：
//! 版本只收纯 `x.y.z`，`pub_date` 校验时分秒/月内天数/闰年，包地址必须是
//! `full/` 或 `deltas/` 下的裸相对路径。校验不参与 canonical bytes。

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::Serialize;
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::exit;

const CANONICAL_SCHEME: &str = "amb-update-manifest-v1";
const SEED_LEN: usize = 32;
const SIGNATURE_LEN: usize = 64;

#[derive(Serialize)]
struct CanonicalManifest<'a> {
    scheme: &'static str,
    version: &'a str,
    exe_name: &'a str,
    mandatory: bool,
    min_supported_version: Option<&'a str>,
    message: Option<&'a str>,
    notes: &'a str,
    pub_date: Option<&'a str>,
    full: CanonicalFile<'a>,
    deltas: Vec<CanonicalDelta<'a>>,
}

#[derive(Serialize)]
struct CanonicalFile<'a> {
    url: &'a str,
    sha256: &'a str,
    size: u64,
}

#[derive(Serialize, PartialEq, Eq, PartialOrd, Ord)]
struct CanonicalDelta<'a> {
    from: &'a str,
    url: &'a str,
    sha256: &'a str,
    size: u64,
}

fn main() {
    if let Err(error) = run() {
        eprintln!("error: {error}");
        exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("keygen") => {
            let key_path = args.get(1).ok_or("keygen 需要 <key-file>")?;
            let force = args.iter().any(|arg| arg == "--force");
            keygen(Path::new(key_path), force)
        }
        Some("pubkey") => {
            let key_path = args.get(1).ok_or("pubkey 需要 <key-file>")?;
            let signing = read_signing_key(Path::new(key_path))?;
            println!("{}", encode_hex(signing.verifying_key().as_bytes()));
            Ok(())
        }
        Some("sign") => {
            if args.len() != 4 {
                return Err("sign 需要 <key-file> <manifest-in.json> <manifest-out.json>".into());
            }
            sign(
                Path::new(&args[1]),
                Path::new(&args[2]),
                Path::new(&args[3]),
            )
        }
        Some("verify") => {
            if args.len() != 3 {
                return Err("verify 需要 <pubkey-hex> <manifest.json>".into());
            }
            verify(Path::new(&args[2]), &args[1])
        }
        _ => Err(
            "用法：update-sign keygen <key-file> [--force] | pubkey <key-file> | \
             sign <key-file> <in.json> <out.json> | verify <pubkey-hex> <manifest.json>"
                .into(),
        ),
    }
}

fn keygen(path: &Path, force: bool) -> Result<(), String> {
    if path.exists() && !force {
        return Err(format!(
            "{} 已存在；拒绝覆盖签名私钥（确实要换钥请先手动备份并传 --force）",
            path.display()
        ));
    }
    let mut seed = [0u8; SEED_LEN];
    getrandom::fill(&mut seed).map_err(|error| format!("生成随机种子失败：{error}"))?;
    let signing = SigningKey::from_bytes(&seed);
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|error| format!("创建目录失败：{error}"))?;
    }
    // N13：私钥必须只有属主可读写。Unix 下用 OpenOptions 以 0600 创建，
    // 写完再显式收一次权限（--force 覆盖已有文件时创建参数不会改旧权限）；
    // Windows 没有 Unix mode，不伪造，改由发布脚本 / 运维核对 NTFS ACL。
    write_private_key(path, &format!("{}\n", encode_hex(&seed)))?;
    println!("key: {}", path.display());
    println!("pubkey: {}", encode_hex(signing.verifying_key().as_bytes()));
    println!("请把私钥离线备份；丢失后无法再为已发布客户端签名新版本。");
    Ok(())
}

/// 以「仅属主可读写」的权限写私钥（N13、Q-F4）。
///
/// Unix：先写同目录临时文件（创建时就是 0600）、`sync_all`、再原子 rename 覆盖目标。
/// 这样不存在「新私钥已落盘、收权限却失败」的窗口：rename 保留临时文件的 0600，
/// 失败时只留下可清理的临时文件，旧私钥原样保留，重试也不会撞「已存在拒绝覆盖」。
/// Windows：没有 Unix mode 的概念，不伪造 mode，就是普通写入；私钥目录的 NTFS ACL
/// 由使用方的运维流程核对。
fn write_private_key(path: &Path, contents: &str) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let tmp = path.with_file_name(format!(
            ".{}.tmp-{}",
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "private-key".to_string()),
            std::process::id()
        ));
        let write_result = (|| -> Result<(), String> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)
                .map_err(|error| format!("写入私钥 {} 失败：{error}", path.display()))?;
            file.write_all(contents.as_bytes())
                .map_err(|error| format!("写入私钥 {} 失败：{error}", path.display()))?;
            file.sync_all()
                .map_err(|error| format!("写入私钥 {} 失败：{error}", path.display()))?;
            drop(file);
            // rename 保留临时文件的 0600，目标旧文件被整体替换，不会出现宽权限窗口。
            fs::rename(&tmp, path)
                .map_err(|error| format!("写入私钥 {} 失败：{error}", path.display()))
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        write_result
    }
    #[cfg(not(unix))]
    {
        fs::write(path, contents)
            .map_err(|error| format!("写入私钥 {} 失败：{error}", path.display()))
    }
}

fn sign(key_path: &Path, manifest_path: &Path, out_path: &Path) -> Result<(), String> {
    let signing = read_signing_key(key_path)?;
    let text = fs::read_to_string(manifest_path)
        .map_err(|error| format!("读取清单 {} 失败：{error}", manifest_path.display()))?;
    let mut manifest: Value =
        serde_json::from_str(&text).map_err(|error| format!("解析清单失败：{error}"))?;
    // N15：签名前先按客户端的业务规则校验一遍。签错内容的代价是浪费一次信任：
    // 客户端会拒掉，但那份签名已经落盘/可能已上传，事后很难说清。
    validate_manifest(&manifest)?;
    let canonical = canonical_bytes(&manifest)?;
    let signature = signing.sign(&canonical);
    let object = manifest.as_object_mut().ok_or("清单顶层必须是 JSON 对象")?;
    object.insert(
        "signature".to_string(),
        Value::String(encode_hex(&signature.to_bytes())),
    );
    // 写盘前先按客户端的方式验一次，避免签出一份自己都验不过的清单。
    let signature_bytes = signature.to_bytes();
    signing
        .verifying_key()
        .verify(&canonical, &Signature::from_bytes(&signature_bytes))
        .map_err(|error| format!("签名自检失败：{error}"))?;
    let pretty = serde_json::to_string_pretty(&manifest)
        .map_err(|error| format!("序列化签名清单失败：{error}"))?;
    fs::write(out_path, format!("{pretty}\n"))
        .map_err(|error| format!("写入 {} 失败：{error}", out_path.display()))?;
    println!(
        "signed {} -> {} ({} bytes canonical)",
        manifest_path.display(),
        out_path.display(),
        canonical.len()
    );
    Ok(())
}

fn verify(manifest_path: &Path, public_key_hex: &str) -> Result<(), String> {
    let public_key: [u8; 32] = decode_hex(public_key_hex)?;
    let verifying =
        VerifyingKey::from_bytes(&public_key).map_err(|error| format!("公钥非法：{error}"))?;
    let text = fs::read_to_string(manifest_path)
        .map_err(|error| format!("读取清单 {} 失败：{error}", manifest_path.display()))?;
    let manifest: Value =
        serde_json::from_str(&text).map_err(|error| format!("解析清单失败：{error}"))?;
    let signature_hex = manifest
        .get("signature")
        .and_then(Value::as_str)
        .ok_or("清单缺少 signature 字段")?;
    let signature_bytes: [u8; SIGNATURE_LEN] = decode_hex(signature_hex)?;
    let canonical = canonical_bytes(&manifest)?;
    // 验签成功也只是「密文对」；内容仍要过一遍业务校验（N15），
    // 让发布方在 verify 阶段就能发现清单本身不合法。
    validate_manifest(&manifest)?;
    verifying
        .verify(&canonical, &Signature::from_bytes(&signature_bytes))
        .map_err(|error| format!("签名校验失败：{error}"))?;
    let version = manifest
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("?");
    println!("OK version={version} canonical={} bytes", canonical.len());
    Ok(())
}

fn read_signing_key(path: &Path) -> Result<SigningKey, String> {
    let text = fs::read_to_string(path)
        .map_err(|error| format!("读取私钥 {} 失败：{error}", path.display()))?;
    let seed: [u8; SEED_LEN] = decode_hex(text.trim())?;
    Ok(SigningKey::from_bytes(&seed))
}

/// 构造客户端要验签的规范化字节。字段缺失时：
/// `mandatory` 缺省按 true（与客户端的强制语义一致），`notes` 缺省空串，
/// `message` / `min_supported_version` / `pub_date` 缺省为 null。
fn canonical_bytes(manifest: &Value) -> Result<Vec<u8>, String> {
    let version = required_str(manifest, "version")?;
    let exe_name = required_str(manifest, "exe_name")?;
    let mandatory = match manifest.get("mandatory") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err("mandatory 必须是布尔值".into()),
    };
    // Q-F7：`notes` 与其它可选字段走同一套类型校验。以前用 `as_str().unwrap_or_default()`
    // 会把数字/布尔/数组静默当成空串签出去，客户端按 `Option<String>` 反序列化却直接拒收
    // 整份清单——工具打印 OK、客户端不认。缺失与 null 仍按空串参与 canonical（字节不变）。
    let notes = optional_str(manifest, "notes")?.unwrap_or_default();
    let full = manifest.get("full").ok_or("清单缺少 full")?;
    let full = CanonicalFile {
        url: required_str(full, "url")?,
        sha256: required_str(full, "sha256")?,
        size: required_u64(full, "size")?,
    };
    let mut deltas = Vec::new();
    if let Some(items) = manifest.get("deltas") {
        let items = items.as_array().ok_or("deltas 必须是数组")?;
        for item in items {
            deltas.push(CanonicalDelta {
                from: required_str(item, "from")?,
                url: required_str(item, "url")?,
                sha256: required_str(item, "sha256")?,
                size: required_u64(item, "size")?,
            });
        }
    }
    // 发布脚本按插入顺序写 deltas；签名/验签两边都按固定顺序规范化，避免顺序差异。
    deltas.sort();
    let canonical = CanonicalManifest {
        scheme: CANONICAL_SCHEME,
        version,
        exe_name,
        mandatory,
        min_supported_version: optional_str(manifest, "min_supported_version")?,
        message: optional_str(manifest, "message")?,
        notes,
        pub_date: optional_str(manifest, "pub_date")?,
        full,
        deltas,
    };
    serde_json::to_vec(&canonical).map_err(|error| format!("规范化清单失败：{error}"))
}

fn required_str<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("缺少非空字符串字段 {key}"))
}

fn optional_str<'a>(value: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.as_str())),
        Some(_) => Err(format!("{key} 必须是字符串或 null")),
    }
}

fn required_u64(value: &Value, key: &str) -> Result<u64, String> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("缺少非负整数字段 {key}"))
}

// ---------------------------------------------------------------- N15 业务校验

/// 签名前的业务校验：比客户端的解析规则更严，但不会比它更宽松。
///
/// 这里不参与 canonical bytes（否则会破坏签名契约），只是拒绝明显不该签的内容：
/// 版本号不是纯 `x.y.z`、sha256 不是 64 位小写 hex、大小为 0、URL 不是 `full/` /
/// `deltas/` 下的裸相对路径、`pub_date` 字段越界、`exe_name` 带路径、delta 基线重复。
/// 客户端仍会再校验一遍，这里是第一道闸。
fn validate_manifest(manifest: &Value) -> Result<(), String> {
    let version = required_str(manifest, "version")?;
    validate_version(version).map_err(|error| format!("version {version:?} 不合法：{error}"))?;

    // 双向兼容：platform/arch 若存在则受白名单约束，防止错平台清单进入发布链。
    // 它们不参与签名字节(v1 scheme)，只为让旧客户端能验签新版清单；缺字段由客户端在验签后拒绝。
    // 这里允许缺失以支持工具验证旧清单；新清单由发布流程强制写入。
    if let Some(platform) = optional_str(manifest, "platform")? {
        if platform != "win" {
            return Err(format!("platform {platform:?} 不受支持（当前仅 win）"));
        }
    }
    if let Some(arch) = optional_str(manifest, "arch")? {
        if arch != "x86_64" && arch != "aarch64" {
            return Err(format!("arch {arch:?} 不受支持（仅 x86_64/aarch64）"));
        }
    }

    let exe_name = required_str(manifest, "exe_name")?;
    if exe_name.contains('/') || exe_name.contains('\\') || exe_name == "." || exe_name == ".." {
        return Err(format!("exe_name {exe_name:?} 必须是纯文件名，不能含路径"));
    }

    if let Some(min) = optional_str(manifest, "min_supported_version")? {
        validate_version(min)
            .map_err(|error| format!("min_supported_version {min:?} 不合法：{error}"))?;
    }
    if let Some(pub_date) = optional_str(manifest, "pub_date")? {
        validate_pub_date(pub_date)?;
    }
    // Q-F7：与 canonical_bytes 同一条规则——notes 必须是字符串或 null，否则拒绝签名。
    optional_str(manifest, "notes")?;

    let full = manifest.get("full").ok_or("清单缺少 full")?;
    validate_package(full, "full", "full/")?;

    if let Some(items) = manifest.get("deltas") {
        let items = items.as_array().ok_or("deltas 必须是数组")?;
        let mut seen = std::collections::HashSet::new();
        for (index, item) in items.iter().enumerate() {
            let from = required_str(item, "from")?;
            validate_version(from)
                .map_err(|error| format!("deltas[{index}].from {from:?} 不合法：{error}"))?;
            if !seen.insert(from.to_string()) {
                return Err(format!("deltas 里 from={from} 重复，同一基线只能有一个差量包"));
            }
            validate_package(item, &format!("deltas[{index}]"), "deltas/")?;
        }
    }
    Ok(())
}

/// 版本号收紧为纯 `x.y.z`：不接受 `v` 前缀，也不接受 `-预发布` / `+构建` 后缀。
///
/// 客户端 `parse_version` 虽然容忍这些写法，但发布链（PS1、db 脚本、清单文件名）
/// 一律按 `x.y.z` 拼接，签名侧放宽只会签出一份后续步骤对不上的清单。
fn validate_version(version: &str) -> Result<(), String> {
    let parts: Vec<&str> = version.split('.').collect();
    if parts.len() != 3 {
        return Err("需要恰好 3 段数字（形如 1.0.2），不接受 v 前缀或后缀".to_string());
    }
    for part in parts {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(format!("{part:?} 不是数字"));
        }
        part.parse::<u64>()
            .map_err(|_| format!("{part:?} 溢出 u64"))?;
    }
    Ok(())
}

/// `pub_date` 只接受客户端解析的定长 UTC 格式，并核对字段范围：
/// 时 0..=23、分/秒 0..=59、日 1..=当月天数（含闰年 2 月 29 日）。
///
/// 客户端 `parse_utc_timestamp` 只把日限制在 1..=31，`2026-02-30` 会被当成 3 月 2 日；
/// 签名侧先拦住，免得签出一份时间语义漂移的清单。
fn validate_pub_date(text: &str) -> Result<(), String> {
    let bytes = text.as_bytes();
    let shaped = bytes.len() == 20
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b'T'
        && bytes[13] == b':'
        && bytes[16] == b':'
        && bytes[19] == b'Z';
    if !shaped {
        return Err(format!("pub_date {text:?} 应为 YYYY-MM-DDTHH:MM:SSZ"));
    }
    let digits_ok = bytes
        .iter()
        .enumerate()
        .all(|(index, byte)| matches!(index, 4 | 7 | 10 | 13 | 16 | 19) || byte.is_ascii_digit());
    if !digits_ok {
        return Err(format!("pub_date {text:?} 含非数字字符"));
    }
    let number = |start: usize, end: usize| -> u32 {
        bytes[start..end]
            .iter()
            .fold(0u32, |value, byte| value * 10 + u32::from(byte - b'0'))
    };
    let year = number(0, 4);
    let month = number(5, 7);
    let day = number(8, 10);
    let hour = number(11, 13);
    let minute = number(14, 16);
    let second = number(17, 19);
    if !(1..=12).contains(&month) {
        return Err(format!("pub_date {text:?} 的月份 {month} 超出 1-12"));
    }
    if day == 0 || day > days_in_month(year, month) {
        return Err(format!(
            "pub_date {text:?} 的日期 {day} 超出 {year}-{month:02} 的天数"
        ));
    }
    if hour > 23 {
        return Err(format!("pub_date {text:?} 的小时 {hour} 超出 0-23"));
    }
    if minute > 59 || second > 59 {
        return Err(format!("pub_date {text:?} 的分钟/秒超出 0-59"));
    }
    Ok(())
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn is_leap_year(year: u32) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

/// 校验一个安装包描述：相对路径必须落在指定子目录下，sha256 是 64 位 hex，size > 0。
fn validate_package(package: &Value, label: &str, required_prefix: &str) -> Result<(), String> {
    let url = required_str(package, "url")?;
    validate_relative_url(url, required_prefix)
        .map_err(|error| format!("{label}.url {url:?} 不合法：{error}"))?;
    let sha256 = required_str(package, "sha256")?;
    if sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!("{label}.sha256 {sha256:?} 必须是 64 位 hex"));
    }
    if sha256.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return Err(format!("{label}.sha256 必须是小写 hex"));
    }
    if required_u64(package, "size")? == 0 {
        return Err(format!("{label}.size 必须大于 0"));
    }
    Ok(())
}

/// 包地址只允许「裸相对路径」且落在清单目录的指定子目录内。
///
/// 拒绝：绝对路径、协议相对地址、反斜杠、`?` / `#` / `%`、空段与 `.` / `..` 段，
/// 以及 `full/`、`deltas/` 前缀之后为空（`full/` 本身不是文件）。
/// 之所以比客户端 `resolve_url` 更严：清单 URL 会被拼进文件路径与 SQL 字面量，
/// 多出来的查询串、片段或百分号编码只会让下游对不上同一个文件。
fn validate_relative_url(url: &str, required_prefix: &str) -> Result<(), String> {
    if url.starts_with('/') || url.contains("://") || url.starts_with("//") {
        return Err("必须是相对路径（不能是绝对地址或协议相对地址）".to_string());
    }
    if url.contains('\\') {
        return Err("不能含反斜杠".to_string());
    }
    if url.contains('?') || url.contains('#') || url.contains('%') {
        return Err("不能含 ? # %（不接收查询串、片段或百分号编码）".to_string());
    }
    if url.split('/').any(|part| part.is_empty()) {
        return Err("不能含空路径段".to_string());
    }
    if url.split('/').any(|part| part == "." || part == "..") {
        return Err("不能含 . 或 .. 路径段".to_string());
    }
    let rest = url
        .strip_prefix(required_prefix)
        .ok_or_else(|| format!("必须以 {required_prefix} 开头"))?;
    if rest.is_empty() {
        return Err(format!("{required_prefix} 之后必须是非空文件名"));
    }
    Ok(())
}

fn encode_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

fn decode_hex<const N: usize>(text: &str) -> Result<[u8; N], String> {
    let text = text.trim();
    if text.len() != N * 2 {
        return Err(format!("hex 长度应为 {}，实际 {}", N * 2, text.len()));
    }
    let mut bytes = [0u8; N];
    for (index, chunk) in text.as_bytes().chunks_exact(2).enumerate() {
        let high = hex_digit(chunk[0])?;
        let low = hex_digit(chunk[1])?;
        bytes[index] = (high << 4) | low;
    }
    Ok(bytes)
}

fn hex_digit(byte: u8) -> Result<u8, String> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(format!("非法 hex 字符 {}", char::from(byte))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> Value {
        json!({
            "version": "1.0.1",
            "platform": "win",
            "arch": "x86_64",
            "notes": "修复若干问题",
            "pub_date": "2026-11-23T00:00:00Z",
            "exe_name": "AmoebaRecorder.exe",
            "mandatory": true,
            "min_supported_version": null,
            "message": "请更新",
            "full": {
                "url": "full/AmoebaRecorder-1.0.1.exe",
                "sha256": "da34faf8953cc07e1a78270b3389c5ba3faa362804a03fa090b134460578eabb",
                "size": 108616192
            },
            "deltas": [
                {"from": "1.0.0", "url": "deltas/1.0.0-1.0.1.patch.zst", "sha256": "8352e2ea7481f52b0ea6569c57adc8508dd037eb1a478867d5a1a05c492eae7c", "size": 22950515}
            ]
        })
    }

    /// 客户端 `update.rs` 的同名 golden 测试必须使用同一份常量；改规范化学段时两边一起改。
    #[test]
    fn canonical_bytes_match_the_client_golden() {
        let canonical = String::from_utf8(canonical_bytes(&sample()).unwrap()).unwrap();
        let expected = concat!(
            r#"{"scheme":"amb-update-manifest-v1","version":"1.0.1","exe_name":"AmoebaRecorder.exe","#,
            r#""mandatory":true,"min_supported_version":null,"message":"请更新","notes":"修复若干问题","#,
            r#""pub_date":"2026-11-23T00:00:00Z","full":{"url":"full/AmoebaRecorder-1.0.1.exe","#,
            r#""sha256":"da34faf8953cc07e1a78270b3389c5ba3faa362804a03fa090b134460578eabb","size":108616192},"#,
            r#""deltas":[{"from":"1.0.0","url":"deltas/1.0.0-1.0.1.patch.zst","#,
            r#""sha256":"8352e2ea7481f52b0ea6569c57adc8508dd037eb1a478867d5a1a05c492eae7c","size":22950515}]}"#
        );
        assert_eq!(canonical, expected);
    }

    #[test]
    fn canonical_is_independent_of_delta_order_and_extra_fields() {
        let mut a = sample();
        let mut b = sample();
        b["deltas"] = json!([
            {"from": "0.9.0", "url": "deltas/0.9.0-1.0.1.patch.zst", "sha256": "aa", "size": 1},
            {"from": "1.0.0", "url": "deltas/1.0.0-1.0.1.patch.zst", "sha256": "bb", "size": 2}
        ]);
        a["deltas"] = json!([
            {"from": "1.0.0", "url": "deltas/1.0.0-1.0.1.patch.zst", "sha256": "bb", "size": 2},
            {"from": "0.9.0", "url": "deltas/0.9.0-1.0.1.patch.zst", "sha256": "aa", "size": 1}
        ]);
        a["signature"] = json!("ignored");
        a["unknown"] = json!({"x": 1});
        assert_eq!(canonical_bytes(&a).unwrap(), canonical_bytes(&b).unwrap());
    }

    #[test]
    fn sign_then_verify_and_reject_tampering() {
        let seed = [7u8; 32];
        let signing = SigningKey::from_bytes(&seed);
        let public = encode_hex(signing.verifying_key().as_bytes());

        let dir = tempfile_dir();
        let key_path = dir.join("key");
        fs::write(&key_path, format!("{}\n", encode_hex(&seed))).unwrap();
        let manifest_path = dir.join("manifest.json");
        fs::write(&manifest_path, serde_json::to_string(&sample()).unwrap()).unwrap();
        let signed_path = dir.join("signed.json");
        sign(&key_path, &manifest_path, &signed_path).unwrap();
        verify(&signed_path, &public).unwrap();

        let mut tampered: Value =
            serde_json::from_str(&fs::read_to_string(&signed_path).unwrap()).unwrap();
        tampered["full"]["sha256"] = json!("00");
        fs::write(&signed_path, serde_json::to_string(&tampered).unwrap()).unwrap();
        assert!(verify(&signed_path, &public).is_err());

        let mut missing: Value =
            serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
        missing.as_object_mut().unwrap().remove("signature");
        fs::write(&signed_path, serde_json::to_string(&missing).unwrap()).unwrap();
        assert!(verify(&signed_path, &public).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn keygen_refuses_to_overwrite_without_force() {
        let dir = tempfile_dir();
        let key_path = dir.join("key");
        keygen(&key_path, false).unwrap();
        assert!(keygen(&key_path, false).is_err());
        keygen(&key_path, true).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    /// N13：Unix 下生成的私钥文件必须只有属主可读写。
    #[cfg(unix)]
    #[test]
    fn keygen_writes_owner_only_private_key() {
        use std::os::unix::fs::MetadataExt as _;
        let dir = tempfile_dir();
        let key_path = dir.join("key");
        keygen(&key_path, false).unwrap();
        let mode = fs::metadata(&key_path).unwrap().mode() & 0o777;
        assert_eq!(mode & 0o077, 0, "私钥不能对同组/其他用户开放：{mode:o}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// N13：`--force` 覆盖一个已有宽权限的私钥后，权限必须收回到 0600。
    #[cfg(unix)]
    #[test]
    fn keygen_force_overwrite_narrows_existing_mode() {
        use std::os::unix::fs::MetadataExt as _;
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile_dir();
        let key_path = dir.join("key");
        keygen(&key_path, false).unwrap();
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o644)).unwrap();
        keygen(&key_path, true).unwrap();
        let mode = fs::metadata(&key_path).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600, "覆盖后私钥权限应为 0600，实际 {mode:o}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// N15：合法清单应通过业务校验。
    #[test]
    fn valid_manifest_passes_business_validation() {
        validate_manifest(&sample()).unwrap();
    }

    /// N15：签前必须拒绝明显不该签的内容，避免浪费一次信任。
    #[test]
    fn signer_rejects_malformed_manifests() {
        let cases: Vec<(&str, Value)> = vec![
            ("version", {
                let mut value = sample();
                value["version"] = json!("garbage");
                value
            }),
            ("version-segments", {
                let mut value = sample();
                value["version"] = json!("1.0");
                value
            }),
            ("version-v-prefix", {
                let mut value = sample();
                value["version"] = json!("v1.0.1");
                value
            }),
            ("version-prerelease", {
                let mut value = sample();
                value["version"] = json!("1.0.1-beta.1");
                value
            }),
            ("version-build-metadata", {
                let mut value = sample();
                value["version"] = json!("1.0.1+build.7");
                value
            }),
            ("exe-name-path", {
                let mut value = sample();
                value["exe_name"] = json!("sub/dir/a.exe");
                value
            }),
            ("sha-short", {
                let mut value = sample();
                value["full"]["sha256"] = json!("abc");
                value
            }),
            ("sha-uppercase", {
                let mut value = sample();
                value["full"]["sha256"] = json!("DA34FAF8953CC07E1A78270B3389C5BA3FAA362804A03FA090B134460578EABB");
                value
            }),
            ("zero-size", {
                let mut value = sample();
                value["full"]["size"] = json!(0);
                value
            }),
            ("absolute-url", {
                let mut value = sample();
                value["full"]["url"] = json!("https://evil.example/x.exe");
                value
            }),
            ("protocol-relative-url", {
                let mut value = sample();
                value["full"]["url"] = json!("//evil.example/full/x.exe");
                value
            }),
            ("dotdot-url", {
                let mut value = sample();
                value["full"]["url"] = json!("full/../evil.exe");
                value
            }),
            ("single-dot-url", {
                let mut value = sample();
                value["full"]["url"] = json!("full/./x.exe");
                value
            }),
            ("empty-segment-url", {
                let mut value = sample();
                value["full"]["url"] = json!("full//x.exe");
                value
            }),
            ("prefix-only-url", {
                let mut value = sample();
                value["full"]["url"] = json!("full/");
                value
            }),
            ("query-url", {
                let mut value = sample();
                value["full"]["url"] = json!("full/x.exe?download=1");
                value
            }),
            ("fragment-url", {
                let mut value = sample();
                value["full"]["url"] = json!("full/x.exe#frag");
                value
            }),
            ("percent-url", {
                let mut value = sample();
                value["full"]["url"] = json!("full/x%2eexe");
                value
            }),
            ("backslash-url", {
                let mut value = sample();
                value["full"]["url"] = json!("full\\x.exe");
                value
            }),
            ("wrong-subdir", {
                let mut value = sample();
                value["full"]["url"] = json!("deltas/x.patch.zst");
                value
            }),
            ("delta-absolute", {
                let mut value = sample();
                value["deltas"][0]["url"] = json!("/etc/passwd");
                value
            }),
            ("delta-query", {
                let mut value = sample();
                value["deltas"][0]["url"] = json!("deltas/1.0.0-1.0.1.patch.zst?x=1");
                value
            }),
            ("delta-prefix-only", {
                let mut value = sample();
                value["deltas"][0]["url"] = json!("deltas/");
                value
            }),
            ("delta-duplicate-base", {
                let mut value = sample();
                value["deltas"] = json!([
                    {"from": "1.0.0", "url": "deltas/a.zst", "sha256": "aa".repeat(32), "size": 1},
                    {"from": "1.0.0", "url": "deltas/b.zst", "sha256": "bb".repeat(32), "size": 2}
                ]);
                value
            }),
            ("delta-from-prerelease", {
                let mut value = sample();
                value["deltas"][0]["from"] = json!("1.0.0-rc.1");
                value
            }),
            ("bad-pub-date", {
                let mut value = sample();
                value["pub_date"] = json!("2026-11-23 00:00:00");
                value
            }),
            ("pub-date-month", {
                let mut value = sample();
                value["pub_date"] = json!("2026-13-01T00:00:00Z");
                value
            }),
            ("pub-date-day", {
                let mut value = sample();
                value["pub_date"] = json!("2026-02-30T00:00:00Z");
                value
            }),
            ("pub-date-leap-ok-but-not-leap-year", {
                let mut value = sample();
                value["pub_date"] = json!("2026-02-29T00:00:00Z");
                value
            }),
            ("pub-date-hour", {
                let mut value = sample();
                value["pub_date"] = json!("2026-11-23T24:00:00Z");
                value
            }),
            ("pub-date-minute", {
                let mut value = sample();
                value["pub_date"] = json!("2026-11-23T00:60:00Z");
                value
            }),
            ("pub-date-second", {
                let mut value = sample();
                value["pub_date"] = json!("2026-11-23T00:00:60Z");
                value
            }),
            ("pub-date-zero-day", {
                let mut value = sample();
                value["pub_date"] = json!("2026-11-00T00:00:00Z");
                value
            }),
            ("min-version", {
                let mut value = sample();
                value["min_supported_version"] = json!("v1");
                value
            }),
            ("min-version-v-prefix", {
                let mut value = sample();
                value["min_supported_version"] = json!("v1.0.1");
                value
            }),
            // Q-F7：notes 类型写错时必须拒绝签名，否则工具打印 OK、客户端却整份拒收。
            ("notes-number", {
                let mut value = sample();
                value["notes"] = json!(123);
                value
            }),
            ("notes-bool", {
                let mut value = sample();
                value["notes"] = json!(true);
                value
            }),
            ("notes-array", {
                let mut value = sample();
                value["notes"] = json!(["a"]);
                value
            }),
            ("notes-object", {
                let mut value = sample();
                value["notes"] = json!({"text": "a"});
                value
            }),
        ];
        for (name, manifest) in cases {
            assert!(
                validate_manifest(&manifest).is_err(),
                "{name} 应被拒绝，实际通过"
            );
        }
    }

    /// 时间/版本/URL 的边界：这些写法必须放行（避免把校验写成过严）。
    #[test]
    fn validation_accepts_boundary_values() {
        for date in [
            "2026-02-28T23:59:59Z",
            "2024-02-29T00:00:00Z", // 闰年
            "2000-02-29T12:00:00Z", // 400 整除
            "2026-12-31T23:59:59Z",
            "2026-01-01T00:00:00Z",
        ] {
            validate_pub_date(date).unwrap_or_else(|error| panic!("{date} 应通过：{error}"));
        }
        // 1900 不是闰年（100 整除但非 400）
        assert!(validate_pub_date("1900-02-29T00:00:00Z").is_err());

        for url in ["full/a-1.0.1.exe", "deltas/1.0.0-1.0.1.patch.zst"] {
            let prefix = if url.starts_with("full/") { "full/" } else { "deltas/" };
            validate_relative_url(url, prefix).unwrap_or_else(|error| panic!("{url} 应通过：{error}"));
        }

        for version in ["0.0.0", "1.0.2", "10.20.30"] {
            validate_version(version).unwrap_or_else(|error| panic!("{version} 应通过：{error}"));
        }
    }

    /// N15：业务校验不改变 canonical bytes（golden 仍然一致）。
    #[test]
    fn validation_does_not_change_canonical_bytes() {
        let manifest = sample();
        let before = canonical_bytes(&manifest).unwrap();
        validate_manifest(&manifest).unwrap();
        let after = canonical_bytes(&manifest).unwrap();
        assert_eq!(before, after);
    }

    /// Q-F7：缺失与 null 的 notes 仍按空串进入 canonical，不能把修复写成过严。
    #[test]
    fn missing_or_null_notes_canonicalize_to_empty_string() {
        for manifest in [
            {
                let mut value = sample();
                value.as_object_mut().unwrap().remove("notes");
                value
            },
            {
                let mut value = sample();
                value["notes"] = Value::Null;
                value
            },
        ] {
            let canonical = String::from_utf8(canonical_bytes(&manifest).unwrap()).unwrap();
            assert!(
                canonical.contains(r#","notes":"","#),
                "缺失/null 的 notes 应规范化为空串：{canonical}"
            );
            validate_manifest(&manifest).expect("缺失/null 的 notes 是合法清单");
        }
    }

    /// Q-F7：非字符串 notes 在 canonical 阶段就拒绝，不能静默变空串。
    #[test]
    fn canonical_bytes_rejects_non_string_notes() {
        for notes in [json!(123), json!(true), json!(["a"]), json!({"text": "a"})] {
            let mut manifest = sample();
            manifest["notes"] = notes.clone();
            let error = canonical_bytes(&manifest).expect_err("非字符串 notes 应被拒绝");
            assert!(error.contains("notes"), "{notes} 的错误应点名 notes：{error}");
        }
    }

    /// Q-F4：写私钥失败时不能留下半截或宽权限文件，也不能破坏旧私钥。
    #[cfg(unix)]
    #[test]
    fn failed_private_key_write_leaves_no_partial_file() {
        let dir = tempfile_dir();
        // 父路径是普通文件 => 建临时文件必然失败（ENOTDIR）。比依赖目录权限更确定，
        // 以 root 跑的 CI 也不会让 0o500 失效。
        let blocker = dir.join("blocker");
        fs::write(&blocker, b"x").unwrap();
        let key_path = blocker.join("key");
        let error = write_private_key(&key_path, "secret\n").expect_err("写入应失败");
        assert!(error.contains("写入私钥"), "{error}");
        assert!(!key_path.exists(), "失败后不应留下私钥文件");
        assert!(!blocker.join("key").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Q-F4：--force 覆盖时旧私钥在失败路径上必须原样保留，重试不会撞「已存在拒绝覆盖」。
    #[cfg(unix)]
    #[test]
    fn failed_overwrite_keeps_the_previous_key_intact() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile_dir();
        let key_path = dir.join("key");
        keygen(&key_path, false).unwrap();
        let before = fs::read_to_string(&key_path).unwrap();
        let mode_before = fs::metadata(&key_path).unwrap().mode() & 0o777;
        // 把目录改成不可写：临时文件写不进去，覆盖动作整体失败。
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        if fs::write(dir.join("probe"), b"x").is_ok() {
            // root 无视目录权限时这个用例没有意义，直接清理跳过。
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            let _ = fs::remove_file(dir.join("probe"));
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        let error = write_private_key(&key_path, "new-secret\n").expect_err("不可写目录应报错");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(error.contains("写入私钥"), "{error}");
        assert_eq!(
            fs::read_to_string(&key_path).unwrap(),
            before,
            "失败后旧私钥内容必须原样保留"
        );
        assert_eq!(
            fs::metadata(&key_path).unwrap().mode() & 0o777,
            mode_before,
            "失败后旧私钥权限不能被改动"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn tempfile_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "update-sign-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }
}
