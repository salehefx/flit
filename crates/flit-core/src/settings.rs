use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::categories::{default_categories, CategoryRule};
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
    /// Root folder for downloads (category folders are created inside it).
    pub default_save_dir: String,
    /// Sort normal HTTP(S) downloads into category folders by extension. Torrents always default
    /// to `<root>\Torrents` and are not sorted by category.
    pub auto_organize: bool,
    /// Category folder rules for normal downloads.
    #[serde(default = "default_categories")]
    pub categories: Vec<CategoryRule>,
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
            auto_organize: true,
            categories: default_categories(),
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
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        // Parse once into a table: a real parse error is a corrupt file, and a missing
        // `auto_organize` key identifies a legacy config (which starts with sorting off and
        // keeps its old download folder). Any invalid file is backed up before using defaults so
        // the user's settings are never silently destroyed.
        let table: toml::Table = match toml::from_str(&text) {
            Ok(table) => table,
            Err(e) => {
                backup_corrupt_config(path, &format!("could not parse TOML: {e}"));
                return Self::default();
            }
        };
        let legacy = !table.contains_key("auto_organize");
        let mut settings: Settings = match table.try_into() {
            Ok(settings) => settings,
            Err(e) => {
                backup_corrupt_config(path, &format!("invalid settings value or shape: {e}"));
                return Self::default();
            }
        };
        if legacy {
            settings.auto_organize = false;
        }
        settings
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

fn backup_corrupt_config(path: &std::path::Path, reason: &str) {
    let backup = path.with_extension("toml.bak");
    tracing::warn!(
        "Flit settings at {} are invalid ({reason}); backing up to {} and using defaults",
        path.display(),
        backup.display()
    );
    if std::fs::rename(path, &backup).is_err() && std::fs::copy(path, &backup).is_ok() {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_config_without_auto_organize_disables_sorting_and_keeps_folder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "default_save_dir = 'D:\\LegacyDownloads'\ndefault_connections = 4\n",
        )
        .unwrap();
        let settings = Settings::load(&path);
        assert!(!settings.auto_organize);
        assert_eq!(settings.default_save_dir, "D:\\LegacyDownloads");
        assert_eq!(settings.default_connections, 4);
        assert_eq!(settings.categories.len(), 7);
        assert!(!path.with_extension("toml.bak").exists());
    }

    #[test]
    fn current_config_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = Settings::default();
        original.save(&path).unwrap();
        let loaded = Settings::load(&path);
        assert!(loaded.auto_organize);
        assert_eq!(loaded.default_save_dir, original.default_save_dir);
        assert_eq!(loaded.categories, original.categories);
        assert_eq!(loaded.default_connections, original.default_connections);
    }

    #[test]
    fn corrupt_toml_is_backed_up_and_defaults_are_used() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let broken = "default_save_dir = [not valid toml";
        std::fs::write(&path, broken).unwrap();
        let settings = Settings::load(&path);
        assert!(settings.auto_organize);
        assert_eq!(settings.categories, default_categories());
        assert!(!path.exists());
        let backup = path.with_extension("toml.bak");
        assert!(backup.exists());
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), broken);
    }

    #[test]
    fn wrong_types_are_backed_up_and_defaults_are_used() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let broken = "auto_organize = 'yes'\ndefault_connections = 'many'\n";
        std::fs::write(&path, broken).unwrap();
        let settings = Settings::load(&path);
        assert!(settings.auto_organize);
        assert_eq!(settings.default_connections, 8);
        assert!(!path.exists());
        let backup = path.with_extension("toml.bak");
        assert!(backup.exists());
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), broken);
    }
}
