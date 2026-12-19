use std::path::PathBuf;

/// `%LOCALAPPDATA%\Flit` (fallback: current directory `.flit-local`).
pub fn app_data_dir() -> PathBuf {
    match std::env::var_os("LOCALAPPDATA") {
        Some(base) => PathBuf::from(base).join("Flit"),
        None => PathBuf::from(".flit-local"),
    }
}

/// `%APPDATA%\Flit` (fallback: current directory `.flit-local`).
pub fn app_config_dir() -> PathBuf {
    match std::env::var_os("APPDATA") {
        Some(base) => PathBuf::from(base).join("Flit"),
        None => PathBuf::from(".flit-local"),
    }
}

/// Default downloads root: `%USERPROFILE%\Downloads\Flit`. Category folders and `Torrents` are
/// created inside it.
pub fn default_download_dir() -> PathBuf {
    match std::env::var_os("USERPROFILE") {
        Some(home) => PathBuf::from(home).join("Downloads").join("Flit"),
        None => PathBuf::from("Flit"),
    }
}

/// Machine-wide default downloads root written by an all-users installer to
/// `HKLM\Software\Flit` (`DefaultDownloadDir`). Returns `None` when unset or invalid.
#[cfg(windows)]
pub fn machine_default_download_dir() -> Option<PathBuf> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};

    let subkey: Vec<u16> = "Software\\Flit\0".encode_utf16().collect();
    let value: Vec<u16> = "DefaultDownloadDir\0".encode_utf16().collect();
    let mut size: u32 = 0;
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        )
    };
    if status != ERROR_SUCCESS || size < 2 {
        return None;
    }
    let mut buffer = vec![0u16; (size as usize).div_ceil(2)];
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    let text = String::from_utf16_lossy(&buffer[..len]);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(trimmed);
    path.is_absolute().then_some(path)
}

#[cfg(not(windows))]
pub fn machine_default_download_dir() -> Option<PathBuf> {
    None
}

pub fn db_path() -> PathBuf {
    app_data_dir().join("flit.db")
}

pub fn config_path() -> PathBuf {
    app_data_dir().join("config.toml")
}

pub fn log_dir() -> PathBuf {
    app_data_dir().join("logs")
}

pub fn ipc_token_path() -> PathBuf {
    app_data_dir().join("ipc.token")
}

pub const IPC_PIPE_NAME: &str = r"\\.\pipe\flit-ipc-v1";
