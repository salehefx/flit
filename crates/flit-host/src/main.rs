//! Browser native-messaging host for Flit (`flit-host.exe`).
//!
//! Speaks the Chromium native-messaging framing on stdin/stdout (4-byte little-endian length +
//! UTF-8 JSON). Each invocation handles one request, forwards it to the running Flit app over an
//! authenticated local named pipe, writes one JSON response and exits.

use std::io::{self, Read, Write};
use std::time::Duration;

use flit_core::paths;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const PIPE_TIMEOUT: Duration = Duration::from_millis(1800);

fn read_native_message() -> io::Result<Option<Value>> {
    let stdin = io::stdin();
    let mut handle = stdin.lock();
    let mut len_buf = [0u8; 4];
    match handle.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("native message length {len} is out of range"),
        ));
    }
    let mut bytes = vec![0u8; len];
    handle.read_exact(&mut bytes)?;
    let value = serde_json::from_slice(&bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid JSON: {e}")))?;
    Ok(Some(value))
}

fn write_native_message(value: &Value) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "response too large",
        ));
    }
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    handle.write_all(&(bytes.len() as u32).to_le_bytes())?;
    handle.write_all(&bytes)?;
    handle.flush()
}

fn refusal(reason: &str) -> Value {
    json!({ "ok": false, "accepted": false, "running": false, "reason": reason })
}

#[cfg(windows)]
async fn forward_to_app(request: &Value) -> Value {
    use tokio::net::windows::named_pipe::ClientOptions;

    let token = match std::fs::read_to_string(paths::ipc_token_path()) {
        Ok(token) => token.trim().to_string(),
        Err(_) => return refusal("not_running"),
    };
    if token.is_empty() {
        return refusal("not_running");
    }
    let stream = match ClientOptions::new().open(paths::IPC_PIPE_NAME) {
        Ok(stream) => stream,
        Err(_) => return refusal("not_running"),
    };
    let envelope = json!({ "token": token, "request": request }).to_string();
    let exchange = async {
        let (read_half, mut write_half) = tokio::io::split(stream);
        write_half.write_all(envelope.as_bytes()).await?;
        write_half.write_all(b"\n").await?;
        write_half.flush().await?;
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "app closed the pipe without a response",
            ));
        }
        Ok::<String, io::Error>(line)
    };

    match tokio::time::timeout(PIPE_TIMEOUT, exchange).await {
        Ok(Ok(line)) => match serde_json::from_str::<Value>(line.trim()) {
            Ok(value) => {
                // Accept either a bare host response object or an envelope with a `response` field.
                if let Some(response) = value.get("response").filter(|v| v.is_object()) {
                    response.clone()
                } else if value.is_object() {
                    value
                } else {
                    refusal("app_error")
                }
            }
            Err(_) => refusal("app_error"),
        },
        Ok(Err(_)) => refusal("not_running"),
        Err(_) => refusal("app_error"),
    }
}

#[cfg(not(windows))]
async fn forward_to_app(_request: &Value) -> Value {
    refusal("not_running")
}

fn main() {
    let message = match read_native_message() {
        Ok(Some(value)) => value,
        Ok(None) => return,
        Err(e) => {
            eprintln!("flit-host: could not read native message: {e}");
            let _ = write_native_message(&json!({
                "ok": false, "accepted": false, "running": false, "reason": "invalid_request"
            }));
            std::process::exit(1);
        }
    };

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("flit-host: could not start runtime: {e}");
            let _ = write_native_message(&refusal("not_running"));
            std::process::exit(1);
        }
    };
    let response = runtime.block_on(forward_to_app(&message));
    if let Err(e) = write_native_message(&response) {
        eprintln!("flit-host: could not write response: {e}");
        std::process::exit(1);
    }
}
