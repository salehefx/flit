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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Root folder for downloads (category folders are created inside it).
    pub default_save_dir: String,
    /// Optional separate default folder for torrents. Empty follows `<root>\Torrents`.
    pub default_torrent_dir: String,
    /// Sort normal HTTP(S) downloads into category folders by extension. Torrents are not sorted
    /// by category and use `default_torrent_dir` (or `<root>\Torrents` when empty).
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
    /// Periodically check GitHub Releases for a newer Flit version.
    pub check_for_updates: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            default_save_dir: default_download_dir().to_string_lossy().to_string(),
            default_torrent_dir: String::new(),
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
            check_for_updates: true,
        }
    }
}

impl Settings {
    /// Defaults for a brand-new user profile. An all-users installer can set a machine-wide
    /// downloads root, which new users pick up before they have their own `config.toml`.
    pub fn fresh_defaults() -> Self {
        Self::fresh_defaults_with(crate::paths::machine_default_download_dir())
    }

    fn fresh_defaults_with(machine_root: Option<PathBuf>) -> Self {
        let mut settings = Self::default();
        if let Some(root) = machine_root.filter(|path| path.is_absolute()) {
            settings.default_save_dir = root.to_string_lossy().to_string();
        }
        settings
    }

    pub fn load(path: &std::path::Path) -> Self {
        let (settings, warning) = Self::load_with_warning(path);
        if let Some(warning) = warning {
            tracing::warn!("{warning}");
        }
        settings
    }

    /// Load settings, returning defaults and a user-visible warning when the file cannot be
    /// read, decoded, parsed, or shaped as a config. Invalid files are backed up to
    /// `config.toml.bak` before defaults are used.
    pub fn load_with_warning(path: &std::path::Path) -> (Self, Option<String>) {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return (Self::fresh_defaults(), None);
            }
            Err(e) => {
                let backup = path.with_extension("toml.bak");
                let warning = if backup_config_file(path, &backup) {
                    format!(
                        "Flit settings at {} could not be read ({e}); a backup was saved to {} and defaults are being used.",
                        path.display(),
                        backup.display()
                    )
                } else {
                    format!(
                        "Flit settings at {} could not be read ({e}); defaults are being used.",
                        path.display()
                    )
                };
                tracing::warn!("{warning}");
                return (Self::default(), Some(warning));
            }
        };
        let text = match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(e) => {
                let raw = e.into_bytes();
                let backup = path.with_extension("toml.bak");
                let backed_up = backup_raw_config(path, &backup, &raw);
                let warning = if backed_up {
                    format!(
                        "Flit settings at {} were not valid UTF-8; the original was backed up to {} and defaults are being used.",
                        path.display(),
                        backup.display()
                    )
                } else {
                    format!(
                        "Flit settings at {} were not valid UTF-8; defaults are being used (could not write backup {}).",
                        path.display(),
                        backup.display()
                    )
                };
                tracing::warn!("{warning}");
                return (Self::default(), Some(warning));
            }
        };
        // Parse once into a table: a real parse error is a corrupt file, and a missing
        // `auto_organize` key identifies a legacy config (which starts with sorting off and
        // keeps its old download folder). Any invalid file is backed up before using defaults so
        // the user's settings are never silently destroyed.
        let table: toml::Table = match toml::from_str(&text) {
            Ok(table) => table,
            Err(e) => {
                let warning = backup_and_warn(
                    path,
                    &format!("could not parse TOML: {e}"),
                    "could not be parsed",
                );
                return (Self::default(), Some(warning));
            }
        };
        let legacy = !table.contains_key("auto_organize");
        let mut settings: Settings = match table.try_into() {
            Ok(settings) => settings,
            Err(e) => {
                let reason = format!("invalid settings value or shape: {e}");
                let warning = backup_and_warn(path, &reason, "have an invalid value or shape");
                return (Self::default(), Some(warning));
            }
        };
        if legacy {
            settings.auto_organize = false;
        }
        (settings, None)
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

    /// Resolved default folder for new torrents: the separate setting when set to an absolute
    /// path, otherwise `<downloads root>\Torrents`.
    pub fn resolved_torrent_dir(&self) -> PathBuf {
        let custom = self.default_torrent_dir.trim();
        let custom_path = PathBuf::from(custom);
        if !custom.is_empty() && custom_path.is_absolute() {
            return custom_path;
        }
        let root_text = self.default_save_dir.trim();
        let root = if root_text.is_empty() {
            default_download_dir()
        } else {
            PathBuf::from(root_text)
        };
        root.join("Torrents")
    }
}

fn backup_config_file(path: &std::path::Path, backup: &std::path::Path) -> bool {
    if std::fs::rename(path, backup).is_ok() {
        return true;
    }
    if path.exists() && std::fs::copy(path, backup).is_ok() {
        let _ = std::fs::remove_file(path);
        return true;
    }
    false
}

fn backup_raw_config(path: &std::path::Path, backup: &std::path::Path, raw: &[u8]) -> bool {
    if std::fs::rename(path, backup).is_ok() {
        return true;
    }
    if std::fs::write(backup, raw).is_ok() {
        let _ = std::fs::remove_file(path);
        return true;
    }
    false
}

