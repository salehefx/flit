//! GitHub release update checking, installer download/verification, and the detached
//! self-update helper mode.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration;

use flit_core::paths;
use flit_platform::InstallScope;
use reqwest::Client;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

const RELEASES_API: &str = "https://api.github.com/repos/salehefx/flit/releases/latest";
const RELEASE_DOWNLOAD_PREFIX: &str = "https://github.com/salehefx/flit/releases/download/";
const CHECKSUM_ASSET_NAME: &str = "SHA256SUMS.txt";
const CHECK_INTERVAL_SECS: i64 = 24 * 60 * 60;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
pub struct InstallerAsset {
    pub name: String,
    pub url: String,
    pub size: u64,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone)]
pub struct UpdateInfo {
    pub version: String,
    pub html_url: String,
    pub notes: String,
    pub installer: Option<InstallerAsset>,
}

#[derive(Debug)]
pub enum CheckOutcome {
    UpToDate { version: String },
    Available(UpdateInfo),
}

enum UpdateEvent {
    CheckFinished(Result<CheckOutcome, String>),
    DownloadProgress { downloaded: u64, total: Option<u64> },
    DownloadFinished(Result<PathBuf, String>),
}

#[derive(Deserialize)]
struct ReleaseResponse {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

#[derive(Deserialize, Clone)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

pub struct UpdateState {
    pub dialog_open: bool,
    pub banner_dismissed: Option<String>,
    pub checking: bool,
    manual_check: bool,
    pub latest: Option<UpdateInfo>,
    pub up_to_date: Option<String>,
    pub error: Option<String>,
    pub downloading: bool,
    pub downloaded: u64,
    pub total: Option<u64>,
    pub downloaded_installer: Option<PathBuf>,
    pub install_error: Option<String>,
    pub scope: InstallScope,
    tx: Sender<UpdateEvent>,
    rx: Receiver<UpdateEvent>,
    cancel: Option<CancellationToken>,
    auto_started: bool,
}

impl UpdateState {
    pub fn new() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let scope = std::env::current_exe()
            .map(|exe| flit_platform::detect_install_scope(&exe))
            .unwrap_or(InstallScope::Portable);
        Self {
            dialog_open: false,
            banner_dismissed: None,
            checking: false,
            manual_check: false,
            latest: None,
            up_to_date: None,
            error: None,
            downloading: false,
            downloaded: 0,
            total: None,
            downloaded_installer: None,
            install_error: None,
            scope,
            tx,
            rx,
            cancel: None,
            auto_started: false,
        }
    }

    pub fn can_auto_install(&self) -> bool {
        self.scope != InstallScope::Portable
            && self
                .latest
                .as_ref()
                .and_then(|info| info.installer.as_ref())
                .is_some_and(|asset| asset.sha256.is_some())
    }

    pub fn status_line(&self) -> String {
        if self.checking {
            "Checking for updates…".to_string()
        } else if let Some(err) = &self.error {
            err.clone()
        } else if let Some(info) = &self.latest {
            format!("Flit {} is available.", info.version)
        } else if let Some(version) = &self.up_to_date {
            format!("Flit {version} is up to date.")
        } else {
            String::new()
        }
    }

