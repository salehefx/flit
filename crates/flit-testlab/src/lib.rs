//! A tiny controllable HTTP/1.1 server used by Flit's tests and manual development.
//!
//! Routes:
//! - `/file`                  normal range-capable file
//!   query: `drop_after=N`      truncate each response body to N bytes (server closes early)
//!          `delay_ms=N`        sleep N ms between body chunks
//!          `chunk_size=N`      body chunk size for delay (default 16 KiB)
//!          `filename=NAME`     add Content-Disposition attachment filename
//!          `error_first=N&error_status=500` fail the first N requests for this path
//! - `/norange`               ignore Range and return 200 with the whole body
//! - `/redirect`              302 to `/file`
//! - `/chunked`               200 without Content-Length, closes when the body ends
//! - `/empty`                 200 with Content-Length: 0
//! - `/status?code=NNN`       return an error status
//!
//! The file's bytes and ETag are held in `TestState` and can be changed while the server runs.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

pub struct TestState {
    data: Mutex<Vec<u8>>,
    etag: Mutex<String>,
    last_modified: Mutex<String>,
    counters: Mutex<HashMap<String, u64>>,
    pub request_count: AtomicU64,
}

impl TestState {
    pub fn data(&self) -> Vec<u8> {
        self.data.lock().unwrap().clone()
    }

    pub fn len(&self) -> usize {
        self.data.lock().unwrap().len()
    }

    pub fn set_data(&self, data: Vec<u8>) {
        *self.data.lock().unwrap() = data;
    }

    pub fn etag(&self) -> String {
        self.etag.lock().unwrap().clone()
    }

    pub fn set_etag(&self, etag: impl Into<String>) {
        *self.etag.lock().unwrap() = etag.into();
    }

    pub fn set_last_modified(&self, value: impl Into<String>) {
        *self.last_modified.lock().unwrap() = value.into();
    }

    pub fn requests_hit(&self) -> u64 {
        self.request_count.load(Ordering::SeqCst)
    }
}

pub struct TestServer {
    addr: SocketAddr,
    state: Arc<TestState>,
    join: Option<JoinHandle<()>>,
}

impl TestServer {
    pub async fn start(data: impl Into<Vec<u8>>) -> std::io::Result<Self> {
        let data = data.into();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let state = Arc::new(TestState {
            data: Mutex::new(data),
            etag: Mutex::new("\"flit-etag-1\"".to_string()),
            last_modified: Mutex::new("Wed, 16 Dec 2026 12:00:00 GMT".to_string()),
            counters: Mutex::new(HashMap::new()),
            request_count: AtomicU64::new(0),
        });
        let server_state = state.clone();
        let join = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let st = server_state.clone();
                        tokio::spawn(async move {
                            let _ = handle_connection(stream, st).await;
                        });
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            addr,
            state,
            join: Some(join),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn url(&self, path: &str) -> String {
        if path.starts_with('/') {
            format!("http://{}{}", self.addr, path)
        } else {
            format!("http://{}/{}", self.addr, path)
        }
    }

    pub fn state(&self) -> Arc<TestState> {
        self.state.clone()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(join) = self.join.take() {
            join.abort();
        }
    }
}

struct Request {
    method: String,
    target: String,
    headers: HashMap<String, String>,
}

async fn read_request(stream: &mut TcpStream) -> std::io::Result<Option<Request>> {
    let mut buf = Vec::with_capacity(4096);
    let mut temp = [0u8; 2048];
    loop {
        let n = stream.read(&mut temp).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&temp[..n]);
        if let Some(pos) = find_headers_end(&buf) {
            let head = &buf[..pos];
            let head = String::from_utf8_lossy(head);
            let mut lines = head.split("\r\n");
            let request_line = lines.next().unwrap_or_default();
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or("").to_string();
            let target = parts.next().unwrap_or("/").to_string();
            let mut headers = HashMap::new();
            for line in lines {
                if let Some((name, value)) = line.split_once(':') {
                    headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
                }
            }
            return Ok(Some(Request {
                method,
                target,
                headers,
            }));
        }
        if buf.len() > 128 * 1024 {
            return Ok(None);
        }
    }
}

fn find_headers_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

