use futures::StreamExt;
use reqwest::header::{COOKIE, REFERER, USER_AGENT};
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;
use url::Url;

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36";

type MaybeStr<'a> = Option<&'a str>;

/// 抖音媒体 CDN 白名单。只允许这些主机，避免把解析结果拼成任意 URL 造成 SSRF。
const ALLOWED_HOSTS: &[&str] = &[
    "douyinvod.com",
    "douyin.com",
    "douyinpic.com",
    "douyinstatic.com",
    "byteimg.com",
    "snssdk.com",
    "bytecdn.cn",
    "ibytedtos.com",
    "pstatp.com",
    "zijieapi.com",
    "bytedance.com",
];

pub fn host_allowed(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    ALLOWED_HOSTS
        .iter()
        .any(|allowed| host == *allowed || host.ends_with(&format!(".{allowed}")))
}

/// 文件名/目录名清洗：保留中文与常见字符，去掉 Windows 非法字符、控制字符、末尾点和空格。
pub fn safe_component(input: &str, max_chars: usize) -> String {
    let mut output = String::new();
    for ch in input.chars() {
        if ch.is_control() || matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
            continue;
        }
        if ch.is_whitespace() {
            if !output.ends_with('_') {
                output.push('_');
            }
            continue;
        }
        output.push(ch);
        if output.chars().count() >= max_chars {
            break;
        }
    }
    let trimmed = output.trim_matches(|c| c == '.' || c == ' ' || c == '_');
    if trimmed.is_empty() {
        "untitled".to_string()
    } else {
        trimmed.to_string()
    }
}

/// 稳定的作者目录：昵称 + sec_uid 末尾 12 位。sec_uid 变化/缺失时退回 uid。
pub fn author_dir(root: &Path, author: &str, sec_uid: &str) -> PathBuf {
    let filtered: String = sec_uid
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '_' || *ch == '-')
        .collect();
    let suffix: String = filtered
        .chars()
        .rev()
        .take(12)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    let suffix = if suffix.is_empty() {
        "unknown".to_string()
    } else {
        suffix
    };
    root.join(format!("{}_{}", safe_component(author, 40), suffix))
}

pub fn extension_from(url: &str, content_type: MaybeStr<'_>, default: &str) -> String {
    let path = Url::parse(url)
        .ok()
        .map(|parsed| parsed.path().to_ascii_lowercase())
        .unwrap_or_default();
    for ext in ["mp4", "m4a", "mp3", "jpg", "jpeg", "png", "webp", "heic"] {
        if path.ends_with(&format!(".{ext}")) {
            return if ext == "jpeg" {
                "jpg".to_string()
            } else {
                ext.to_string()
            };
        }
    }
    if let Some(content_type) = content_type {
        let value = content_type.to_ascii_lowercase();
        for (needle, ext) in [
            ("video/mp4", "mp4"),
            ("audio/mp4", "m4a"),
            ("audio/mpeg", "mp3"),
            ("image/jpeg", "jpg"),
            ("image/png", "png"),
            ("image/webp", "webp"),
            ("image/heic", "heic"),
        ] {
            if value.contains(needle) {
                return ext.to_string();
            }
        }
    }
    default.to_string()
}