    pub fn poll(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                UpdateEvent::CheckFinished(Ok(CheckOutcome::UpToDate { version })) => {
                    self.checking = false;
                    self.latest = None;
                    self.up_to_date = Some(version);
                    self.error = None;
                }
                UpdateEvent::CheckFinished(Ok(CheckOutcome::Available(info))) => {
                    self.checking = false;
                    self.latest = Some(info);
                    self.up_to_date = None;
                    self.error = None;
                    self.dialog_open = true;
                }
                UpdateEvent::CheckFinished(Err(err)) => {
                    self.checking = false;
                    if self.manual_check {
                        self.error = Some(err);
                    } else {
                        tracing::debug!("automatic update check failed: {err}");
                    }
                }
                UpdateEvent::DownloadProgress { downloaded, total } => {
                    self.downloaded = downloaded;
                    if total.is_some() {
                        self.total = total;
                    }
                }
                UpdateEvent::DownloadFinished(result) => {
                    self.downloading = false;
                    self.cancel = None;
                    match result {
                        Ok(path) => {
                            self.downloaded_installer = Some(path);
                            self.install_error = None;
                        }
                        Err(err) => {
                            self.downloaded_installer = None;
                            self.install_error = Some(err);
                        }
                    }
                }
            }
        }
    }

    pub fn start_auto_check_if_due(
        &mut self,
        enabled: bool,
        runtime: &tokio::runtime::Handle,
        client: &Client,
    ) {
        if self.auto_started {
            return;
        }
        self.auto_started = true;
        if !enabled || !auto_check_due() {
            return;
        }
        mark_auto_check();
        self.start_check(runtime, client, false);
    }

    pub fn start_check(&mut self, runtime: &tokio::runtime::Handle, client: &Client, manual: bool) {
        if self.checking {
            return;
        }
        self.checking = true;
        self.manual_check = manual;
        self.error = None;
        let tx = self.tx.clone();
        let client = client.clone();
        runtime.spawn(async move {
            let result = fetch_latest_release(&client).await;
            let _ = tx.send(UpdateEvent::CheckFinished(result));
        });
    }

    pub fn start_download(
        &mut self,
        runtime: &tokio::runtime::Handle,
        client: &Client,
        info: UpdateInfo,
    ) {
        if self.downloading {
            return;
        }
        let Some(asset) = info.installer.clone() else {
            self.install_error = Some("This release has no installer asset.".to_string());
            return;
        };
        let Some(expected_hash) = asset.sha256.clone() else {
            self.install_error =
                Some("This release does not publish a SHA-256 checksum for its installer.".into());
            return;
        };
        let updates_dir = updates_dir();
        if let Err(e) = std::fs::create_dir_all(&updates_dir) {
            self.install_error = Some(format!("Could not create update folder: {e}"));
            return;
        }
        let dest = updates_dir.join(&asset.name);
        let part = updates_dir.join(format!("{}.part", asset.name));
        let cancel = CancellationToken::new();
        self.cancel = Some(cancel.clone());
        self.downloading = true;
        self.downloaded = 0;
        self.total = (asset.size > 0).then_some(asset.size);
        self.downloaded_installer = None;
        self.install_error = None;
        let tx = self.tx.clone();
        let client = client.clone();
        runtime.spawn(async move {
            let result = download_installer(
                &client,
                &asset.url,
                &part,
                &dest,
                asset.size,
                &expected_hash,
                &tx,
                cancel,
            )
            .await;
            let _ = tx.send(UpdateEvent::DownloadFinished(result));
        });
    }

    pub fn cancel_download(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
    }

    /// Copy this executable to a temporary helper and launch it. The caller must shut down the
    /// running Flit process right after this returns `Ok(())`; the helper waits for that exit
    /// before running the installer and relaunching Flit.
    pub fn begin_install(&mut self) -> Result<(), String> {
        let Some(info) = self.latest.clone() else {
            return Err("No update information is available.".to_string());
        };
        let Some(installer) = self.downloaded_installer.clone() else {
            return Err("Download the update before installing.".to_string());
        };
        let Some(expected_hash) = info
            .installer
            .as_ref()
            .and_then(|asset| asset.sha256.clone())
        else {
            return Err("This release does not publish a verified installer checksum.".to_string());
        };
        let Some(expected_name) = info.installer.as_ref().map(|asset| asset.name.as_str()) else {
            return Err("This release does not include an installer asset.".to_string());
        };
        let normalized_installer = std::fs::canonicalize(&installer)
            .map_err(|e| format!("Could not inspect the downloaded installer: {e}"))?;
        let normalized_updates = std::fs::canonicalize(updates_dir())
            .map_err(|e| format!("Could not inspect the updates folder: {e}"))?;
        if normalized_installer
            .file_name()
            .and_then(|name| name.to_str())
            != Some(expected_name)
            || normalized_installer.parent() != Some(normalized_updates.as_path())
        {
            return Err(
                "The downloaded installer path is not the expected update file.".to_string(),
            );
        }
        if self.scope == InstallScope::Portable {
            return Err(
                "Automatic installation is only available for installer-managed copies of Flit."
                    .to_string(),
            );
        }
        if !installer.is_file() {
            return Err("The downloaded installer is no longer present.".to_string());
        }
        let exe = std::env::current_exe().map_err(|e| format!("Could not locate Flit: {e}"))?;
        let updates_dir = updates_dir();
        std::fs::create_dir_all(&updates_dir)
            .map_err(|e| format!("Could not create update folder: {e}"))?;
        let helper = updates_dir.join(format!("flit-updater-{}.exe", std::process::id()));
        std::fs::copy(&exe, &helper)
            .map_err(|e| format!("Could not prepare the update helper: {e}"))?;
        let args = [
            "--apply-update".to_string(),
            normalized_installer.to_string_lossy().to_string(),
            std::process::id().to_string(),
            self.scope.as_str().to_string(),
            exe.to_string_lossy().to_string(),
            expected_hash,
        ];
        if let Err(e) = spawn_detached(&helper, &args) {
            let _ = std::fs::remove_file(&helper);
            return Err(format!("Could not start the update helper: {e}"));
        }
        Ok(())
    }
}

