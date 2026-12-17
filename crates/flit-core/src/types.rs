use std::fmt;
use std::str::FromStr;

use chrono::{NaiveDate, NaiveTime};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub type DownloadId = Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadKind {
    Http,
    Torrent,
}

impl DownloadKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Torrent => "torrent",
        }
    }
}

impl FromStr for DownloadKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "http" => Ok(Self::Http),
            "torrent" => Ok(Self::Torrent),
            other => Err(format!("unknown download kind: {other}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadStatus {
    Queued,
    Probing,
    Downloading,
    Paused,
    /// A filename/folder conflict needs the user to choose Overwrite or Keep both.
    NeedsDecision,
    Completed,
    Failed,
}

impl DownloadStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Probing => "probing",
            Self::Downloading => "downloading",
            Self::Paused => "paused",
            Self::NeedsDecision => "needs_decision",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed)
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Probing | Self::Downloading)
    }
}

impl FromStr for DownloadStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "queued" => Ok(Self::Queued),
            "probing" => Ok(Self::Probing),
            "downloading" => Ok(Self::Downloading),
            "paused" => Ok(Self::Paused),
            "needs_decision" => Ok(Self::NeedsDecision),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            other => Err(format!("unknown download status: {other}")),
        }
    }
}

impl fmt::Display for DownloadStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Queued => "Queued",
            Self::Probing => "Connecting",
            Self::Downloading => "Downloading",
            Self::Paused => "Paused",
            Self::NeedsDecision => "Needs decision",
            Self::Completed => "Complete",
            Self::Failed => "Error",
        };
        f.write_str(label)
    }
}

/// How Flit handles an existing destination file for a normal download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ConflictResolution {
    /// Ask the user to choose Overwrite or Keep both.
    #[default]
    Ask,
    /// Replace the existing file atomically once the new download is complete.
    Overwrite,
    /// Save alongside the existing file using the next free `Name (n).ext` name.
    KeepBoth,
}

impl ConflictResolution {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Overwrite => "overwrite",
            Self::KeepBoth => "keep_both",
        }
    }
}

impl FromStr for ConflictResolution {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "ask" => Ok(Self::Ask),
            "overwrite" => Ok(Self::Overwrite),
            "keep_both" => Ok(Self::KeepBoth),
            other => Err(format!("unknown conflict resolution: {other}")),
        }
    }
}

/// Metadata learned while probing the remote file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeInfo {
    pub final_url: String,
    pub filename: String,
    pub total_size: Option<u64>,
    pub resumable: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_type: Option<String>,
}

/// One byte-range segment. `start..end` is the absolute byte range; `durable` is the next
/// absolute offset that is safely flushed and may be skipped on resume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentState {
    pub start: u64,
    pub end: u64,
    pub durable: u64,
}

impl SegmentState {
    pub fn new(start: u64, end: u64) -> Self {
        Self {
            start,
            end,
            durable: start,
        }
    }

    pub fn len(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn is_complete(&self) -> bool {
        self.durable >= self.end
    }

    pub fn fetched(&self) -> u64 {
        self.durable.min(self.end).saturating_sub(self.start)
    }
}

/// Resumable state for an HTTP download.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpResume {
    pub probe: ProbeInfo,
    pub segments: Vec<SegmentState>,
}

impl HttpResume {
    pub fn downloaded(&self) -> u64 {
        self.segments.iter().map(SegmentState::fetched).sum()
    }
}

/// A durable checkpoint emitted by the HTTP engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CheckpointData {
    pub segments: Vec<SegmentState>,
    pub downloaded: u64,
    pub total: Option<u64>,
    pub resumable: bool,
}

