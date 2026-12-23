//! Local IPC for Flit: authenticated Windows named pipe, browser native-messaging host
//! registration, and second-instance forwarding.

use std::time::Duration;

use flit_core::paths;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::service::Command;

#[derive(Debug, Clone)]
pub enum IpcRequest {
    Ping,
    CaptureDownload(flit_core::BrowserCapture),
    CollectLinks(flit_core::BrowserCollectedLinks),
    OpenInApp {
        target: Option<String>,
        request_id: Option<String>,
    },
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcResponse {
    pub ok: bool,
    pub accepted: bool,
    pub running: bool,
    pub reason: Option<String>,
}

impl IpcResponse {
    pub fn accepted() -> Self {
        Self {
            ok: true,
            accepted: true,
            running: true,
            reason: None,
        }
    }

    pub fn rejected(reason: impl Into<String>) -> Self {
        Self {
            ok: false,
            accepted: false,
            running: true,
            reason: Some(reason.into()),
        }
    }
}

pub fn parse_browser_request(value: &Value) -> Result<IpcRequest, String> {
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing message type".to_string())?;
    match kind {
        "ping" => Ok(IpcRequest::Ping),
        "shutdown" => Ok(IpcRequest::Shutdown),
        "capture_download" => serde_json::from_value::<flit_core::BrowserCapture>(value.clone())
            .map(IpcRequest::CaptureDownload)
            .map_err(|e| format!("invalid capture_download: {e}")),
        "collect_links" => {
            serde_json::from_value::<flit_core::BrowserCollectedLinks>(value.clone())
                .map(IpcRequest::CollectLinks)
                .map_err(|e| format!("invalid collect_links: {e}"))
        }
        "open_in_app" => Ok(IpcRequest::OpenInApp {
            target: value
                .get("target")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            request_id: value
                .get("request_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        }),
        other => Err(format!("unknown request type: {other}")),
    }
}

/// Write a fresh random token for this app run. Returns the token.
pub fn ensure_ipc_token() -> std::io::Result<String> {
    let dir = paths::app_data_dir();
    std::fs::create_dir_all(&dir)?;
    let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let path = paths::ipc_token_path();
    std::fs::write(&path, &token)?;
    Ok(token)
}

pub fn read_ipc_token() -> Option<String> {
    std::fs::read_to_string(paths::ipc_token_path())
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(windows)]
pub async fn run_ipc_server(token: String, commands: mpsc::UnboundedSender<Command>) {
    use tokio::net::windows::named_pipe::ServerOptions;

    let mut server = match ServerOptions::new()
        .first_pipe_instance(false)
        .reject_remote_clients(true)
        .create(paths::IPC_PIPE_NAME)
    {
        Ok(server) => server,
        Err(e) => {
            tracing::error!("could not create IPC pipe: {e}");
            return;
        }
    };

    loop {
        if let Err(e) = server.connect().await {
            tracing::warn!("IPC pipe connect failed: {e}");
            tokio::time::sleep(Duration::from_millis(100)).await;
            match ServerOptions::new()
                .first_pipe_instance(false)
                .reject_remote_clients(true)
                .create(paths::IPC_PIPE_NAME)
            {
                Ok(next) => server = next,
                Err(e) => {
                    tracing::error!("could not recreate IPC pipe: {e}");
                    return;
                }
            }
            continue;
        }
        // Keep a listening instance available while this connection is serviced.
        let next = match ServerOptions::new()
            .first_pipe_instance(false)
            .reject_remote_clients(true)
            .create(paths::IPC_PIPE_NAME)
        {
            Ok(next) => next,
            Err(e) => {
                tracing::warn!("could not create next IPC pipe instance: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                match ServerOptions::new()
                    .first_pipe_instance(false)
                    .reject_remote_clients(true)
                    .create(paths::IPC_PIPE_NAME)
                {
                    Ok(next) => next,
                    Err(e) => {
                        tracing::error!("could not recreate IPC pipe: {e}");
                        return;
                    }
                }
            }
        };
        let connection = server;
        server = next;
        let token = token.clone();
        let commands = commands.clone();
        tokio::spawn(async move {
            handle_ipc_connection(connection, token, commands).await;
        });
    }
}

#[cfg(not(windows))]
pub async fn run_ipc_server(_token: String, _commands: mpsc::UnboundedSender<Command>) {}

#[cfg(windows)]
async fn handle_ipc_connection<S>(
    stream: S,
    token: String,
    commands: mpsc::UnboundedSender<Command>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    const MAX_IPC_LINE_BYTES: usize = 1024 * 1024;

    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half).take(MAX_IPC_LINE_BYTES as u64 + 1);
    let mut line = String::new();
    let read_result =
        tokio::time::timeout(Duration::from_secs(3), reader.read_line(&mut line)).await;
    let response = match read_result {
        Ok(Ok(n)) if n > 0 && line.len() <= MAX_IPC_LINE_BYTES => {
            process_ipc_line(&line, &token, &commands).await
        }
        _ => IpcResponse::rejected("bad_request"),
    };
    let mut out = match serde_json::to_string(&response) {
        Ok(text) => text,
        Err(_) => {
            "{\"ok\":false,\"accepted\":false,\"running\":true,\"reason\":\"internal_error\"}"
                .to_string()
        }
    };
    out.push('\n');
    let _ = write_half.write_all(out.as_bytes()).await;
    let _ = write_half.flush().await;
}

async fn process_ipc_line(
    line: &str,
    expected_token: &str,
    commands: &mpsc::UnboundedSender<Command>,
) -> IpcResponse {
    let envelope: Value = match serde_json::from_str(line.trim()) {
        Ok(value) => value,
        Err(_) => return IpcResponse::rejected("bad_json"),
    };
    let token = envelope.get("token").and_then(Value::as_str).unwrap_or("");
    if token.is_empty() || token != expected_token {
        return IpcResponse::rejected("unauthorized");
    }
    let Some(request_value) = envelope.get("request") else {
        return IpcResponse::rejected("bad_request");
    };
    let request = match parse_browser_request(request_value) {
        Ok(request) => request,
        Err(e) => return IpcResponse::rejected(e),
    };
    let (reply_tx, reply_rx) = oneshot::channel();
    if commands
        .send(Command::Ipc {
            request,
            reply: reply_tx,
        })
        .is_err()
    {
        return IpcResponse::rejected("app_unavailable");
    }
    match tokio::time::timeout(Duration::from_millis(1200), reply_rx).await {
        Ok(Ok(response)) => response,
        _ => IpcResponse::rejected("app_timeout"),
    }
}

/// Try to hand off a second instance's request (or simply focus the running window) to the
/// already-running Flit app. Returns true if the primary app answered.
/// Quietly check whether a Flit instance is already listening (used by `--tray` launch-at-login).
#[cfg(windows)]
pub async fn is_primary_running() -> bool {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::ClientOptions;

    let Some(token) = read_ipc_token() else {
        return false;
    };
    let exchange = async {
        let stream = ClientOptions::new().open(paths::IPC_PIPE_NAME)?;
        let (read_half, mut write_half) = tokio::io::split(stream);
        let mut payload =
            serde_json::json!({ "token": token, "request": { "type": "ping" } }).to_string();
        payload.push('\n');
        write_half.write_all(payload.as_bytes()).await?;
        write_half.flush().await?;
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "no response",
            ));
        }
        Ok::<String, std::io::Error>(line)
    };
    match tokio::time::timeout(Duration::from_millis(1200), exchange).await {
        Ok(Ok(line)) => serde_json::from_str::<Value>(line.trim())
            .map(|v| v.get("ok").and_then(Value::as_bool).unwrap_or(false))
            .unwrap_or(false),
        _ => false,
    }
}

#[cfg(not(windows))]
pub async fn is_primary_running() -> bool {
    false
}

#[cfg(windows)]
pub async fn try_forward_to_running(target: Option<String>, request_id: Option<String>) -> bool {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::ClientOptions;

    let Some(token) = read_ipc_token() else {
        return false;
    };
    let exchange = async {
        let stream = ClientOptions::new().open(paths::IPC_PIPE_NAME)?;
        let (read_half, mut write_half) = tokio::io::split(stream);
        let request = serde_json::json!({
            "token": token,
            "request": { "type": "open_in_app", "target": target, "request_id": request_id }
        });
        let mut payload = request.to_string();
        payload.push('\n');
        write_half.write_all(payload.as_bytes()).await?;
        write_half.flush().await?;
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "no response",
            ));
        }
        Ok::<String, std::io::Error>(line)
    };
    match tokio::time::timeout(Duration::from_millis(1500), exchange).await {
        Ok(Ok(line)) => serde_json::from_str::<Value>(line.trim())
            .map(|v| v.get("ok").and_then(Value::as_bool).unwrap_or(false))
            .unwrap_or(false),
        _ => false,
    }
}