fn updates_dir() -> PathBuf {
    paths::app_data_dir().join("updates")
}

fn last_check_path() -> PathBuf {
    paths::app_data_dir().join("last-update-check")
}

fn update_result_path() -> PathBuf {
    paths::app_data_dir().join("update-result.txt")
}

fn auto_check_due() -> bool {
    let Ok(text) = std::fs::read_to_string(last_check_path()) else {
        return true;
    };
    let Ok(last) = text.trim().parse::<i64>() else {
        return true;
    };
    flit_core::now_unix().saturating_sub(last) >= CHECK_INTERVAL_SECS
}

fn mark_auto_check() {
    let path = last_check_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, flit_core::now_unix().to_string());
}

/// If the last update helper run failed, return the message once and clear the result file.
pub fn take_startup_update_error() -> Option<String> {
    let path = update_result_path();
    let text = std::fs::read_to_string(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    let text = text.trim();
    (!text.is_empty()).then(|| format!("The last Flit update failed: {text}"))
}

fn parse_version(raw: &str) -> Option<(u64, u64, u64)> {
    let raw = raw.trim().trim_start_matches(['v', 'V']);
    let mut parts = raw.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

async fn fetch_latest_release(client: &Client) -> Result<CheckOutcome, String> {
    let current = env!("CARGO_PKG_VERSION");
    let response = client
        .get(RELEASES_API)
        .timeout(REQUEST_TIMEOUT)
        .header("User-Agent", format!("Flit/{current}"))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .map_err(|e| format!("Could not reach GitHub: {e}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "GitHub release check failed (HTTP {}).",
            response.status().as_u16()
        ));
    }
    let text = response
        .text()
        .await
        .map_err(|e| format!("Could not read GitHub response: {e}"))?;
    let release: ReleaseResponse = serde_json::from_str(&text)
        .map_err(|e| format!("GitHub returned an unexpected release response: {e}"))?;
    let latest_text = release
        .tag_name
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_string();
    let latest = parse_version(&latest_text)
        .ok_or_else(|| format!("Unsupported release tag '{}'.", release.tag_name))?;
    let current_version = parse_version(current).unwrap_or((0, 0, 0));
    if latest <= current_version {
        return Ok(CheckOutcome::UpToDate {
            version: current.to_string(),
        });
    }

    let installer_name = format!("Flit-Setup-{latest_text}.exe");
    let installer_asset = release.assets.iter().find(|a| a.name == installer_name);
    let checksum_asset = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(CHECKSUM_ASSET_NAME));
    let mut checksum = None;
    if let (Some(asset), Some(sum_asset)) = (installer_asset, checksum_asset) {
        if let Ok(text) = fetch_checksum_file(client, &sum_asset.browser_download_url).await {
            checksum = checksum_for(&text, &asset.name);
        }
    }
    let installer = installer_asset.and_then(|asset| {
        asset
            .browser_download_url
            .starts_with(RELEASE_DOWNLOAD_PREFIX)
            .then(|| InstallerAsset {
                name: asset.name.clone(),
                url: asset.browser_download_url.clone(),
                size: asset.size,
                sha256: checksum,
            })
    });
    Ok(CheckOutcome::Available(UpdateInfo {
        version: latest_text,
        html_url: release.html_url,
        notes: release.body.unwrap_or_default(),
        installer,
    }))
}

