use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::paths::default_download_dir;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePreference {
    pub fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub default_save_dir: String,
    pub default_connections: u32,
    pub max_concurrent: u32,
    pub close_to_tray: bool,
    pub start_minimized_to_tray: bool,
    pub start_with_windows: bool,
    pub theme: ThemePreference,
    /// Seeding after torrent completion is off by default.
    pub seed_after_complete: bool,
    pub seed_ratio_limit: f64,
    pub seed_time_limit_minutes: u32,
    pub torrent_upnp: bool,
    pub torrent_dht: bool,
    pub global_download_limit_bps: u64,
    /// Automatic browser download capture (stored here so the Settings UI can show it).
    pub browser_auto_capture: bool,
    /// Chrome/Brave extension ID used when registering the native messaging host.
    pub browser_extension_id: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            default_save_dir: default_download_dir().to_string_lossy().to_string(),
            default_connections: 8,
            max_concurrent: 4,
            close_to_tray: true,
            start_minimized_to_tray: false,
            start_with_windows: false,
            theme: ThemePreference::System,
            seed_after_complete: false,
            seed_ratio_limit: 1.0,
            seed_time_limit_minutes: 0,
            torrent_upnp: true,
            torrent_dht: true,
            global_download_limit_bps: 0,
            browser_auto_capture: true,
            browser_extension_id: String::new(),
        }
    }
}

impl Settings {
    pub fn load(path: &std::path::Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self, path: &std::path::Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = toml::to_string_pretty(self).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(tmp, path)?;
        Ok(())
    }

    pub fn save_dir_path(&self) -> PathBuf {
        PathBuf::from(&self.default_save_dir)
    }
}