#[cfg(not(windows))]
pub async fn try_forward_to_running(_target: Option<String>, _request_id: Option<String>) -> bool {
    false
}

/// Ask a running Flit instance to shut down gracefully (used by `flit.exe --exit` and the
/// installer/uninstaller so they can replace files without hanging on a tray-hidden app).
#[cfg(windows)]
pub async fn request_running_shutdown() -> bool {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::ClientOptions;

    let Some(token) = read_ipc_token() else {
        return false;
    };
    let exchange = async {
        let stream = ClientOptions::new().open(paths::IPC_PIPE_NAME)?;
        let (read_half, mut write_half) = tokio::io::split(stream);
        let mut payload = serde_json::json!({
            "token": token,
            "request": { "type": "shutdown" }
        })
        .to_string();
        payload.push('\n');
        write_half.write_all(payload.as_bytes()).await?;
        write_half.flush().await?;
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "no response",
            ));
        }
        Ok::<String, std::io::Error>(line)
    };
    match tokio::time::timeout(Duration::from_millis(1500), exchange).await {
        Ok(Ok(line)) => serde_json::from_str::<Value>(line.trim())
            .map(|value| value.get("ok").and_then(Value::as_bool).unwrap_or(false))
            .unwrap_or(false),
        _ => false,
    }
}