fn backup_and_warn(path: &std::path::Path, reason: &str, description: &str) -> String {
    let backup = path.with_extension("toml.bak");
    tracing::warn!(
        "Flit settings at {} are invalid ({reason}); backing up to {} and using defaults",
        path.display(),
        backup.display()
    );
    let backed_up = backup_config_file(path, &backup);
    if backed_up {
        format!(
            "Flit settings at {} {description} ({reason}); the file was backed up to {} and defaults are being used.",
            path.display(),
            backup.display()
        )
    } else {
        format!(
            "Flit settings at {} {description} ({reason}); defaults are being used (could not write backup {}).",
            path.display(),
            backup.display()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_defaults_use_machine_wide_root_when_absolute() {
        let shared = std::env::temp_dir().join("FlitSharedDownloads");
        let settings = Settings::fresh_defaults_with(Some(shared.clone()));
        assert_eq!(settings.default_save_dir, shared.to_string_lossy());

        let fallback = Settings::fresh_defaults_with(Some(PathBuf::from("relative\\path")));
        assert_eq!(
            fallback.default_save_dir,
            Settings::default().default_save_dir
        );
    }

    #[test]
    fn legacy_config_without_auto_organize_disables_sorting_and_keeps_folder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "default_save_dir = 'D:\\LegacyDownloads'\ndefault_connections = 4\n",
        )
        .unwrap();
        let (settings, warning) = Settings::load_with_warning(&path);
        assert!(warning.is_none());
        assert!(!settings.auto_organize);
        assert_eq!(settings.default_save_dir, "D:\\LegacyDownloads");
        assert_eq!(settings.default_connections, 4);
        assert_eq!(settings.categories.len(), 7);
        assert!(!path.with_extension("toml.bak").exists());
        let _ = Settings::load(&path);
    }

    #[test]
    fn current_config_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = Settings::default();
        original.save(&path).unwrap();
        let (loaded, warning) = Settings::load_with_warning(&path);
        assert!(warning.is_none());
        assert!(loaded.auto_organize);
        assert_eq!(loaded.default_save_dir, original.default_save_dir);
        assert_eq!(loaded.categories, original.categories);
        assert_eq!(loaded.default_connections, original.default_connections);
        assert!(loaded.check_for_updates);
    }

    #[test]
    fn torrent_dir_follows_root_unless_a_custom_absolute_dir_is_set() {
        let mut settings = Settings {
            default_save_dir: "D:\\Downloads".to_string(),
            ..Settings::default()
        };
        assert_eq!(
            settings.resolved_torrent_dir(),
            PathBuf::from("D:\\Downloads\\Torrents")
        );

        settings.default_torrent_dir = "E:\\Media\\Torrents".to_string();
        assert_eq!(
            settings.resolved_torrent_dir(),
            PathBuf::from("E:\\Media\\Torrents")
        );

        settings.default_torrent_dir = "relative\\Torrents".to_string();
        assert_eq!(
            settings.resolved_torrent_dir(),
            PathBuf::from("D:\\Downloads\\Torrents")
        );
    }

    #[test]
    fn old_config_without_update_setting_enables_update_checks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "default_save_dir = 'D:\\\\Old'\nauto_organize = true\n",
        )
        .unwrap();
        let (loaded, warning) = Settings::load_with_warning(&path);
        assert!(warning.is_none());
        assert!(loaded.check_for_updates);
    }

    #[test]
    fn save_replaces_existing_config_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let first = Settings {
            default_connections: 2,
            ..Settings::default()
        };
        first.save(&path).unwrap();
        let second = Settings {
            default_connections: 12,
            default_save_dir: "D:\\Updated".to_string(),
            ..Settings::default()
        };
        second.save(&path).unwrap();
        let (loaded, warning) = Settings::load_with_warning(&path);
        assert!(warning.is_none());
        assert_eq!(loaded.default_connections, 12);
        assert_eq!(loaded.default_save_dir, "D:\\Updated");
        assert!(!path.with_extension("toml.tmp").exists());
    }

    #[test]
    fn missing_file_returns_defaults_without_warning() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let (settings, warning) = Settings::load_with_warning(&path);
        assert!(warning.is_none());
        assert!(settings.auto_organize);
        assert_eq!(settings.default_connections, 8);
        assert_eq!(settings.categories, default_categories());
        assert!(!path.with_extension("toml.bak").exists());
    }

    #[test]
    fn corrupt_toml_is_backed_up_and_defaults_are_used() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let broken = "default_save_dir = [not valid toml";
        std::fs::write(&path, broken).unwrap();
        let (settings, warning) = Settings::load_with_warning(&path);
        assert!(settings.auto_organize);
        assert_eq!(settings.categories, default_categories());
        assert!(!path.exists());
        assert!(warning
            .as_deref()
            .is_some_and(|w| w.contains("config.toml.bak") && w.contains("defaults")));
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
        let (settings, warning) = Settings::load_with_warning(&path);
        assert!(settings.auto_organize);
        assert_eq!(settings.default_connections, 8);
        assert!(!path.exists());
        assert!(warning
            .as_deref()
            .is_some_and(|w| w.contains("config.toml.bak") && w.contains("defaults")));
        let backup = path.with_extension("toml.bak");
        assert!(backup.exists());
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), broken);
    }

    #[test]
    fn invalid_utf8_is_backed_up_verbatim_and_warns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let raw = [0x66u8, 0x6f, 0x6f, 0xff, 0xfe, 0x00, 0x80];
        std::fs::write(&path, raw).unwrap();
        let (settings, warning) = Settings::load_with_warning(&path);
        assert!(settings.auto_organize);
        assert_eq!(settings.default_connections, 8);
        assert_eq!(settings.categories, default_categories());
        let warning = warning.expect("invalid UTF-8 must produce a warning");
        assert!(warning.contains("UTF-8"));
        assert!(warning.contains("config.toml.bak"));
        assert!(warning.contains("defaults"));
        assert!(!path.exists());
        let backup = path.with_extension("toml.bak");
        assert_eq!(std::fs::read(&backup).unwrap(), raw);
    }
}
