//! Download folder categories and destination resolution.
//!
//! Normal HTTP downloads can be sorted into category folders by file extension. Torrents always
//! default to the configured torrent folder (or `<root>\Torrents`) and are never sorted by file type. Any download can override its
//! folder with an explicit path.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{DownloadKind, Settings};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryRule {
    pub id: String,
    pub name: String,
    /// Folder name relative to the downloads root folder.
    pub folder: String,
    /// Extensions without leading dots, stored lowercase.
    #[serde(default)]
    pub extensions: Vec<String>,
    pub enabled: bool,
    #[serde(default)]
    pub builtin: bool,
}

impl CategoryRule {
    fn new(id: &str, name: &str, folder: &str, extensions: &[&str]) -> Self {
        Self {
            id: id.to_string(),
            name: name.to_string(),
            folder: folder.to_string(),
            extensions: extensions.iter().map(|e| e.to_string()).collect(),
            enabled: true,
            builtin: true,
        }
    }
}

/// Built-in category rules for a fresh installation.
pub fn default_categories() -> Vec<CategoryRule> {
    vec![
        CategoryRule::new(
            "video",
            "Video",
            "Video",
            &[
                "mkv", "mp4", "avi", "mov", "webm", "m4v", "wmv", "flv", "ts", "mpg", "mpeg", "3gp",
            ],
        ),
        CategoryRule::new(
            "music",
            "Music",
            "Music",
            &["mp3", "flac", "wav", "m4a", "ogg", "aac", "opus", "wma"],
        ),
        CategoryRule::new(
            "compressed",
            "Compressed",
            "Compressed",
            &["zip", "rar", "7z", "tar", "gz", "bz2", "xz", "zst"],
        ),
        CategoryRule::new(
            "images",
            "Images",
            "Images",
            &[
                "jpg", "jpeg", "png", "gif", "webp", "bmp", "svg", "tiff", "tif", "heic",
            ],
        ),
        CategoryRule::new(
            "documents",
            "Documents",
            "Documents",
            &[
                "pdf", "doc", "docx", "txt", "rtf", "odt", "xls", "xlsx", "ppt", "pptx", "csv",
                "epub", "mobi",
            ],
        ),
        CategoryRule::new(
            "programs",
            "Programs",
            "Programs",
            &["exe", "msi", "msix", "appx", "bat", "cmd", "ps1"],
        ),
        CategoryRule::new("other", "Other", "Other", &[]),
    ]
}

/// Normalize one extension: trim whitespace and leading dots, lowercase. Returns None if empty
/// or containing separators/control characters.
pub fn normalize_extension(raw: &str) -> Option<String> {
    let ext = raw.trim().trim_start_matches('.').to_ascii_lowercase();
    if ext.is_empty() || ext.chars().count() > 16 {
        return None;
    }
    if ext
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '+' || c == '-')
    {
        Some(ext)
    } else {
        None
    }
}

/// Parse a comma/space/semicolon separated extension list into normalized unique extensions.
pub fn parse_extension_list(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in raw.split([',', ';', ' ']) {
        if let Some(ext) = normalize_extension(part) {
            if !out.contains(&ext) {
                out.push(ext);
            }
        }
    }
    out
}