#[cfg(not(windows))]
pub async fn request_running_shutdown() -> bool {
    false
}

fn host_registry_keys() -> Vec<&'static str> {
    vec![
        r"HKCU\Software\Google\Chrome\NativeMessagingHosts\com.flit.host",
        r"HKCU\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\com.flit.host",
        r"HKCU\Software\Chromium\NativeMessagingHosts\com.flit.host",
        r"HKCU\Software\Microsoft\Edge\NativeMessagingHosts\com.flit.host",
    ]
}

/// Stable extension ID pinned in `extension/manifest.json` (`key`). Loading the unpacked
/// extension on any machine produces this ID, so the native host can be registered before the
/// user even opens chrome://extensions.
pub fn pinned_extension_id() -> &'static str {
    include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../extension/extension-id.txt"
    ))
    .trim()
}

fn valid_extension_id(id: &str) -> bool {
    id.len() == 32 && id.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Register the native host using the optional extra extension ID configured in Flit settings.
pub fn register_native_host_configured() -> Result<String, String> {
    let settings = flit_core::Settings::load(&paths::config_path());
    let extra = settings.browser_extension_id.trim();
    let extra = if extra.is_empty() { None } else { Some(extra) };
    register_native_host(extra)
}

/// Create the native host manifest and register it for Chrome and Brave (plus Chromium/Edge).
///
/// The pinned unpacked-extension ID is always allowed. Pass `extra_extension_id` (for example a
/// future store-published ID) to allow an additional origin. Returns a short success description.
pub fn register_native_host(extra_extension_id: Option<&str>) -> Result<String, String> {
    let pinned = pinned_extension_id();
    if !valid_extension_id(pinned) {
        return Err("Flit's pinned extension ID file is invalid.".to_string());
    }
    let mut ids: Vec<String> = vec![pinned.to_string()];
    if let Some(extra) = extra_extension_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        if !valid_extension_id(extra) {
            return Err(
                "Extension ID must be the 32-character ID shown on chrome://extensions."
                    .to_string(),
            );
        }
        if extra != pinned {
            ids.push(extra.to_string());
        }
    }
    let allowed_origins: Vec<String> = ids
        .iter()
        .map(|id| format!("chrome-extension://{id}/"))
        .collect();
    let exe = std::env::current_exe().map_err(|e| format!("cannot locate Flit executable: {e}"))?;
    let host_exe = exe
        .parent()
        .map(|p| p.join("flit-host.exe"))
        .ok_or_else(|| "cannot locate Flit program folder".to_string())?;
    if !host_exe.exists() {
        return Err(format!(
            "flit-host.exe was not found next to flit.exe ({}). Build the workspace first with: cargo build --workspace",
            host_exe.display()
        ));
    }
    let manifest_dir = paths::app_data_dir().join("native-host");
    std::fs::create_dir_all(&manifest_dir)
        .map_err(|e| format!("cannot create {}: {e}", manifest_dir.display()))?;
    let manifest_path = manifest_dir.join("com.flit.host.json");
    let manifest = serde_json::json!({
        "name": "com.flit.host",
        "description": "Flit browser download handoff host",
        "path": host_exe.to_string_lossy(),
        "type": "stdio",
        "allowed_origins": allowed_origins
    });
    let text = serde_json::to_string_pretty(&manifest)
        .map_err(|e| format!("could not encode host manifest: {e}"))?;
    std::fs::write(&manifest_path, text)
        .map_err(|e| format!("could not write {}: {e}", manifest_path.display()))?;

    let mut failures = Vec::new();
    for key in host_registry_keys() {
        let output = std::process::Command::new("reg")
            .args([
                "add",
                key,
                "/ve",
                "/t",
                "REG_SZ",
                "/d",
                &manifest_path.to_string_lossy(),
                "/f",
            ])
            .output()
            .map_err(|e| format!("could not run reg.exe: {e}"))?;
        if !output.status.success() {
            failures.push(format!(
                "{key}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
    }
    if failures.len() == host_registry_keys().len() {
        return Err(format!(
            "browser host registration failed: {}",
            failures.join("; ")
        ));
    }
    let id_list = ids.join(", ");
    Ok(format!(
        "Browser host registered for extension {id_list}. If the browser was already open, reload the extension or restart the browser."
    ))
}