async fn fetch_checksum_file(client: &Client, url: &str) -> Result<String, String> {
    let response = client
        .get(url)
        .timeout(REQUEST_TIMEOUT)
        .header("User-Agent", format!("Flit/{}", env!("CARGO_PKG_VERSION")))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status().as_u16()));
    }
    response.text().await.map_err(|e| e.to_string())
}

fn checksum_for(text: &str, filename: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        let Some(name) = parts.next() else { continue };
        let name = name.trim_start_matches('*');
        if name == filename && hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
async fn download_installer(
    client: &Client,
    url: &str,
    part: &Path,
    dest: &Path,
    expected_size: u64,
    expected_hash: &str,
    tx: &Sender<UpdateEvent>,
    cancel: CancellationToken,
) -> Result<PathBuf, String> {
    use tokio::io::AsyncWriteExt;

    let fail = |message: String| -> Result<PathBuf, String> {
        let _ = std::fs::remove_file(part);
        Err(message)
    };
    let mut response = client
        .get(url)
        .timeout(Duration::from_secs(300))
        .header("User-Agent", format!("Flit/{}", env!("CARGO_PKG_VERSION")))
        .send()
        .await
        .map_err(|e| format!("Could not download the update: {e}"))?;
    if !response.status().is_success() {
        return fail(format!(
            "Update download failed (HTTP {}).",
            response.status().as_u16()
        ));
    }
    const MAX_INSTALLER_BYTES: u64 = 512 * 1024 * 1024;
    if expected_size > MAX_INSTALLER_BYTES {
        return fail("Update installer is larger than the allowed limit.".to_string());
    }
    let total = (expected_size > 0).then_some(expected_size);
    let mut file = tokio::fs::File::create(part)
        .await
        .map_err(|e| format!("Could not create update file: {e}"))?;
    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    loop {
        if cancel.is_cancelled() {
            drop(file);
            return fail("Update download was canceled.".to_string());
        }
        let chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(e) => {
                drop(file);
                return fail(format!("Update download was interrupted: {e}"));
            }
        };
        if let Err(e) = file.write_all(&chunk).await {
            drop(file);
            return fail(format!("Could not write update file: {e}"));
        }
        hasher.update(&chunk);
        downloaded += chunk.len() as u64;
        if downloaded > MAX_INSTALLER_BYTES || (expected_size > 0 && downloaded > expected_size) {
            drop(file);
            return fail("Update download exceeded its expected size.".to_string());
        }
        let _ = tx.send(UpdateEvent::DownloadProgress { downloaded, total });
    }
    if let Err(e) = file.flush().await {
        drop(file);
        return fail(format!("Could not finish writing update file: {e}"));
    }
    drop(file);
    if expected_size > 0 && downloaded != expected_size {
        return fail(format!(
            "Update size mismatch (expected {expected_size} bytes, got {downloaded})."
        ));
    }
    let actual = format!("{:x}", hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected_hash) {
        return fail("Downloaded installer failed SHA-256 verification.".to_string());
    }
    if let Err(e) = tokio::fs::rename(part, dest).await {
        return fail(format!("Could not finalize update file: {e}"));
    }
    Ok(dest.to_path_buf())
}

#[cfg(windows)]
fn spawn_detached(program: &Path, args: &[String]) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    let mut command = std::process::Command::new(program);
    command
        .args(args)
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    command.spawn().map(|_| ())
}

#[cfg(not(windows))]
fn spawn_detached(program: &Path, args: &[String]) -> std::io::Result<()> {
    std::process::Command::new(program)
        .args(args)
        .spawn()
        .map(|_| ())
}

/// Entry point for `flit.exe --apply-update <installer> <parent_pid> <scope> <restart_exe>`.
pub fn run_apply_update(args: &[String]) -> i32 {
    let result = apply_update(args);
    match &result {
        Ok(()) => {
            let _ = std::fs::remove_file(update_result_path());
        }
        Err(message) => {
            let path = update_result_path();
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&path, message);
        }
    }
    if result.is_ok() {
        0
    } else {
        1
    }
}

