//! Thin wrapper around `librqbit` used by Flit's desktop app.
//!
//! The wrapper keeps UI/queue code away from librqbit types and exposes serializable snapshots,
//! preview metadata and simple lifecycle operations keyed by info hash.

use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use librqbit::api::TorrentIdOrHash;
use librqbit::limits::LimitsConfig;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, DhtSessionConfig, ManagedTorrent, Session,
    SessionOptions,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum TorrentError {
    #[error("torrent engine error: {0}")]
    Engine(String),
    #[error("torrent operation timed out")]
    Timeout,
    #[error("torrent not found: {0}")]
    NotFound(String),
    #[error("invalid torrent input: {0}")]
    InvalidInput(String),
}

#[derive(Debug, Clone)]
pub enum TorrentInput {
    /// Magnet URI, bare info hash, or http(s) URL to a .torrent file.
    Url(String),
    /// Raw `.torrent` bytes.
    Bytes(Vec<u8>),
}

impl TorrentInput {
    fn to_add(&self) -> AddTorrent<'static> {
        match self {
            Self::Url(url) => AddTorrent::from_url(url.clone()),
            Self::Bytes(bytes) => AddTorrent::from_bytes(bytes.clone()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentFile {
    pub index: usize,
    pub name: String,
    pub length: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TorrentPreview {
    pub info_hash: String,
    pub name: String,
    pub total_bytes: u64,
    pub files: Vec<TorrentFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TorrentSnapshot {
    pub info_hash: String,
    pub name: Option<String>,
    /// One of: initializing, live, paused, error.
    pub state: String,
    pub paused: bool,
    pub finished: bool,
    pub error: Option<String>,
    pub total_bytes: u64,
    pub progress_bytes: u64,
    pub uploaded_bytes: u64,
    pub download_speed_bps: u64,
    pub upload_speed_bps: u64,
    pub file_progress: Vec<u64>,
    pub only_files: Option<Vec<usize>>,
    pub output_folder: String,
    /// Full metadata file list once metadata is available.
    #[serde(default)]
    pub files: Vec<TorrentFile>,
}

impl TorrentSnapshot {
    pub fn ratio(&self) -> f64 {
        if self.progress_bytes == 0 {
            0.0
        } else {
            self.uploaded_bytes as f64 / self.progress_bytes as f64
        }
    }

    pub fn progress_fraction(&self) -> f32 {
        if self.total_bytes == 0 {
            0.0
        } else {
            (self.progress_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0) as f32
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TorrentAdded {
    pub info_hash: String,
    pub name: Option<String>,
    pub already_managed: bool,
    pub snapshot: TorrentSnapshot,
}

pub struct TorrentManager {
    session: Arc<Session>,
}

impl TorrentManager {
    /// Create the embedded torrent engine. `session_dir` is librqbit's default output folder;
    /// each torrent's real destination is supplied when it is added.
    pub async fn new(
        session_dir: &Path,
        dht_enabled: bool,
        listen_port: Option<u16>,
    ) -> Result<Self, TorrentError> {
        std::fs::create_dir_all(session_dir)
            .map_err(|e| TorrentError::Engine(format!("cannot create torrent data folder: {e}")))?;
        let opts = SessionOptions {
            dht: if dht_enabled {
                Some(DhtSessionConfig {
                    bootstrap_addrs: None,
                    port: listen_port,
                    persistence: None,
                })
            } else {
                None
            },
            ..Default::default()
        };
        let session = Session::new_with_opts(session_dir.to_path_buf(), opts)
            .await
            .map_err(|e| TorrentError::Engine(format!("{e:#}")))?;
        Ok(Self { session })
    }

    fn handle(&self, info_hash: &str) -> Result<Arc<ManagedTorrent>, TorrentError> {
        let id = TorrentIdOrHash::parse(info_hash)
            .map_err(|_| TorrentError::InvalidInput(format!("invalid info hash: {info_hash}")))?;
        self.session
            .get(id)
            .ok_or_else(|| TorrentError::NotFound(info_hash.to_string()))
    }

    /// Fetch metadata and file list without adding the torrent to the session permanently.
    pub async fn preview(
        &self,
        input: &TorrentInput,
        output_folder: &Path,
        timeout: Duration,
    ) -> Result<TorrentPreview, TorrentError> {
        std::fs::create_dir_all(output_folder)
            .map_err(|e| TorrentError::Engine(format!("cannot create destination folder: {e}")))?;
        let options = AddTorrentOptions {
            list_only: true,
            output_folder: Some(output_folder.to_string_lossy().to_string()),
            ..Default::default()
        };
        let response = tokio::time::timeout(
            timeout,
            self.session.add_torrent(input.to_add(), Some(options)),
        )
        .await
        .map_err(|_| TorrentError::Timeout)?
        .map_err(|e| TorrentError::Engine(format!("{e:#}")))?;

        match response {
            AddTorrentResponse::ListOnly(list) => {
                let name = list
                    .info
                    .name()
                    .map(|n| n.to_string())
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| "Torrent".to_string());
                let files = list
                    .info
                    .iter_file_details()
                    .enumerate()
                    .map(|(index, details)| TorrentFile {
                        index,
                        name: details.filename.to_string(),
                        length: details.len,
                    })
                    .collect();
                Ok(TorrentPreview {
                    info_hash: list.info_hash.as_string(),
                    name,
                    total_bytes: list.info.lengths().total_length(),
                    files,
                })
            }
            AddTorrentResponse::AlreadyManaged(_, handle) => {
                let mut preview = preview_from_handle(&handle);
                if let Ok((name, files, total)) = handle.with_metadata(|meta| {
                    let name = meta.info.name().map(|n| n.to_string());
                    let files = meta
                        .info
                        .iter_file_details()
                        .enumerate()
                        .map(|(index, details)| TorrentFile {
                            index,
                            name: details.filename.to_string(),
                            length: details.len,
                        })
                        .collect::<Vec<_>>();
                    (name, files, meta.info.lengths().total_length())
                }) {
                    if let Some(name) = name.filter(|n| !n.is_empty()) {
                        preview.name = name;
                    }
                    if !files.is_empty() {
                        preview.files = files;
                        preview.total_bytes = total;
                    }
                }
                Ok(preview)
            }
            AddTorrentResponse::Added(_, _) => Err(TorrentError::Engine(
                "engine returned an added torrent for a list-only request".into(),
            )),
        }
    }

    /// Add a torrent to the session. Returns the existing handle if it is already managed.
    #[allow(clippy::too_many_arguments)]
    pub async fn add(
        &self,
        input: &TorrentInput,
        output_folder: &Path,
        selected_files: Option<Vec<usize>>,
        paused: bool,
        upload_limit_bps: Option<u64>,
        overwrite: bool,
        timeout: Duration,
    ) -> Result<TorrentAdded, TorrentError> {
        std::fs::create_dir_all(output_folder)
            .map_err(|e| TorrentError::Engine(format!("cannot create destination folder: {e}")))?;
        let options = AddTorrentOptions {
            paused,
            only_files: selected_files,
            overwrite,
            output_folder: Some(output_folder.to_string_lossy().to_string()),
            ratelimits: LimitsConfig {
                upload_bps: upload_limit_bps
                    .and_then(|v| u32::try_from(v.min(u32::MAX as u64)).ok())
                    .and_then(NonZeroU32::new),
                download_bps: None,
            },
            ..Default::default()
        };
        let response = tokio::time::timeout(
            timeout,
            self.session.add_torrent(input.to_add(), Some(options)),
        )
        .await
        .map_err(|_| TorrentError::Timeout)?
        .map_err(|e| TorrentError::Engine(format!("{e:#}")))?;

        match response {
            AddTorrentResponse::Added(_, handle) => {
                let snapshot = snapshot_from_handle(&handle);
                Ok(TorrentAdded {
                    info_hash: handle.info_hash().as_string(),
                    name: handle.name(),
                    already_managed: false,
                    snapshot,
                })
            }
            AddTorrentResponse::AlreadyManaged(_, handle) => {
                let snapshot = snapshot_from_handle(&handle);
                Ok(TorrentAdded {
                    info_hash: handle.info_hash().as_string(),
                    name: handle.name(),
                    already_managed: true,
                    snapshot,
                })
            }
            AddTorrentResponse::ListOnly(_) => Err(TorrentError::Engine(
                "engine returned a preview while adding a torrent".into(),
            )),
        }
    }

    pub fn snapshot(&self, info_hash: &str) -> Result<TorrentSnapshot, TorrentError> {
        Ok(snapshot_from_handle(&self.handle(info_hash)?))
    }

    pub async fn pause(&self, info_hash: &str) -> Result<(), TorrentError> {
        let handle = self.handle(info_hash)?;
        self.session
            .pause(&handle)
            .await
            .map_err(|e| TorrentError::Engine(format!("{e:#}")))
    }

    pub async fn resume(&self, info_hash: &str) -> Result<(), TorrentError> {
        let handle = self.handle(info_hash)?;
        self.session
            .unpause(&handle)
            .await
            .map_err(|e| TorrentError::Engine(format!("{e:#}")))
    }

    /// Change which files are selected. Files already downloaded are left in place.
    pub async fn update_files(
        &self,
        info_hash: &str,
        only_files: Vec<usize>,
    ) -> Result<(), TorrentError> {
        let handle = self.handle(info_hash)?;
        let set: std::collections::HashSet<usize> = only_files.into_iter().collect();
        self.session
            .update_only_files(&handle, &set)
            .await
            .map_err(|e| TorrentError::Engine(format!("{e:#}")))
    }

    /// Toggle one file in the download selection and return the refreshed snapshot.
    pub async fn set_file_enabled(
        &self,
        info_hash: &str,
        file_index: usize,
        enabled: bool,
    ) -> Result<TorrentSnapshot, TorrentError> {
        let handle = self.handle(info_hash)?;
        let file_count = handle
            .with_metadata(|meta| meta.info.iter_file_details().count())
            .map_err(|e| TorrentError::Engine(format!("metadata unavailable: {e:#}")))?;
        if file_index >= file_count {
            return Err(TorrentError::InvalidInput(format!(
                "file index {file_index} is out of range for {file_count} files"
            )));
        }
        let mut selected: std::collections::HashSet<usize> = match handle.only_files() {
            Some(list) => list.into_iter().collect(),
            None => (0..file_count).collect(),
        };
        if enabled {
            selected.insert(file_index);
        } else {
            selected.remove(&file_index);
        }
        self.session
            .update_only_files(&handle, &selected)
            .await
            .map_err(|e| TorrentError::Engine(format!("{e:#}")))?;
        Ok(snapshot_from_handle(&handle))
    }

    pub async fn delete(&self, info_hash: &str, delete_files: bool) -> Result<(), TorrentError> {
        let id = TorrentIdOrHash::parse(info_hash)
            .map_err(|_| TorrentError::InvalidInput(format!("invalid info hash: {info_hash}")))?;
        self.session
            .delete(id, delete_files)
            .await
            .map_err(|e| TorrentError::Engine(format!("{e:#}")))
    }

    pub async fn stop(&self) {
        self.session.stop().await;
    }
}

/// Return existing output file paths that a torrent add would collide with.
/// `selected_files` uses the same `TorrentFile.index` values as preview; None means all files.
/// Paths are resolved relative to `output_folder` using only normal path components
/// (rejecting parent-directory traversal); existing directories at file paths count as collisions too.
pub fn existing_output_files(
    preview: &TorrentPreview,
    output_folder: &Path,
    selected_files: Option<&[usize]>,
) -> Vec<PathBuf> {
    let mut collisions = Vec::new();
    for file in &preview.files {
        if let Some(selected) = selected_files {
            if !selected.contains(&file.index) {
                continue;
            }
        }
        let Some(relative) = safe_relative_path(&file.name) else {
            continue;
        };
        let full = output_folder.join(relative);
        if full.exists() {
            collisions.push(full);
        }
    }
    collisions.sort();
    collisions.dedup();
    collisions
}

fn safe_relative_path(name: &str) -> Option<PathBuf> {
    let mut relative = PathBuf::new();
    let mut had_component = false;
    for component in name.split(['/', '\\']) {
        if component.is_empty() || component == "." || component == ".." {
            return None;
        }
        // Reject Windows drive prefixes / alternate data streams, and any other
        // component that could be interpreted as a path root.
        if component.contains(':') {
            return None;
        }
        relative.push(component);
        had_component = true;
    }
    had_component.then_some(relative)
}

fn preview_from_handle(handle: &Arc<ManagedTorrent>) -> TorrentPreview {
    let snapshot = snapshot_from_handle(handle);
    TorrentPreview {
        info_hash: snapshot.info_hash.clone(),
        name: snapshot
            .name
            .clone()
            .unwrap_or_else(|| "Torrent".to_string()),
        total_bytes: snapshot.total_bytes,
        files: Vec::new(),
    }
}

fn snapshot_from_handle(handle: &Arc<ManagedTorrent>) -> TorrentSnapshot {
    let stats = handle.stats();
    let (download_speed_bps, upload_speed_bps) = match &stats.live {
        Some(live) => (live.download_speed.as_bytes(), live.upload_speed.as_bytes()),
        None => (0, 0),
    };
    let files = handle
        .with_metadata(|meta| {
            meta.info
                .iter_file_details()
                .enumerate()
                .map(|(index, details)| TorrentFile {
                    index,
                    name: details.filename.to_string(),
                    length: details.len,
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    TorrentSnapshot {
        info_hash: handle.info_hash().as_string(),
        name: handle.name(),
        state: stats.state.to_string(),
        paused: handle.is_paused(),
        finished: stats.finished,
        error: stats.error.clone(),
        total_bytes: stats.total_bytes,
        progress_bytes: stats.progress_bytes,
        uploaded_bytes: stats.uploaded_bytes,
        download_speed_bps,
        upload_speed_bps,
        file_progress: stats.file_progress,
        only_files: handle.only_files(),
        output_folder: handle.output_folder().to_string_lossy().to_string(),
        files,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "flit-torrent-test-{}-{}-{id}-{label}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn preview_with_files(names: &[&str]) -> TorrentPreview {
        TorrentPreview {
            info_hash: "0".repeat(40),
            name: "Test".to_string(),
            total_bytes: names.len() as u64,
            files: names
                .iter()
                .enumerate()
                .map(|(index, name)| TorrentFile {
                    index,
                    name: (*name).to_string(),
                    length: 1,
                })
                .collect(),
        }
    }

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"x").unwrap();
    }

    #[test]
    fn selected_subset_only_reports_selected_existing_files() {
        let dir = temp_dir("selected");
        touch(&dir.join("a.txt"));
        touch(&dir.join("b.txt"));
        let preview = preview_with_files(&["a.txt", "b.txt"]);

        assert_eq!(
            existing_output_files(&preview, &dir, Some(&[1])),
            vec![dir.join("b.txt")]
        );
        assert_eq!(
            existing_output_files(&preview, &dir, None),
            vec![dir.join("a.txt"), dir.join("b.txt")]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn single_file_name_detects_collision() {
        let dir = temp_dir("single");
        touch(&dir.join("movie.mkv"));
        let preview = preview_with_files(&["movie.mkv"]);

        assert_eq!(
            existing_output_files(&preview, &dir, None),
            vec![dir.join("movie.mkv")]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn nested_folder_paths_and_backslash_separators() {
        let dir = temp_dir("nested");
        touch(&dir.join("folder").join("inner").join("file.txt"));
        touch(&dir.join("win").join("deep").join("file.bin"));
        let preview = preview_with_files(&["folder/inner/file.txt", "win\\deep\\file.bin"]);

        assert_eq!(
            existing_output_files(&preview, &dir, None),
            vec![
                dir.join("folder").join("inner").join("file.txt"),
                dir.join("win").join("deep").join("file.bin"),
            ]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn existing_directory_counts_as_collision_and_missing_files_do_not() {
        let dir = temp_dir("dir");
        std::fs::create_dir_all(dir.join("existing-dir")).unwrap();
        let preview = preview_with_files(&["existing-dir", "missing.txt"]);

        assert_eq!(
            existing_output_files(&preview, &dir, None),
            vec![dir.join("existing-dir")]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn traversal_entries_do_not_escape_output_folder() {
        let root = temp_dir("traversal");
        let output = root.join("output");
        std::fs::create_dir_all(&output).unwrap();
        // An existing file outside output_folder that a traversal entry would hit.
        touch(&root.join("escape.txt"));
        touch(&output.join("ok.txt"));
        let preview = preview_with_files(&[
            "../escape.txt",
            "..\\escape.txt",
            "sub/../../escape.txt",
            "sub/./ok.txt",
            "C:/escape.txt",
            "",
            "ok.txt",
        ]);

        assert_eq!(
            existing_output_files(&preview, &output, None),
            vec![output.join("ok.txt")]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn results_are_sorted_and_deduplicated() {
        let dir = temp_dir("dedup");
        touch(&dir.join("b.txt"));
        touch(&dir.join("a.txt"));
        let preview = preview_with_files(&["b.txt", "a.txt", "a.txt", "a/../b.txt"]);

        assert_eq!(
            existing_output_files(&preview, &dir, Some(&[0, 1, 2, 3])),
            vec![dir.join("a.txt"), dir.join("b.txt")]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
