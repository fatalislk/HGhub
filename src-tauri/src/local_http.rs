//! iOS 专用：把媒体（封面 / m3u8 / 分片 / key）从自定义协议搬到 127.0.0.1 的本地 HTTP 服务。
//!
//! 原因：WKWebView 的 `<video>` / `<audio>` 由独立的媒体进程加载，**不会**经过
//! `WKURLSchemeHandler`，所以 `hg://localhost/hls?u=…` 必然触发
//! `MEDIA_ERR_SRC_NOT_SUPPORTED`（表现为点播放一直转圈）。媒体只认
//! http / https / blob，因此这里起一个极简 HTTP/1.1 服务，逻辑全部复用
//! [`crate::media::handle`]，ui 协议仍保留给 fetch/XHR 资源。
//!
//! 只监听 127.0.0.1，不对外暴露；每个连接一个线程（HLS 并发很低，足够）。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};

/// 必须与 `media::LOCAL_ORIGIN`（iOS）和前端 `src/api.ts` 的 `LOCAL` 一致。
pub const PORT: u16 = 47131;

/// 同步 bind（保证前端第一次请求时已在监听），accept 循环放到后台线程。
pub fn start() {
    let addr = format!("127.0.0.1:{PORT}");
    let listener = match TcpListener::bind(&addr) {
        Ok(listener) => listener,
        Err(err) => {
            crate::playback_log::record(
                "localhost.bind_failed",
                serde_json::json!({ "port": PORT, "error": err.to_string() }),
            );
            return;
        }
    };
    crate::playback_log::record("localhost.ready", serde_json::json!({ "port": PORT }));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let _ = serve(stream);
            });
        }
    });
}

fn serve(mut stream: TcpStream) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(20)));
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(60)));

    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    loop {
        let read = match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        buf.extend_from_slice(&chunk[..read]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 32 * 1024 {
            break;
        }
    }

    let head = String::from_utf8_lossy(&buf);
    let request_line = head.lines().next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path.to_string(), query.to_string()),
        None => (target, String::new()),
    };

    if method == "OPTIONS" {
        let head = "HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: *\r\n\
                    Access-Control-Allow-Headers: *\r\nAccess-Control-Allow-Methods: GET, HEAD, OPTIONS\r\n\
                    Connection: close\r\n\r\n";
        stream.write_all(head.as_bytes())?;
        return Ok(());
    }

    let response = tauri::async_runtime::block_on(crate::media::handle(
        &path,
        &query,
        crate::media::LOCAL_ORIGIN,
    ));

    let status = response.status().as_u16();
    let mut out = Vec::with_capacity(256 + response.body().len());
    out.extend_from_slice(
        format!("HTTP/1.1 {status} {}\r\n", reason(status)).as_bytes(),
    );
    for (name, value) in response.headers() {
        if let Ok(value) = value.to_str() {
            out.extend_from_slice(format!("{}: {}\r\n", name.as_str(), value).as_bytes());
        }
    }
    out.extend_from_slice(
        b"Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: *\r\n\
          Access-Control-Allow-Methods: GET, HEAD, OPTIONS\r\nConnection: close\r\n\r\n",
    );
    if method != "HEAD" {
        out.extend_from_slice(response.body());
    }
    stream.write_all(&out)?;
    stream.flush()
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        206 => "Partial Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        416 => "Range Not Satisfiable",
        502 => "Bad Gateway",
        _ => "OK",
    }
}