/// 流式下载到 `.part`，完成后原子改名。已存在且非空的文件直接跳过。
pub async fn download_asset(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    referer: &str,
    cookie: MaybeStr<'_>,
) -> Result<u64, String> {
    if let Ok(meta) = tokio::fs::metadata(dest).await
        && meta.is_file()
        && meta.len() > 0
    {
        return Ok(meta.len());
    }

    let parsed = Url::parse(url).map_err(|_| "媒体地址格式不正确".to_string())?;
    if parsed.scheme() != "https" {
        return Err("媒体地址必须是 https".to_string());
    }
    if !parsed.host_str().is_some_and(host_allowed) {
        return Err(format!(
            "不允许的媒体域名: {}",
            parsed.host_str().unwrap_or("")
        ));
    }

    let mut request = client
        .get(url)
        .header(USER_AGENT, UA)
        .header(REFERER, referer);
    if let Some(cookie) = cookie {
        request = request.header(COOKIE, cookie);
    }
    let response = request
        .send()
        .await
        .map_err(|err| format!("下载请求失败: {err}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("下载返回 {status}"));
    }
    if let Some(host) = response.url().host_str()
        && !host_allowed(host)
    {
        return Err(format!("下载重定向到了不允许的域名: {host}"));
    }

    download_response(response, dest).await
}

/// 把已建立的响应体流式写入 `.part`，只有完整性校验通过才原子改名为成品。
/// 任何异常（空响应、短响应、流中断）都只留下 `.part`，绝不当作成品或进入 history。
async fn download_response(response: reqwest::Response, dest: &Path) -> Result<u64, String> {
    let declared_len = response.content_length();
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|err| format!("创建目录失败: {err}"))?;
    }
    let part = part_path(dest);
    let mut file = tokio::fs::File::create(&part)
        .await
        .map_err(|err| format!("创建文件失败: {err}"))?;
    let mut stream = response.bytes_stream();
    let mut written: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|err| format!("读取下载流失败: {err}"))?;
        file.write_all(&chunk)
            .await
            .map_err(|err| format!("写入文件失败: {err}"))?;
        written += chunk.len() as u64;
    }
    verify_written_len(declared_len, written, dest)?;
    file.flush()
        .await
        .map_err(|err| format!("刷新文件失败: {err}"))?;
    drop(file);
    tokio::fs::rename(&part, dest)
        .await
        .map_err(|err| format!("重命名文件失败: {err}"))?;
    Ok(written)
}

/// 完整性判定：空响应绝不能改名成 0 字节成品；服务端给出精确长度时必须逐字节一致。
///
/// 单独抽成函数是必要的——短包在 hyper 传输层通常已经以流错误暴露
/// （见 `rejects_short_body_with_declared_length_and_keeps_part`），
/// 这条显式比对是纵深防御的第二道，只能靠单元测试覆盖，否则永远是不可达代码。
fn verify_written_len(declared_len: Option<u64>, written: u64, dest: &Path) -> Result<(), String> {
    if written == 0 {
        return Err(format!("下载内容为空：{}", dest.display()));
    }
    if let Some(expected) = declared_len
        && written != expected
    {
        return Err(format!(
            "下载长度不符：声明 {expected} 字节，实际 {written} 字节（{}）",
            dest.display()
        ));
    }
    Ok(())
}