async fn handle_connection(mut stream: TcpStream, state: Arc<TestState>) -> std::io::Result<()> {
    let Some(req) = read_request(&mut stream).await? else {
        return Ok(());
    };
    state.request_count.fetch_add(1, Ordering::SeqCst);

    let (path, query) = match req.target.split_once('?') {
        Some((p, q)) => (p.to_string(), parse_query(q)),
        None => (req.target.clone(), HashMap::new()),
    };
    let head_only = req.method == "HEAD";

    if path == "/status" {
        let code = query
            .get("code")
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(500);
        let body = b"status";
        let resp = format!(
            "HTTP/1.1 {code} {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            reason_phrase(code),
            body.len()
        );
        stream.write_all(resp.as_bytes()).await?;
        if !head_only {
            stream.write_all(body).await?;
        }
        return Ok(());
    }

    if path == "/redirect" {
        let location = query
            .get("to")
            .cloned()
            .unwrap_or_else(|| "/file".to_string());
        let resp = format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(resp.as_bytes()).await?;
        return Ok(());
    }

    // `error_first` is keyed by path plus the counter key so tests can isolate routes.
    if let Some(n) = query.get("error_first").and_then(|v| v.parse::<u64>().ok()) {
        let key = format!("{path}?error_first={n}");
        let hit = {
            let mut counters = state.counters.lock().unwrap();
            let count = counters.entry(key).or_insert(0);
            *count += 1;
            *count <= n
        };
        if hit {
            let code = query
                .get("error_status")
                .and_then(|v| v.parse::<u16>().ok())
                .unwrap_or(503);
            let retry_after = query.get("retry_after").cloned();
            let mut resp = format!(
                "HTTP/1.1 {code} {}\r\nContent-Length: 5\r\nConnection: close\r\n",
                reason_phrase(code)
            );
            if let Some(ra) = retry_after {
                resp.push_str(&format!("Retry-After: {ra}\r\n"));
            }
            resp.push_str("\r\nretry");
            stream.write_all(resp.as_bytes()).await?;
            return Ok(());
        }
    }

    let data = state.data.lock().unwrap().clone();
    let total = data.len() as u64;
    let etag = state.etag.lock().unwrap().clone();
    let last_modified = state.last_modified.lock().unwrap().clone();

    if path == "/empty" {
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(resp.as_bytes()).await?;
        return Ok(());
    }

    if path == "/chunked" {
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nETag: {etag}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).await?;
        if !head_only {
            stream.write_all(&data).await?;
        }
        let _ = stream.shutdown().await;
        return Ok(());
    }

    let no_range = path == "/norange";
    let supports_range = !no_range && matches!(path.as_str(), "/file" | "/" | "/redirect-target");

    // If-Range: serve the whole file (200) when the validator does not match.
    let mut if_range_ok = true;
    if let Some(if_range) = req.headers.get("if-range") {
        let candidate = if_range.trim();
        if candidate == etag || candidate == last_modified {
            if_range_ok = true;
        } else {
            if_range_ok = false;
        }
    }

    let mut status = 200u16;
    let mut start = 0u64;
    let mut end_inclusive = total.saturating_sub(1);
    let mut partial = false;

    if supports_range && if_range_ok {
        if let Some(range_header) = req.headers.get("range") {
            match parse_range(range_header, total) {
                Some((s, e)) => {
                    start = s;
                    end_inclusive = e;
                    partial = true;
                    status = 206;
                }
                None => {
                    let resp = format!(
                        "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    stream.write_all(resp.as_bytes()).await?;
                    return Ok(());
                }
            }
        }
    }

    let mut body_end = if total == 0 {
        0
    } else {
        end_inclusive.saturating_add(1).min(total)
    };
    if body_end < start {
        body_end = start;
    }

    if let Some(drop_after) = query.get("drop_after").and_then(|v| v.parse::<u64>().ok()) {
        if drop_after > 0 && body_end.saturating_sub(start) > drop_after {
            body_end = start + drop_after;
        }
    }

    let body_len = body_end.saturating_sub(start);
    let mut headers = String::new();
    headers.push_str(&format!("HTTP/1.1 {status} {}\r\n", reason_phrase(status)));
    headers.push_str("Content-Type: application/octet-stream\r\n");
    headers.push_str(&format!("ETag: {etag}\r\n"));
    headers.push_str(&format!("Last-Modified: {last_modified}\r\n"));
    if supports_range {
        headers.push_str("Accept-Ranges: bytes\r\n");
    }
    if partial {
        headers.push_str(&format!(
            "Content-Range: bytes {start}-{}/{total}\r\n",
            body_end.saturating_sub(1)
        ));
    }
    if let Some(name) = query.get("filename") {
        headers.push_str(&format!(
            "Content-Disposition: attachment; filename=\"{name}\"\r\n"
        ));
    }
    headers.push_str(&format!("Content-Length: {body_len}\r\n"));
    headers.push_str("Connection: close\r\n\r\n");
    stream.write_all(headers.as_bytes()).await?;

    if head_only {
        return Ok(());
    }

    let body = if body_len == 0 {
        Vec::new()
    } else {
        data[start as usize..body_end as usize].to_vec()
    };
    let delay_ms = query
        .get("delay_ms")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let chunk_size = query
        .get("chunk_size")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(16 * 1024)
        .max(1);
    if delay_ms > 0 {
        for chunk in body.chunks(chunk_size) {
            if stream.write_all(chunk).await.is_err() {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
        }
    } else {
        let _ = stream.write_all(&body).await;
    }
    let _ = stream.shutdown().await;
    Ok(())
}

fn parse_query(q: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        map.insert(percent_decode(k), percent_decode(v));
    }
    map
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                if let Ok(byte) = u8::from_str_radix(&input[i + 1..i + 3], 16) {
                    out.push(byte);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn parse_range(header: &str, total: u64) -> Option<(u64, u64)> {
    let value = header.trim().strip_prefix("bytes=")?;
    if value.contains(',') {
        return None;
    }
    let (start_s, end_s) = value.split_once('-')?;
    if total == 0 {
        return None;
    }
    if start_s.is_empty() {
        // suffix range: last N bytes
        let suffix: u64 = end_s.trim().parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total.saturating_sub(suffix);
        return Some((start, total - 1));
    }
    let start: u64 = start_s.trim().parse().ok()?;
    if start >= total {
        return None;
    }
    let end = if end_s.trim().is_empty() {
        total - 1
    } else {
        end_s.trim().parse::<u64>().ok()?.min(total - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

fn reason_phrase(code: u16) -> &'static str {
    match code {
        200 => "OK",
        206 => "Partial Content",
        302 => "Found",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        416 => "Range Not Satisfiable",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    }
}