fn file_sha256(path: &Path) -> Result<String, String> {
    use std::io::Read;
    let mut file =
        std::fs::File::open(path).map_err(|e| format!("could not open installer: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|e| format!("could not read installer: {e}"))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn apply_update(args: &[String]) -> Result<(), String> {
    let [installer, parent_pid, scope, restart_exe, expected_hash] = args else {
        return Err("invalid updater arguments".to_string());
    };
    let parent_pid: u32 = parent_pid
        .parse()
        .map_err(|_| "invalid updater parent PID".to_string())?;
    let scope = InstallScope::from_arg(scope).ok_or_else(|| "invalid install scope".to_string())?;
    let installer = PathBuf::from(installer);
    let restart_exe = PathBuf::from(restart_exe);
    if scope == InstallScope::Portable {
        return Err("portable copies cannot be updated automatically".to_string());
    }
    if !installer.is_file() {
        return Err(format!("installer not found: {}", installer.display()));
    }
    let canonical_installer = std::fs::canonicalize(&installer)
        .map_err(|e| format!("could not inspect installer: {e}"))?;
    let canonical_updates = std::fs::canonicalize(updates_dir())
        .map_err(|e| format!("could not inspect updates folder: {e}"))?;
    let valid_name = canonical_installer
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("Flit-Setup-") && name.ends_with(".exe"));
    if !valid_name || canonical_installer.parent() != Some(canonical_updates.as_path()) {
        return Err("refusing to run an installer outside Flit's verified update folder".into());
    }
    if file_sha256(&canonical_installer)? != expected_hash.to_ascii_lowercase() {
        return Err("installer checksum verification failed before installation".to_string());
    }
    let valid_restart = std::fs::canonicalize(&restart_exe)
        .ok()
        .and_then(|path| path.file_name().map(|name| name.to_os_string()))
        .is_some_and(|name| name.eq_ignore_ascii_case("flit.exe"));
    if !valid_restart {
        return Err("invalid Flit restart path".to_string());
    }
    if !flit_platform::wait_for_process_exit(parent_pid, Duration::from_secs(60)) {
        return Err("Flit did not exit before the update timeout".to_string());
    }

    let mut command = std::process::Command::new(&installer);
    command.args([
        "/SILENT",
        "/SUPPRESSMSGBOXES",
        "/NORESTART",
        "/CLOSEAPPLICATIONS",
    ]);
    command.arg(match scope {
        InstallScope::AllUsers => "/ALLUSERS",
        InstallScope::PerUser | InstallScope::Portable => "/CURRENTUSER",
    });
    let status = command.status();
    let install_result = match status {
        Ok(status) if status.success() => {
            let _ = std::fs::remove_file(&installer);
            Ok(())
        }
        Ok(status) => Err(format!("installer exited with {status}")),
        Err(e) => Err(format!("could not start installer: {e}")),
    };

    // Relaunch Flit even if the installer failed, so the user keeps a working app and sees the
    // failure notice written by `run_apply_update`.
    if restart_exe.is_file() {
        let _ = spawn_detached(&restart_exe, &[]);
    }
    install_result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_parsing_and_comparison() {
        assert_eq!(parse_version("v0.1.3"), Some((0, 1, 3)));
        assert_eq!(parse_version("0.12.0"), Some((0, 12, 0)));
        assert_eq!(parse_version("v1.0.0-rc1"), None);
        assert!(parse_version("0.1.3") > parse_version("0.1.2"));
        assert!(parse_version("0.2.0") > parse_version("0.1.99"));
        assert!(parse_version("0.1.2") <= parse_version("0.1.2"));
    }

    #[test]
    fn parses_sha256sums_entries() {
        let hash = "a".repeat(64);
        let text = format!(
            "{hash}  Flit-Setup-0.1.3.exe\n{} *Flit-0.1.3-portable.zip\n",
            "b".repeat(64)
        );
        assert_eq!(checksum_for(&text, "Flit-Setup-0.1.3.exe"), Some(hash));
        assert_eq!(
            checksum_for(&text, "Flit-0.1.3-portable.zip"),
            Some("b".repeat(64))
        );
        assert_eq!(checksum_for(&text, "missing.exe"), None);
    }
}