impl CheckpointData {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn from_segments(segments: Vec<SegmentState>, total: Option<u64>, resumable: bool) -> Self {
        let downloaded = segments.iter().map(SegmentState::fetched).sum();
        Self {
            segments,
            downloaded,
            total,
            resumable,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadRecord {
    pub id: DownloadId,
    pub kind: DownloadKind,
    /// URL for HTTP downloads, magnet URI or local `.torrent` path for torrents.
    pub url: String,
    /// Display/final filename. May be updated once the probe resolves a name.
    pub filename: String,
    pub save_dir: String,
    pub final_path: Option<String>,
    pub queue_id: i64,
    pub position: i64,
    pub status: DownloadStatus,
    /// True until the destination folder has been resolved by the category rules. While true,
    /// `save_dir` holds the downloads root placeholder and the HTTP engine receives a folder
    /// resolver. Explicit folder overrides and torrents always store this as false.
    #[serde(default)]
    pub auto_organize: bool,
    /// User's choice for an existing destination file (only used for normal HTTP downloads).
    #[serde(default)]
    pub conflict_resolution: ConflictResolution,
    /// True when a pending conflict already has all bytes in the part file and only needs the
    /// final move (Overwrite or Keep both) after the user decides.
    #[serde(default)]
    pub conflict_complete: bool,
    pub size: Option<u64>,
    pub downloaded: u64,
    pub error: Option<String>,
    pub resume: Option<HttpResume>,
    pub torrent_info_hash: Option<String>,
    pub torrent_selected_files: Option<Vec<usize>>,
    pub connections: Option<u32>,
    pub added_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
}

impl DownloadRecord {
    pub fn progress_fraction(&self) -> Option<f32> {
        let total = self.size?;
        if total == 0 {
            return Some(1.0);
        }
        Some((self.downloaded as f64 / total as f64).clamp(0.0, 1.0) as f32)
    }
}

/// A part-file move that was started but not yet recorded in the download row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingMove {
    pub download_id: DownloadId,
    pub old_dir: String,
    pub new_dir: String,
    pub filename: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueRecord {
    pub id: i64,
    pub name: String,
    pub max_concurrent: u32,
    pub is_default: bool,
    pub position: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScheduleStart {
    Once {
        date: NaiveDate,
        time: NaiveTime,
    },
    /// `days[0]` is Monday and `days[6]` is Sunday.
    Weekly {
        days: [bool; 7],
        time: NaiveTime,
    },
}

impl ScheduleStart {
    pub fn time(&self) -> NaiveTime {
        match self {
            Self::Once { time, .. } => *time,
            Self::Weekly { time, .. } => *time,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AfterFinish {
    #[default]
    None,
    ExitApp,
    Sleep,
    Shutdown,
}

impl AfterFinish {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::ExitApp => "exit_app",
            Self::Sleep => "sleep",
            Self::Shutdown => "shutdown",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::None => "Do nothing",
            Self::ExitApp => "Exit Flit",
            Self::Sleep => "Sleep",
            Self::Shutdown => "Shut down",
        }
    }
}

impl FromStr for AfterFinish {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "none" => Ok(Self::None),
            "exit_app" => Ok(Self::ExitApp),
            "sleep" => Ok(Self::Sleep),
            "shutdown" => Ok(Self::Shutdown),
            other => Err(format!("unknown after-finish action: {other}")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleRecord {
    pub id: i64,
    pub queue_id: i64,
    pub enabled: bool,
    pub start: ScheduleStart,
    pub stop_time: Option<NaiveTime>,
    pub retries: Option<u32>,
    pub after_finish: AfterFinish,
}

/// Download info passed across the browser native-messaging boundary.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserCapture {
    pub url: String,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub referrer: Option<String>,
    #[serde(default)]
    pub cookies: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub mime: Option<String>,
    #[serde(default)]
    pub total_bytes: Option<u64>,
    /// Optional client-generated idempotency key supplied by the browser extension.
    #[serde(default)]
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollectedLink {
    pub url: String,
    #[serde(default)]
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserCollectedLinks {
    pub page_url: String,
    #[serde(default)]
    pub page_title: String,
    #[serde(default)]
    pub referrer: Option<String>,
    #[serde(default)]
    pub cookies: Option<String>,
    pub links: Vec<CollectedLink>,
}
