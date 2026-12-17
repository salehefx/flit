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