/// Validate a relative category folder name. Returns None for empty names, path traversal,
/// absolute paths, separators, or names that cannot be used on Windows.
pub fn sanitize_folder_name(raw: &str) -> Option<String> {
    let base = raw.trim();
    if base.is_empty() || base == "." || base == ".." {
        return None;
    }
    if base.contains(['/', '\\', ':', '<', '>', '"', '|', '?', '*'])
        || base.chars().any(|c| c.is_control())
    {
        return None;
    }
    let mut cleaned = base.trim_end_matches(['.', ' ']).to_string();
    if cleaned.is_empty() {
        return None;
    }
    let upper = cleaned.to_ascii_uppercase();
    let stem = upper.split('.').next().unwrap_or("").trim();
    let reserved = matches!(
        stem,
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if reserved {
        cleaned.insert(0, '_');
    }
    Some(cleaned)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFolder {
    pub directory: PathBuf,
    pub category_id: Option<String>,
    pub category_name: Option<String>,
}

fn file_extension(filename: &str) -> Option<String> {
    let trimmed = filename.trim().trim_end_matches(['.', ' ']);
    let (_, ext) = trimmed.rsplit_once('.')?;
    normalize_extension(ext)
}

/// Decide where a download should be saved.
///
/// - `override_dir`: explicit folder chosen by the user; wins over all rules.
/// - Torrents default to the configured torrent folder and are never sorted by category.
/// - HTTP(S): with `auto_organize` on, the first enabled category whose extension list matches wins;
///   unmatched files fall to the enabled `other` category's folder or, if absent/disabled, the root.
/// - With `auto_organize` off, HTTP(S) files go directly into the root folder.
pub fn resolve_download_folder(
    settings: &Settings,
    kind: DownloadKind,
    filename: &str,
    override_dir: Option<&str>,
) -> ResolvedFolder {
    if let Some(dir) = override_dir.map(str::trim).filter(|d| !d.is_empty()) {
        return ResolvedFolder {
            directory: PathBuf::from(dir),
            category_id: None,
            category_name: None,
        };
    }
    let root_text = settings.default_save_dir.trim();
    let root = PathBuf::from(if root_text.is_empty() { "." } else { root_text });

    if kind == DownloadKind::Torrent {
        return ResolvedFolder {
            directory: settings.resolved_torrent_dir(),
            category_id: Some("torrents".to_string()),
            category_name: Some("Torrents".to_string()),
        };
    }

    if !settings.auto_organize {
        return ResolvedFolder {
            directory: root,
            category_id: None,
            category_name: None,
        };
    }

    let ext = file_extension(filename);
    let mut fallback_other: Option<&CategoryRule> = None;
    for category in settings.categories.iter().filter(|c| c.enabled) {
        if category.id == "other" {
            fallback_other = Some(category);
            continue;
        }
        if let Some(ext) = &ext {
            let matched = category
                .extensions
                .iter()
                .filter_map(|e| normalize_extension(e))
                .any(|e| e == *ext);
            if matched {
                let folder = sanitize_folder_name(&category.folder).unwrap_or_else(|| {
                    sanitize_folder_name(&category.name).unwrap_or_else(|| "Other".to_string())
                });
                return ResolvedFolder {
                    directory: root.join(folder),
                    category_id: Some(category.id.clone()),
                    category_name: Some(category.name.clone()),
                };
            }
        }
    }

    if let Some(other) = fallback_other {
        let folder = sanitize_folder_name(&other.folder).unwrap_or_else(|| "Other".to_string());
        ResolvedFolder {
            directory: root.join(folder),
            category_id: Some(other.id.clone()),
            category_name: Some(other.name.clone()),
        }
    } else {
        ResolvedFolder {
            directory: root,
            category_id: None,
            category_name: None,
        }
    }
}

/// Root + default folder candidates that should exist for these settings (root, resolved torrent
/// folder, and enabled category folders when auto-organize is on).
pub fn folders_to_create(settings: &Settings) -> Vec<PathBuf> {
    let root_text = settings.default_save_dir.trim();
    if root_text.is_empty() {
        return Vec::new();
    }
    let root = PathBuf::from(root_text);
    let torrent_dir = settings.resolved_torrent_dir();
    let mut dirs = vec![root.clone()];
    if !dirs.contains(&torrent_dir) {
        dirs.push(torrent_dir);
    }
    if settings.auto_organize {
        for category in settings.categories.iter().filter(|c| c.enabled) {
            if let Some(folder) = sanitize_folder_name(&category.folder) {
                let dir = root.join(folder);
                if !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
        }
    }
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings::default()
    }

    #[test]
    fn default_categories_cover_expected_types() {
        let rules = default_categories();
        assert!(rules.iter().any(|r| r.id == "video" && r.enabled));
        assert!(rules.iter().any(|r| r.id == "compressed" && r.enabled));
        assert!(rules.iter().any(|r| r.id == "other" && r.enabled));
        assert_eq!(rules.last().unwrap().id, "other");
    }

    #[test]
    fn ext_normalization_and_parsing() {
        assert_eq!(normalize_extension(" .MKV "), Some("mkv".into()));
        assert_eq!(normalize_extension("tar.gz"), None);
        assert_eq!(
            parse_extension_list("mp4, .MKV; mp4  rar"),
            vec!["mp4", "mkv", "rar"]
        );
    }

    #[test]
    fn sanitize_folder_names_rejects_unsafe() {
        assert_eq!(sanitize_folder_name("Video").as_deref(), Some("Video"));
        assert_eq!(sanitize_folder_name("  Music  ").as_deref(), Some("Music"));
        assert_eq!(sanitize_folder_name("..\\Evil"), None);
        assert_eq!(sanitize_folder_name("a/b"), None);
        assert_eq!(sanitize_folder_name("C:\\Temp"), None);
        assert_eq!(sanitize_folder_name(""), None);
        assert_eq!(sanitize_folder_name("CON").as_deref(), Some("_CON"));
    }

    #[test]
    fn classifies_http_files_by_extension() {
        let s = settings();
        let root = PathBuf::from(&s.default_save_dir);
        assert_eq!(
            resolve_download_folder(&s, DownloadKind::Http, "Movie.MKV", None).directory,
            root.join("Video")
        );
        assert_eq!(
            resolve_download_folder(&s, DownloadKind::Http, "archive.7z", None).directory,
            root.join("Compressed")
        );
        assert_eq!(
            resolve_download_folder(&s, DownloadKind::Http, "song.FLAC", None).directory,
            root.join("Music")
        );
        assert_eq!(
            resolve_download_folder(&s, DownloadKind::Http, "something.unknown", None).directory,
            root.join("Other")
        );
    }

    #[test]
    fn unknown_files_go_to_root_when_other_is_disabled() {
        let mut s = settings();
        s.categories.retain(|c| c.id != "other");
        let root = PathBuf::from(&s.default_save_dir);
        assert_eq!(
            resolve_download_folder(&s, DownloadKind::Http, "file.xyz", None).directory,
            root
        );
        let mut s = settings();
        for c in s.categories.iter_mut() {
            if c.id == "other" {
                c.enabled = false;
            }
        }
        assert_eq!(
            resolve_download_folder(&s, DownloadKind::Http, "file.xyz", None).directory,
            root
        );
    }

    #[test]
    fn auto_organize_off_puts_everything_in_root() {
        let mut s = settings();
        s.auto_organize = false;
        let root = PathBuf::from(&s.default_save_dir);
        assert_eq!(
            resolve_download_folder(&s, DownloadKind::Http, "video.mkv", None).directory,
            root
        );
    }

    #[test]
    fn torrents_always_default_to_torrents_folder() {
        let mut s = settings();
        let root = PathBuf::from(&s.default_save_dir);
        let resolved = resolve_download_folder(&s, DownloadKind::Torrent, "Movie.mkv", None);
        assert_eq!(resolved.directory, root.join("Torrents"));
        s.auto_organize = false;
        assert_eq!(
            resolve_download_folder(&s, DownloadKind::Torrent, "linux.iso", None).directory,
            root.join("Torrents")
        );
        s.default_torrent_dir = "E:\\Media\\Torrents".to_string();
        assert_eq!(
            resolve_download_folder(&s, DownloadKind::Torrent, "linux.iso", None).directory,
            PathBuf::from("E:\\Media\\Torrents")
        );
        assert!(folders_to_create(&s).contains(&PathBuf::from("E:\\Media\\Torrents")));
    }

    #[test]
    fn custom_folder_and_category_overrides_work() {
        let s = settings();
        let root = PathBuf::from(&s.default_save_dir);
        assert_eq!(
            resolve_download_folder(&s, DownloadKind::Http, "a.bin", Some("D:\\Stuff")).directory,
            PathBuf::from("D:\\Stuff")
        );
        let mut s2 = s.clone();
        for c in s2.categories.iter_mut() {
            if c.id == "video" {
                c.folder = "Movies".into();
            }
        }
        assert_eq!(
            resolve_download_folder(&s2, DownloadKind::Http, "a.mkv", None).directory,
            root.join("Movies")
        );
    }

    #[test]
    fn folders_to_create_includes_root_torrents_and_categories() {
        let s = settings();
        let root = PathBuf::from(&s.default_save_dir);
        let dirs = folders_to_create(&s);
        assert!(dirs.contains(&root));
        assert!(dirs.contains(&root.join("Torrents")));
        assert!(dirs.contains(&root.join("Video")));
        assert!(dirs.contains(&root.join("Compressed")));
        assert!(dirs.contains(&root.join("Other")));
    }
}