fn part_path(dest: &Path) -> PathBuf {
    let mut name = dest
        .file_name()
        .map(|value| value.to_os_string())
        .unwrap_or_default();
    name.push(".part");
    dest.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_only_known_cdns() {
        assert!(host_allowed("v11-weba.douyinvod.com"));
        assert!(host_allowed("p3-sign.douyinpic.com"));
        assert!(host_allowed("douyin.com"));
        assert!(!host_allowed("evil.com"));
        assert!(!host_allowed("douyinvod.com.evil.com"));
    }

    #[test]
    fn sanitizes_windows_names() {
        assert_eq!(safe_component("a/b:c*?\"<>|d", 80), "abcd");
        assert_eq!(safe_component("  .hello.  ", 80), "hello");
        assert_eq!(safe_component("", 80), "untitled");
    }

    #[test]
    fn keeps_stable_author_suffix() {
        let dir = author_dir(Path::new("root"), "作者", "MS4wLjABAAAA1234567890");
        assert!(dir.to_string_lossy().contains("1234567890"));
    }

    async fn serve_once(content_length: Option<usize>, body: &'static [u8]) -> (String, tokio::task::JoinHandle<()>) {
        use axum::response::Response;
        let app = axum::Router::new().route(
            "/asset",
            axum::routing::get(move || async move {
                let mut builder = Response::builder();
                if let Some(len) = content_length {
                    builder = builder.header("content-length", len);
                }
                builder.body(axum::body::Body::from(body)).unwrap()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}/asset"), handle)
    }

    #[tokio::test]
    async fn rejects_empty_body_and_keeps_part() {
        let (url, server) = serve_once(Some(0), b"").await;
        let client = reqwest::Client::new();
        let resp = client.get(&url).send().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("empty.mp4");
        let err = download_response(resp, &dest).await.unwrap_err();
        assert!(err.contains("为空"), "unexpected error: {err}");
        assert!(!dest.exists(), "空响应绝不能生成成品");
        assert!(part_path(&dest).exists(), "异常应保留 .part 便于诊断");
        server.abort();
    }

    /// 声明 10 字节却只发 3 字节的短包，连接随即断开。
    ///
    /// 不能用 axum 构造：hyper 服务端会直接 panic（`payload claims content-length of 3,
    /// custom content-length header claims 10`），根本发不出这种非法报文。这里用裸 TCP
    /// 手写 HTTP/1.1 响应，才真正复刻了 CDN 中途断流的现场。
    #[tokio::test]
    async fn rejects_short_body_with_declared_length_and_keeps_part() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            // 必须先消费请求再关闭：Windows 上对未读完数据的 socket 直接 close 会发 RST
            // （WSAECONNABORTED 10053），客户端连响应头都读不到，测的就不是「短包」了。
            let mut scratch = [0u8; 1024];
            let _ = socket.read(&mut scratch).await.unwrap();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc")
                .await
                .unwrap();
            socket.flush().await.unwrap();
            // 优雅关闭（FIN）而不是 drop（RST），让客户端看到「正常结束但少 7 字节」。
            let _ = socket.shutdown().await;
        });
        let client = reqwest::Client::new();
        let resp = client
            .get(format!("http://{addr}/asset"))
            .send()
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("short.mp4");
        let err = download_response(resp, &dest).await.unwrap_err();
        // 短包在传输层就暴露（hyper: IncompleteMessage），不会走完流。
        assert!(err.contains("读取下载流失败"), "unexpected error: {err}");
        assert!(!dest.exists(), "短响应绝不能改名成成品");
        assert!(part_path(&dest).exists(), "异常应保留 .part");
        server.abort();
    }

    #[test]
    fn verifies_declared_content_length() {
        // 显式比对是纵深防御的第二道，正常路径已被 hyper 拦下，必须直接单测。
        let dest = Path::new("x.mp4");
        assert!(verify_written_len(None, 7, dest).is_ok());
        assert!(verify_written_len(Some(7), 7, dest).is_ok());
        let err = verify_written_len(Some(10), 3, dest).unwrap_err();
        assert!(err.contains("长度不符"), "unexpected error: {err}");
        let err = verify_written_len(Some(10), 0, dest).unwrap_err();
        assert!(err.contains("为空"), "unexpected error: {err}");
    }

    /// chunked 响应：长度未知，written>0 即视为成功。
    ///
    /// `serve_once` 用 `Body::from(&'static [u8])`，长度已知，hyper 会自动补上
    /// Content-Length，构造不出 chunked。必须用流式 body 才是真的 `Transfer-Encoding: chunked`。
    #[tokio::test]
    async fn accepts_chunked_response_without_content_length() {
        use axum::response::Response;
        let app = axum::Router::new().route(
            "/asset",
            axum::routing::get(|| async {
                let chunks = futures::stream::iter(vec![
                    Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"chunked")),
                    Ok(bytes::Bytes::from_static(b"-ok")),
                ]);
                Response::builder()
                    .body(axum::body::Body::from_stream(chunks))
                    .unwrap()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = reqwest::Client::new();
        let resp = client
            .get(format!("http://{addr}/asset"))
            .send()
            .await
            .unwrap();
        assert!(
            resp.content_length().is_none(),
            "流式响应不应带精确长度"
        );
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("chunked.mp4");
        let written = download_response(resp, &dest).await.unwrap();
        assert_eq!(written, b"chunked-ok".len() as u64);
        assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"chunked-ok");
        assert!(!part_path(&dest).exists(), "成功后 .part 应被改名消费");
        server.abort();
    }

    #[tokio::test]
    async fn accepts_exact_content_length() {
        let (url, server) = serve_once(Some(5), b"hello").await;
        let client = reqwest::Client::new();
        let resp = client.get(&url).send().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("exact.mp4");
        let written = download_response(resp, &dest).await.unwrap();
        assert_eq!(written, 5);
        assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"hello");
        server.abort();
    }
}
