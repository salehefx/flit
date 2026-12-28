//! Background application service: owns the store, engines, queues, scheduler and IPC commands.
//!
//! The egui UI only sends `Command` values and reads immutable `UiSnapshot`s. Nothing here touches
//! egui, so the service can be reasoned about and tested independently.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{Local, NaiveTime, Utc};
use flit_core::{
    folders_to_create, now_unix, numbered_filename, paths, rename_no_replace, rename_replace,
    resolve_download_folder, AfterFinish, BrowserCapture, BrowserCollectedLinks, CheckpointData,
    CollectedLink, ConflictResolution, DownloadKind, DownloadRecord, DownloadStatus, HttpResume,
    PendingMove, ProbeInfo, QueueRecord, ScheduleRecord, ScheduleStart, Settings,
};
use flit_http::{
    build_client, run_download, DownloadEvent, FolderResolver, HttpOutcome, HttpRequest,
    ProgressSnapshot, RateLimiter, SegmentProgress,
};
use flit_platform::PowerControl;
use flit_scheduler::{validate_schedule, ActionCountdown, ScheduleCommand, ScheduleEngine};
use flit_store::Store;
use flit_torrent::{
    existing_output_files, TorrentAdded, TorrentInput, TorrentManager, TorrentPreview,
    TorrentSnapshot,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::ipc::{self, IpcRequest, IpcResponse};

pub const DEFAULT_RETRIES: u32 = 3;
pub const RETRY_BACKOFF_SECS: u64 = 30;

/// Open Explorer with `path` selected when supported; returns false so callers can fall back to
/// opening the containing folder.
fn reveal_in_explorer(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn()
            .is_ok()
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AddUrlItem {
    pub url: String,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// Explicit per-item folder override. None means use the automatic category/Torrents rules.
    #[serde(default)]
    pub dest_dir: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ScheduleDraft {
    pub queue_id: i64,
    pub enabled: bool,
    pub start: ScheduleStart,
    pub stop_time: Option<NaiveTime>,
    pub retries: Option<u32>,
    pub after_finish: AfterFinish,
}

#[derive(Debug)]
#[allow(dead_code)]
pub enum Command {
    AddUrls {
        items: Vec<AddUrlItem>,
        /// Specific folder used for items without their own `dest_dir` when `organize` is false.
        dest_dir: Option<String>,
        queue_id: Option<i64>,
        start_now: bool,
        /// True: HTTP items are sorted into category folders (or use their own override).
        /// Torrents always default to `<root>\\Torrents` unless an item overrides its folder.
        organize: bool,
    },
    AddTorrent {
        input: TorrentInput,
        output_dir: Option<String>,
        queue_id: Option<i64>,
        selected_files: Option<Vec<usize>>,
        filename: Option<String>,
        start_now: bool,
        /// Only true after the user explicitly confirmed overwriting conflicting files.
        overwrite_existing: bool,
    },
    PreviewTorrent {
        token: u64,
        input: TorrentInput,
        output_dir: String,
    },
    PauseDownload(Uuid),
    ResumeDownload(Uuid),
    SetTorrentFileEnabled {
        id: Uuid,
        file_index: usize,
        enabled: bool,
    },
    RemoveDownload {
        id: Uuid,
        delete_file: bool,
    },
    StartQueue(i64),
    StopQueue(i64),
    AddQueue {
        name: String,
        max_concurrent: u32,
    },
    UpdateQueue(QueueRecord),
    DeleteQueue(i64),
    MoveToQueue {
        id: Uuid,
        queue_id: i64,
    },
    MoveQueueItem {
        id: Uuid,
        direction: i32,
    },
    SaveSchedule {
        id: Option<i64>,
        draft: ScheduleDraft,
    },
    DeleteSchedule(i64),
    SaveSettings(Settings),
    CancelCountdown,
    RegisterNativeHost {
        extension_id: String,
    },
    OpenFile(Uuid),
    OpenFolder(Uuid),
    OpenTarget(String),
    ChangeDownloadFolder {
        id: Uuid,
        folder: String,
    },
    ResolveConflict {
        id: Uuid,
        resolution: ConflictResolution,
    },
    SetDownloadLimit {
        id: Uuid,
        bytes_per_sec: u64,
    },
    Ipc {
        request: IpcRequest,
        reply: oneshot::Sender<IpcResponse>,
    },
    Shutdown,
}

#[derive(Debug, Clone)]
pub struct PendingCollection {
    pub id: u64,
    pub page_url: String,
    pub page_title: String,
    pub links: Vec<CollectedLink>,
    pub headers: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct StatusNotice {
    pub id: u64,
    pub text: String,
    pub is_error: bool,
}

#[derive(Debug, Clone)]
pub struct CountdownInfo {
    pub queue_id: i64,
    pub action: AfterFinish,
    pub remaining_secs: u32,
}

#[derive(Debug, Clone)]
pub struct TorrentPreviewUi {
    pub token: u64,
    pub loading: bool,
    pub result: Option<Result<TorrentPreview, String>>,
}

#[derive(Debug, Clone)]
pub struct UiDownload {
    pub record: DownloadRecord,
    pub speed_bps: u64,
    pub active: bool,
    /// True while an asynchronous part-file move to a new folder is in progress.
    pub moving: bool,
    pub seeding: bool,
    pub manual_paused: bool,
    pub torrent_files_updating: bool,
    pub segments: Vec<SegmentProgress>,
    pub torrent: Option<TorrentSnapshot>,
}

#[derive(Debug, Clone)]
pub struct OpenErrorDialog {
    pub id: u64,
    pub is_folder: bool,
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, Default)]
pub struct UiSnapshot {
    pub downloads: Vec<UiDownload>,
    pub queues: Vec<QueueRecord>,
    pub schedules: Vec<ScheduleRecord>,
    pub settings: Settings,
    pub queue_running: BTreeMap<i64, bool>,
    pub global_speed_bps: u64,
    pub status_notice: Option<StatusNotice>,
    pub missed_schedules: Vec<i64>,
    pub countdown: Option<CountdownInfo>,
    pub torrent_preview: Option<TorrentPreviewUi>,
    pub pending_collection: Option<PendingCollection>,
    pub exit_requested: bool,
    pub focus_request_id: u64,
    pub torrent_init_error: Option<String>,
    pub open_error_dialog: Option<OpenErrorDialog>,
    pub settings_save_ack: u64,
}

impl UiSnapshot {
    pub fn blank(settings: Settings) -> Self {
        Self {
            settings,
            ..Default::default()
        }
    }
}

#[derive(Clone)]
pub struct UiHandle {
    state: Arc<Mutex<Arc<UiSnapshot>>>,
    commands: mpsc::UnboundedSender<Command>,
    shutdown_tx: watch::Sender<bool>,
}

impl UiHandle {
    pub fn snapshot(&self) -> Arc<UiSnapshot> {
        self.state.lock().unwrap().clone()
    }

    pub fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    /// Ask the service to shut down and wait, up to `timeout`, for it to finish cancelling
    /// active downloads, draining their final checkpoints and stopping the torrent session.
    /// Returns `true` when the service reported completion before the timeout.
    pub async fn shutdown_and_wait(&self, timeout: Duration) -> bool {
        self.send(Command::Shutdown);
        let mut rx = self.shutdown_tx.subscribe();
        let wait = async {
            while !*rx.borrow_and_update() {
                if rx.changed().await.is_err() {
                    return;
                }
            }
        };
        tokio::time::timeout(timeout, wait).await.is_ok()
    }
}

/// Start the background service on `runtime`. Opens and validates the database synchronously so
/// startup failures can be shown to the user instead of silently running with temporary storage.
pub fn spawn_service(
    runtime: &tokio::runtime::Handle,
    initial_targets: Vec<String>,
) -> Result<UiHandle, String> {
    let (initial_settings, settings_warning) = Settings::load_with_warning(&paths::config_path());
    let db_path = paths::db_path();
    let store = Store::open(&db_path).map_err(|e| {
        format!(
            "Flit could not open its database:\n{}\n\n{e}\n\nYour downloads were not changed. Close any other Flit or backup tool that may be using the database and try again. If the problem continues, back up the database file before resetting it.",
            db_path.display()
        )
    })?;
    let queues = store.list_queues().map_err(|e| {
        format!(
            "Flit could not read its queues from {}: {e}",
            db_path.display()
        )
    })?;
    let schedules = store.list_schedules().map_err(|e| {
        format!(
            "Flit could not read its schedules from {}: {e}",
            db_path.display()
        )
    })?;
    let mut loaded_records = store.list_downloads().map_err(|e| {
        format!(
            "Flit could not read its downloads from {}: {e}",
            db_path.display()
        )
    })?;
    let pending_moves = store.list_pending_moves().map_err(|e| {
        format!(
            "Flit could not read its pending folder moves from {}: {e}",
            db_path.display()
        )
    })?;
    reconcile_pending_moves(&store, &mut loaded_records, &pending_moves);
    for rec in &mut loaded_records {
        // Interrupted downloads come back as Paused so nothing starts unexpectedly on launch.
        let interrupted = match rec.kind {
            DownloadKind::Http => matches!(
                rec.status,
                DownloadStatus::Probing | DownloadStatus::Downloading
            ),
            DownloadKind::Torrent => rec.status == DownloadStatus::Downloading,
        };
        if interrupted {
            rec.status = DownloadStatus::Paused;
            rec.error = None;
            if let Err(e) = store.update_download(rec) {
                tracing::warn!("could not persist interrupted status for {}: {e}", rec.id);
            }
        }
    }

    let state = Arc::new(Mutex::new(Arc::new(UiSnapshot::blank(initial_settings))));
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (shutdown_tx, _shutdown_rx) = watch::channel(false);
    let handle = UiHandle {
        state: state.clone(),
        commands: cmd_tx.clone(),
        shutdown_tx: shutdown_tx.clone(),
    };
    runtime.spawn(async move {
        let mut service = AppService::new(
            cmd_tx,
            cmd_rx,
            state,
            store,
            queues,
            schedules,
            loaded_records,
            settings_warning,
            shutdown_tx,
        )
        .await;
        service.restore_torrents_on_startup();
        service.run(initial_targets).await;
    });
    Ok(handle)
}

fn reconcile_pending_moves(
    store: &Store,
    records: &mut [DownloadRecord],
    pending_moves: &[PendingMove],
) {
    for pending in pending_moves {
        let Some(rec) = records.iter_mut().find(|r| r.id == pending.download_id) else {
            let _ = store.clear_pending_move(pending.download_id);
            continue;
        };
        let new_part = Path::new(&pending.new_dir).join(format!("{}.flit.part", pending.filename));
        let old_part = Path::new(&pending.old_dir).join(format!("{}.flit.part", pending.filename));
        let mut changed = false;
        if rec.save_dir == pending.old_dir {
            let new_exists = new_part.exists();
            let old_exists = old_part.exists();
            if new_exists && !old_exists {
                // The move completed but the process exited before the record was updated.
                rec.save_dir = pending.new_dir.clone();
                rec.auto_organize = false;
                changed = true;
            } else if new_exists && old_exists {
                // A cross-volume copy was interrupted before removing the source. The old part
                // is still canonical (the record points at old_dir), so clean up the incomplete
                // destination copy to avoid false collisions on a later move.
                match std::fs::remove_file(&new_part) {
                    Ok(()) => tracing::warn!(
                        "removed orphaned partial file {} after interrupted folder move",
                        new_part.display()
                    ),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        tracing::warn!(
                            "could not remove orphaned partial file {}: {e}",
                            new_part.display()
                        );
                        continue;
                    }
                }
            }
        }
        if changed {
            match store.update_download(rec) {
                Ok(()) => {}
                Err(e) => {
                    tracing::error!(
                        "could not reconcile pending move for {}: {e}",
                        pending.download_id
                    );
                    continue;
                }
            }
        }
        let _ = store.clear_pending_move(pending.download_id);
    }
}

#[derive(Default)]
struct DownloadRuntime {
    active_task: bool,
    cancel: Option<CancellationToken>,
    local_limiter: Option<Arc<RateLimiter>>,
    manual_pause: bool,
    retry_at: Option<Instant>,
    retry_count: u32,
    removed: bool,
    removed_delete_file: bool,
    /// True while a background task is moving the partial file to another folder.
    folder_move_pending: bool,
    /// When a NeedsDecision outcome had all bytes already downloaded, only finalization remains.
    conflict_complete: bool,
    cleanup_dir: Option<PathBuf>,
    cleanup_filename: Option<String>,
    speed_bps: u64,
    last_bytes: u64,
    last_time: Option<Instant>,
    /// Transient request headers (cookies/Referer/User-Agent from browser handoff). Never persisted.
    headers: Vec<(String, String)>,
    /// True while a torrent occupies a queue concurrency slot.
    torrent_slot: bool,
    seeding_active: bool,
    seeding_started: Option<Instant>,
    /// Torrent was paused automatically because the user unchecked every file.
    paused_for_empty_selection: bool,
    /// A per-file selection update is currently running for this torrent.
    file_selection_updating: bool,
    segments: Vec<SegmentProgress>,
    torrent_snapshot: Option<TorrentSnapshot>,
}

enum ServiceEvent {
    HttpEvent {
        id: Uuid,
        event: DownloadEvent,
    },
    HttpDone {
        id: Uuid,
        outcome: HttpOutcome,
    },
    TorrentAdded {
        id: Uuid,
        result: Result<TorrentAdded, TorrentAddError>,
    },
    TorrentPreviewDone {
        token: u64,
        result: Result<TorrentPreview, String>,
    },
    TorrentFileSelection {
        id: Uuid,
        result: Result<TorrentSnapshot, String>,
    },
    TorrentRestored {
        id: Uuid,
        result: Result<TorrentAdded, TorrentAddError>,
    },
    FolderMoved {
        id: Uuid,
        new_dir: String,
        result: Result<(), String>,
    },
}

struct AppService {
    store: Store,
    client: reqwest::Client,
    settings: Settings,
    records: HashMap<Uuid, DownloadRecord>,
    runtime: HashMap<Uuid, DownloadRuntime>,
    queues: Vec<QueueRecord>,
    schedules: Vec<ScheduleRecord>,
    queue_running: HashMap<i64, bool>,
    /// Queues currently in a run started by a schedule: queue_id -> schedule_id.
    scheduled_run_queues: HashMap<i64, i64>,
    countdown: Option<ActionCountdown>,
    schedule_engine: ScheduleEngine<Local>,
    events_tx: mpsc::UnboundedSender<ServiceEvent>,
    events_rx: mpsc::UnboundedReceiver<ServiceEvent>,
    cmd_rx: mpsc::UnboundedReceiver<Command>,
    snapshot: Arc<Mutex<Arc<UiSnapshot>>>,
    commands_tx: mpsc::UnboundedSender<Command>,
    global_limiter: Arc<RateLimiter>,
    torrent: Option<Arc<TorrentManager>>,
    torrent_init_error: Option<String>,
    pending_collection: Option<PendingCollection>,
    next_collection_id: u64,
    next_notice_id: u64,
    status_notice: Option<StatusNotice>,
    exit_requested: bool,
    focus_request_id: u64,
    torrent_preview: Option<TorrentPreviewUi>,
    shutting_down: bool,
    torrent_stop: Option<tokio::task::JoinHandle<()>>,
    shutdown_tx: watch::Sender<bool>,
    recent_ipc_requests: VecDeque<String>,
    next_dialog_id: u64,
    open_error_dialog: Option<OpenErrorDialog>,
    settings_save_ack: u64,
}

impl AppService {
    #[allow(clippy::too_many_arguments)]
    async fn new(
        commands_tx: mpsc::UnboundedSender<Command>,
        cmd_rx: mpsc::UnboundedReceiver<Command>,
        snapshot: Arc<Mutex<Arc<UiSnapshot>>>,
        store: Store,
        queues: Vec<QueueRecord>,
        schedules: Vec<ScheduleRecord>,
        loaded_records: Vec<DownloadRecord>,
        settings_warning: Option<String>,
        shutdown_tx: watch::Sender<bool>,
    ) -> Self {
        let settings = Settings::load(&paths::config_path());
        let startup_notice: Option<String> = settings_warning;
        let mut records = HashMap::new();
        let mut runtime = HashMap::new();
        for rec in loaded_records {
            let rec_id = rec.id;
            records.insert(rec_id, rec);
            runtime.insert(rec_id, DownloadRuntime::default());
        }

        let client = build_client().unwrap_or_else(|e| {
            tracing::warn!("could not build configured HTTP client: {e}");
            reqwest::Client::new()
        });
        let global_limiter = Arc::new(RateLimiter::new(settings.global_download_limit_bps));
        let (events_tx, events_rx) = mpsc::unbounded_channel();

        let torrent_dir = paths::app_data_dir().join("torrents");
        let (torrent, torrent_init_error) =
            match TorrentManager::new(&torrent_dir, settings.torrent_dht, None).await {
                Ok(manager) => (Some(Arc::new(manager)), None),
                Err(e) => {
                    tracing::warn!("torrent engine unavailable: {e}");
                    (None, Some(e.to_string()))
                }
            };

        let mut service = Self {
            store,
            client,
            settings,
            records,
            runtime,
            queues,
            schedules,
            queue_running: HashMap::new(),
            scheduled_run_queues: HashMap::new(),
            countdown: None,
            schedule_engine: ScheduleEngine::new(Local),
            events_tx,
            events_rx,
            cmd_rx,
            snapshot,
            commands_tx,
            global_limiter,
            torrent,
            torrent_init_error,
            pending_collection: None,
            next_collection_id: 1,
            next_notice_id: 1,
            status_notice: None,
            exit_requested: false,
            focus_request_id: 0,
            torrent_preview: None,
            shutting_down: false,
            torrent_stop: None,
            shutdown_tx,
            recent_ipc_requests: VecDeque::new(),
            next_dialog_id: 0,
            open_error_dialog: None,
            settings_save_ack: 0,
        };

        // Make sure every known queue has a runtime state entry.
        for queue in service.queues.clone() {
            service.queue_running.insert(queue.id, false);
        }
        // Keep the startup preference in sync with the actual Windows Run entry (installer task,
        // manual edits, etc.) so Settings never lies about whether Flit starts with Windows.
        let actual_startup = flit_platform::is_start_with_windows_enabled();
        if service.settings.start_with_windows != actual_startup {
            service.settings.start_with_windows = actual_startup;
            if let Err(e) = service.settings.save(&paths::config_path()) {
                tracing::warn!("could not save reconciled startup setting: {e}");
            }
        }
        if let Some(text) = startup_notice {
            service.set_notice(text, true);
        }
        if let Err(e) = ensure_settings_folders(&service.settings) {
            service.set_notice(format!("Could not create download folders: {e}"), true);
        }

        // Start local IPC server with a fresh per-run token.
        match ipc::ensure_ipc_token() {
            Ok(token) => {
                let commands = service.commands_tx.clone();
                tokio::spawn(ipc::run_ipc_server(token, commands));
            }
            Err(e) => {
                tracing::warn!("could not write IPC token: {e}");
                service.set_notice(
                    "Browser integration is unavailable because Flit could not create its local IPC token.",
                    true,
                );
            }
        }

        service
    }

    pub async fn run(mut self, initial_targets: Vec<String>) {
        for target in initial_targets {
            let target = target.trim().to_string();
            if !target.is_empty() {
                self.open_target(&target, true);
            }
        }
        self.publish_snapshot();

        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;

        loop {
            tokio::select! {
                biased;
                cmd = self.cmd_rx.recv() => {
                    match cmd {
                        Some(Command::Shutdown) => self.begin_shutdown(),
                        // Ignore new work once shutdown has begun; keep draining service events so
                        // active downloads can persist their final checkpoints.
                        Some(_) if self.shutting_down => {}
                        Some(command) => self.handle_command(command),
                        None => break,
                    }
                }
                event = self.events_rx.recv() => {
                    match event {
                        Some(event) => self.handle_event(event),
                        None => break,
                    }
                }
                _ = ticker.tick() => {
                    if !self.shutting_down {
                        self.on_tick();
                    }
                }
            }
            if self.shutting_down && self.shutdown_drained() {
                break;
            }
        }
        self.finish_shutdown().await;
    }

    // ---------------------------------------------------------------------
    // Snapshot publishing and notices
    // ---------------------------------------------------------------------

    fn publish_snapshot(&self) {
        let mut downloads: Vec<UiDownload> = self
            .records
            .values()
            .map(|rec| {
                let rt = self.runtime.get(&rec.id);
                UiDownload {
                    record: rec.clone(),
                    speed_bps: rt.map(|r| r.speed_bps).unwrap_or(0),
                    active: rt.map(|r| r.active_task || r.torrent_slot).unwrap_or(false),
                    moving: rt.map(|r| r.folder_move_pending).unwrap_or(false),
                    seeding: rt.map(|r| r.seeding_active).unwrap_or(false),
                    manual_paused: rt.map(|r| r.manual_pause).unwrap_or(false),
                    torrent_files_updating: rt.map(|r| r.file_selection_updating).unwrap_or(false),
                    segments: rt.map(|r| r.segments.clone()).unwrap_or_default(),
                    torrent: rt.and_then(|r| r.torrent_snapshot.clone()),
                }
            })
            .collect();
        downloads.sort_by(|a, b| {
            b.record
                .added_at
                .cmp(&a.record.added_at)
                .then_with(|| a.record.id.cmp(&b.record.id))
        });
        let global_speed_bps = downloads
            .iter()
            .filter(|d| d.record.status.is_active() || d.seeding)
            .map(|d| d.speed_bps)
            .sum();
        let snapshot = UiSnapshot {
            downloads,
            queues: self.queues.clone(),
            schedules: self.schedules.clone(),
            settings: self.settings.clone(),
            queue_running: self
                .queues
                .iter()
                .map(|q| {
                    (
                        q.id,
                        self.queue_running.get(&q.id).copied().unwrap_or(false),
                    )
                })
                .collect(),
            global_speed_bps,
            status_notice: self.status_notice.clone(),
            missed_schedules: self.schedule_engine.missed_schedule_ids(),
            countdown: self.countdown.as_ref().map(|c| CountdownInfo {
                queue_id: c.queue_id,
                action: c.action,
                remaining_secs: c.remaining_secs(),
            }),
            torrent_preview: self.torrent_preview.clone(),
            pending_collection: self.pending_collection.clone(),
            exit_requested: self.exit_requested,
            focus_request_id: self.focus_request_id,
            torrent_init_error: self.torrent_init_error.clone(),
            open_error_dialog: self.open_error_dialog.clone(),
            settings_save_ack: self.settings_save_ack,
        };
        *self.snapshot.lock().unwrap() = Arc::new(snapshot);
    }

    fn show_open_error(&mut self, is_folder: bool, name: &str, path: &Path) {
        self.next_dialog_id = self.next_dialog_id.wrapping_add(1).max(1);
        self.open_error_dialog = Some(OpenErrorDialog {
            id: self.next_dialog_id,
            is_folder,
            name: name.to_string(),
            path: path.to_string_lossy().to_string(),
        });
    }

    fn open_existing_path(&mut self, path: &Path) {
        if let Err(e) = open::that(path) {
            self.set_notice(format!("Could not open {}: {e}", path.display()), true);
        }
    }

    fn set_notice(&mut self, text: impl Into<String>, is_error: bool) {
        let id = self.next_notice_id;
        self.next_notice_id = self.next_notice_id.wrapping_add(1);
        self.status_notice = Some(StatusNotice {
            id,
            text: text.into(),
            is_error,
        });
    }

    fn queue_name(&self, queue_id: i64) -> String {
        self.queues
            .iter()
            .find(|q| q.id == queue_id)
            .map(|q| q.name.clone())
            .unwrap_or_else(|| format!("Queue {queue_id}"))
    }

    // ---------------------------------------------------------------------
    // Command handling
    // ---------------------------------------------------------------------

    fn handle_command(&mut self, command: Command) {
        match command {
            Command::AddUrls {
                items,
                dest_dir,
                queue_id,
                start_now,
                organize,
            } => {
                let added = self.add_urls_internal(items, dest_dir, queue_id, start_now, organize);
                if added > 0 {
                    self.set_notice(
                        format!(
                            "Added {added} download{}.",
                            if added == 1 { "" } else { "s" }
                        ),
                        false,
                    );
                }
                self.pump_queues();
                self.finalize_idle_queues();
                self.publish_snapshot();
            }
            Command::AddTorrent {
                input,
                output_dir,
                queue_id,
                selected_files,
                filename,
                start_now,
                overwrite_existing,
            } => {
                if self.add_torrent_record(
                    input,
                    output_dir,
                    queue_id,
                    selected_files,
                    filename,
                    start_now,
                    overwrite_existing,
                ) {
                    self.pump_queues();
                    self.finalize_idle_queues();
                }
                self.publish_snapshot();
            }
            Command::PreviewTorrent {
                token,
                input,
                output_dir,
            } => {
                self.start_torrent_preview(token, input, output_dir);
                self.publish_snapshot();
            }
            Command::PauseDownload(id) => {
                self.pause_download(id);
                self.pump_queues();
                self.finalize_idle_queues();
                self.publish_snapshot();
            }
            Command::ResumeDownload(id) => {
                self.resume_download(id);
                self.pump_queues();
                self.finalize_idle_queues();
                self.publish_snapshot();
            }
            Command::SetTorrentFileEnabled {
                id,
                file_index,
                enabled,
            } => {
                self.set_torrent_file_enabled(id, file_index, enabled);
                self.publish_snapshot();
            }
            Command::RemoveDownload { id, delete_file } => {
                self.remove_download(id, delete_file);
                self.pump_queues();
                self.finalize_idle_queues();
                self.publish_snapshot();
            }
            Command::StartQueue(queue_id) => {
                self.start_queue_internal(queue_id);
                self.pump_queues();
                self.finalize_idle_queues();
                self.publish_snapshot();
            }
            Command::StopQueue(queue_id) => {
                self.stop_queue_internal(queue_id);
                self.pump_queues();
                self.finalize_idle_queues();
                self.publish_snapshot();
            }
            Command::AddQueue {
                name,
                max_concurrent,
            } => {
                match self.store.create_queue(&name, max_concurrent.clamp(1, 64)) {
                    Ok(queue) => {
                        self.queues = self
                            .store
                            .list_queues()
                            .unwrap_or_else(|_| self.queues.clone());
                        self.queue_running.insert(queue.id, false);
                        self.set_notice(format!("Queue “{}” created.", queue.name), false);
                    }
                    Err(e) => self.set_notice(format!("Could not create queue: {e}"), true),
                }
                self.publish_snapshot();
            }
            Command::UpdateQueue(queue) => {
                let max_concurrent = queue.max_concurrent.clamp(1, 64);
                let mut updated = queue.clone();
                updated.max_concurrent = max_concurrent;
                match self.store.update_queue(&updated) {
                    Ok(()) => {
                        self.queues = self
                            .store
                            .list_queues()
                            .unwrap_or_else(|_| self.queues.clone());
                        self.pump_queues();
                        self.finalize_idle_queues();
                    }
                    Err(e) => self.set_notice(format!("Could not update queue: {e}"), true),
                }
                self.publish_snapshot();
            }
            Command::DeleteQueue(queue_id) => {
                self.delete_queue(queue_id);
                self.publish_snapshot();
            }
            Command::MoveToQueue { id, queue_id } => {
                self.move_to_queue(id, queue_id);
                self.pump_queues();
                self.finalize_idle_queues();
                self.publish_snapshot();
            }
            Command::MoveQueueItem { id, direction } => {
                self.move_queue_item(id, direction);
                self.pump_queues();
                self.finalize_idle_queues();
                self.publish_snapshot();
            }
            Command::SaveSchedule { id, draft } => {
                self.save_schedule(id, draft);
                self.publish_snapshot();
            }
            Command::DeleteSchedule(id) => {
                match self.store.delete_schedule(id) {
                    Ok(()) => {
                        self.stop_queues_for_schedule(id);
                        self.schedule_engine.forget(id);
                        self.reload_schedules();
                        self.set_notice("Schedule cleared.", false);
                    }
                    Err(e) => self.set_notice(format!("Could not delete schedule: {e}"), true),
                }
                self.publish_snapshot();
            }
            Command::SaveSettings(settings) => {
                self.save_settings(settings);
                self.publish_snapshot();
            }
            Command::CancelCountdown => {
                if self.countdown.take().is_some() {
                    self.set_notice(
                        "Scheduled power action canceled. Flit will stay open.",
                        false,
                    );
                }
                self.publish_snapshot();
            }
            Command::RegisterNativeHost { extension_id } => {
                match ipc::register_native_host(Some(&extension_id)) {
                    Ok(message) => {
                        self.settings.browser_extension_id = extension_id.trim().to_string();
                        let _ = self.settings.save(&paths::config_path());
                        self.set_notice(message, false);
                    }
                    Err(e) => self.set_notice(e, true),
                }
                self.publish_snapshot();
            }
            Command::OpenFile(id) => {
                if let Some(rec) = self.records.get(&id).cloned() {
                    let snapshot = self
                        .runtime
                        .get(&id)
                        .and_then(|rt| rt.torrent_snapshot.clone());
                    let mut handled = false;
                    if rec.kind == DownloadKind::Torrent {
                        if let Some(t) = &snapshot {
                            let output = if t.output_folder.trim().is_empty() {
                                PathBuf::from(&rec.save_dir)
                            } else {
                                PathBuf::from(&t.output_folder)
                            };
                            if t.files.len() == 1 {
                                let file = output.join(&t.files[0].name);
                                if file.is_file() {
                                    self.open_existing_path(&file);
                                } else {
                                    self.show_open_error(false, &t.files[0].name, &file);
                                }
                                handled = true;
                            } else if t.files.len() > 1 {
                                if output.is_dir() {
                                    self.open_existing_path(&output);
                                } else {
                                    self.show_open_error(true, &rec.filename, &output);
                                }
                                handled = true;
                            }
                        }
                    }
                    if !handled {
                        let path = rec
                            .final_path
                            .clone()
                            .filter(|p| !p.is_empty())
                            .map(PathBuf::from)
                            .unwrap_or_else(|| PathBuf::from(&rec.save_dir).join(&rec.filename));
                        if path.exists() {
                            self.open_existing_path(&path);
                        } else if rec.kind == DownloadKind::Torrent {
                            let folder = PathBuf::from(&rec.save_dir);
                            if folder.is_dir() {
                                self.open_existing_path(&folder);
                            } else {
                                self.show_open_error(true, &rec.filename, &folder);
                            }
                        } else {
                            self.show_open_error(false, &rec.filename, &path);
                        }
                    }
                }
                self.publish_snapshot();
            }
            Command::OpenFolder(id) => {
                if let Some(rec) = self.records.get(&id).cloned() {
                    let snapshot = self
                        .runtime
                        .get(&id)
                        .and_then(|rt| rt.torrent_snapshot.clone());
                    let final_file = rec
                        .final_path
                        .as_ref()
                        .filter(|p| !p.trim().is_empty())
                        .map(PathBuf::from);
                    let folder = if rec.kind == DownloadKind::Torrent {
                        snapshot
                            .as_ref()
                            .map(|t| t.output_folder.trim().to_string())
                            .filter(|p| !p.is_empty())
                            .map(PathBuf::from)
                            .or_else(|| {
                                final_file
                                    .as_ref()
                                    .and_then(|p| p.parent().map(Path::to_path_buf))
                            })
                            .unwrap_or_else(|| PathBuf::from(&rec.save_dir))
                    } else {
                        final_file
                            .as_ref()
                            .and_then(|p| p.parent().map(Path::to_path_buf))
                            .unwrap_or_else(|| PathBuf::from(&rec.save_dir))
                    };
                    let revealed = final_file
                        .as_ref()
                        .filter(|p| p.is_file())
                        .map(|p| reveal_in_explorer(p))
                        .unwrap_or(false);
                    if !revealed {
                        if folder.is_dir() {
                            self.open_existing_path(&folder);
                        } else {
                            self.show_open_error(true, &rec.filename, &folder);
                        }
                    }
                }
                self.publish_snapshot();
            }
            Command::OpenTarget(target) => {
                self.open_target(&target, true);
                self.pump_queues();
                self.finalize_idle_queues();
                self.publish_snapshot();
            }
            Command::ChangeDownloadFolder { id, folder } => {
                self.change_download_folder(id, &folder);
                self.pump_queues();
                self.finalize_idle_queues();
                self.publish_snapshot();
            }
            Command::ResolveConflict { id, resolution } => {
                self.resolve_conflict(id, resolution);
                self.pump_queues();
                self.finalize_idle_queues();
                self.publish_snapshot();
            }
            Command::SetDownloadLimit { id, bytes_per_sec } => {
                if let Some(rt) = self.runtime.get_mut(&id) {
                    if let Some(limiter) = &rt.local_limiter {
                        limiter.set_rate(bytes_per_sec);
                    } else {
                        let limiter = Arc::new(RateLimiter::new(bytes_per_sec));
                        rt.local_limiter = Some(limiter);
                    }
                }
                self.publish_snapshot();
            }
            Command::Ipc { request, reply } => {
                // If the client timed out before this command was processed, do not perform
                // side effects that the caller no longer expects (e.g. duplicate browser capture).
                if !reply.is_closed() {
                    let response = self.handle_ipc(request);
                    let _ = reply.send(response);
                }
            }
            Command::Shutdown => {
                self.begin_shutdown();
            }
        }
    }

    fn handle_event(&mut self, event: ServiceEvent) {
        match event {
            ServiceEvent::HttpEvent { id, event } => {
                self.handle_http_event(id, event);
            }
            ServiceEvent::HttpDone { id, outcome } => {
                self.handle_http_done(id, outcome);
            }
            ServiceEvent::TorrentAdded { id, result } => {
                self.handle_torrent_added(id, result);
            }
            ServiceEvent::TorrentPreviewDone { token, result } => {
                if self
                    .torrent_preview
                    .as_ref()
                    .map(|p| p.token == token)
                    .unwrap_or(false)
                {
                    self.torrent_preview = Some(TorrentPreviewUi {
                        token,
                        loading: false,
                        result: Some(result),
                    });
                    self.publish_snapshot();
                }
            }
            ServiceEvent::TorrentFileSelection { id, result } => {
                self.handle_torrent_file_selection(id, result);
            }
            ServiceEvent::TorrentRestored { id, result } => {
                self.handle_torrent_restored(id, result);
            }
            ServiceEvent::FolderMoved {
                id,
                new_dir,
                result,
            } => {
                self.handle_folder_moved(id, new_dir, result);
            }
        }
    }

    fn on_tick(&mut self) {
        // 1. Scheduler transitions (active windows, weekly start-only, one-time schedules).
        let now_utc = Utc::now();
        let commands = self.schedule_engine.tick(now_utc, &self.schedules);
        for command in commands {
            match command {
                ScheduleCommand::StartQueue {
                    schedule_id,
                    queue_id,
                } => {
                    if self.queues.iter().any(|q| q.id == queue_id) {
                        let has_work = self.records.values().any(|r| {
                            r.queue_id == queue_id
                                && !matches!(
                                    r.status,
                                    DownloadStatus::Completed | DownloadStatus::Failed
                                )
                        });
                        self.start_queue_internal(queue_id);
                        if has_work {
                            self.scheduled_run_queues.insert(queue_id, schedule_id);
                        }
                    }
                }
                ScheduleCommand::StopQueue { queue_id, .. } => {
                    if self.queues.iter().any(|q| q.id == queue_id) {
                        self.stop_queue_internal(queue_id);
                    }
                }
            }
        }

        // 2. After-finish countdown.
        if let Some(countdown) = self.countdown.as_mut() {
            let done = countdown.tick(chrono::Duration::seconds(1));
            if done {
                let action = countdown.action;
                let queue_id = countdown.queue_id;
                self.countdown = None;
                self.execute_after_finish(queue_id, action);
            }
        }

        // 3. Retry backoffs.
        let now = Instant::now();
        let due_ids: Vec<Uuid> = self
            .runtime
            .iter()
            .filter_map(|(id, rt)| {
                if rt.retry_at.map(|t| t <= now).unwrap_or(false) {
                    Some(*id)
                } else {
                    None
                }
            })
            .collect();
        for id in due_ids {
            if let Some(rt) = self.runtime.get_mut(&id) {
                rt.retry_at = None;
            }
            let mut updated: Option<DownloadRecord> = None;
            if let Some(rec) = self.records.get_mut(&id) {
                if rec.status == DownloadStatus::Queued && rec.error.is_some() {
                    rec.error = None;
                    updated = Some(rec.clone());
                }
            }
            if let Some(rec) = updated {
                let _ = self.store.update_download(&rec);
            }
        }

        // 4. Torrent monitor.
        self.monitor_torrents();

        // 5. Start work for running queues and settle idle queues.
        self.pump_queues();
        self.finalize_idle_queues();

        self.publish_snapshot();
    }

    fn begin_shutdown(&mut self) {
        if self.shutting_down {
            return;
        }
        self.shutting_down = true;
        let tokens: Vec<CancellationToken> = self
            .runtime
            .values_mut()
            .filter_map(|rt| rt.cancel.take())
            .collect();
        for token in tokens {
            token.cancel();
        }
        // Stop the torrent session concurrently; in-flight add tasks are aborted by it.
        if let Some(manager) = self.torrent.clone() {
            self.torrent_stop = Some(tokio::spawn(async move {
                manager.stop().await;
            }));
        }
    }

    /// True once no HTTP task or folder move is still active. Torrent work is settled by
    /// `TorrentManager::stop()` in `finish_shutdown`.
    fn shutdown_drained(&self) -> bool {
        self.runtime.iter().all(|(id, rt)| {
            if rt.folder_move_pending {
                return false;
            }
            if !rt.active_task {
                return true;
            }
            matches!(self.records.get(id), Some(rec) if rec.kind != DownloadKind::Http)
        })
    }

    async fn finish_shutdown(&mut self) {
        if let Some(stop) = self.torrent_stop.take() {
            let _ = stop.await;
        } else if let Some(manager) = self.torrent.take() {
            manager.stop().await;
        }
        if let Some(manager) = self.torrent.take() {
            drop(manager);
        }
        let _ = self.shutdown_tx.send(true);
    }

    // ---------------------------------------------------------------------
    // HTTP downloads
    // ---------------------------------------------------------------------

    fn add_urls_internal(
        &mut self,
        items: Vec<AddUrlItem>,
        dest_dir: Option<String>,
        queue_id: Option<i64>,
        start_now: bool,
        organize: bool,
    ) -> usize {
        let default_queue_id = self
            .queues
            .iter()
            .find(|q| q.is_default)
            .map(|q| q.id)
            .unwrap_or(1);
        let qid = queue_id
            .filter(|id| self.queues.iter().any(|q| q.id == *id))
            .unwrap_or(default_queue_id);
        let root = self.settings.default_save_dir.trim().to_string();
        let specific_base = match dest_dir {
            Some(raw) => {
                let dir = raw.trim().to_string();
                if dir.is_empty() {
                    self.set_notice("Choose a folder for Specific folder mode.", true);
                    return 0;
                }
                if !Path::new(&dir).is_absolute() {
                    self.set_notice(
                        "Specific folder must be a full folder path (use Browse…).",
                        true,
                    );
                    return 0;
                }
                dir
            }
            None => root.clone(),
        };
        let mut next_pos = self
            .records
            .values()
            .filter(|r| r.queue_id == qid)
            .map(|r| r.position)
            .max()
            .unwrap_or(0)
            + 1;
        let mut added = 0usize;
        for item in items {
            let AddUrlItem {
                url: raw_url,
                filename: filename_hint,
                headers: item_headers,
                dest_dir: item_dest_dir,
            } = item;
            let url = raw_url.trim().to_string();
            if url.is_empty() {
                continue;
            }
            let is_magnet = url.to_ascii_lowercase().starts_with("magnet:");
            let kind = if is_magnet {
                DownloadKind::Torrent
            } else {
                DownloadKind::Http
            };
            let filename = filename_hint
                .as_deref()
                .and_then(flit_http::sanitize_filename)
                .unwrap_or_default();
            let filename = if kind == DownloadKind::Torrent && filename.is_empty() {
                "Torrent".to_string()
            } else {
                filename
            };
            let override_dir = match item_dest_dir {
                Some(raw) => {
                    let dir = raw.trim().to_string();
                    if dir.is_empty() {
                        self.set_notice("Choose a folder for the download.", true);
                        continue;
                    }
                    if !Path::new(&dir).is_absolute() {
                        self.set_notice(
                            "Download folder must be a full folder path (use Browse…).",
                            true,
                        );
                        continue;
                    }
                    Some(dir)
                }
                None => None,
            };
            let (save_dir, auto_organize) = if kind == DownloadKind::Torrent {
                // Torrents use the configured default torrent folder and are never sorted by type.
                let dir = override_dir.unwrap_or_else(|| {
                    self.settings
                        .resolved_torrent_dir()
                        .to_string_lossy()
                        .to_string()
                });
                (dir, false)
            } else if let Some(dir) = override_dir {
                (dir, false)
            } else if organize {
                (root.clone(), true)
            } else {
                (specific_base.clone(), false)
            };
            let id = Uuid::new_v4();
            let rec = DownloadRecord {
                id,
                kind,
                url: url.clone(),
                filename,
                save_dir,
                final_path: None,
                queue_id: qid,
                position: next_pos,
                status: DownloadStatus::Queued,
                auto_organize,
                conflict_resolution: ConflictResolution::Ask,
                conflict_complete: false,
                size: None,
                downloaded: 0,
                error: None,
                resume: None,
                torrent_info_hash: None,
                torrent_selected_files: None,
                connections: if kind == DownloadKind::Http {
                    Some(self.settings.default_connections.clamp(1, 32))
                } else {
                    None
                },
                added_at: now_unix(),
                started_at: None,
                finished_at: None,
            };
            if let Err(e) = self.store.insert_download(&rec) {
                self.set_notice(format!("Could not save download: {e}"), true);
                continue;
            }
            next_pos += 1;
            let headers = if kind == DownloadKind::Http {
                item_headers
            } else {
                Vec::new()
            };
            self.records.insert(id, rec);
            self.runtime.insert(
                id,
                DownloadRuntime {
                    headers,
                    ..Default::default()
                },
            );
            added += 1;
        }
        if added > 0 && start_now {
            if let Some(countdown_queue) = self.countdown.as_ref().map(|c| c.queue_id) {
                let _ = countdown_queue;
                self.countdown = None;
            }
            self.queue_running.insert(qid, true);
        }
        added
    }

    fn open_target(&mut self, target: &str, start_now: bool) {
        let target = target.trim();
        if target.is_empty() {
            return;
        }
        let lower = target.to_ascii_lowercase();
        if lower.starts_with("http://")
            || lower.starts_with("https://")
            || lower.starts_with("magnet:")
        {
            let organize = self.settings.auto_organize;
            self.add_urls_internal(
                vec![AddUrlItem {
                    url: target.to_string(),
                    filename: None,
                    headers: Vec::new(),
                    dest_dir: None,
                }],
                None,
                None,
                start_now,
                organize,
            );
        } else {
            let path = PathBuf::from(target);
            if path.is_file() {
                match std::fs::read(&path) {
                    Ok(bytes) => {
                        let filename = path
                            .file_stem()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_else(|| "Torrent".to_string());
                        self.add_torrent_record(
                            TorrentInput::Bytes(bytes),
                            None,
                            None,
                            None,
                            Some(filename),
                            start_now,
                            false,
                        );
                    }
                    Err(e) => self.set_notice(format!("Could not read torrent file: {e}"), true),
                }
            } else {
                self.set_notice(format!("Unrecognized link or missing file: {target}"), true);
            }
        }
    }

    fn retry_limit_for_queue(&self, queue_id: i64) -> u32 {
        self.schedules
            .iter()
            .filter(|s| s.queue_id == queue_id)
            .find_map(|s| s.retries)
            .unwrap_or(DEFAULT_RETRIES)
    }

    fn active_slot_count(&self, queue_id: i64) -> u32 {
        self.records
            .iter()
            .filter(|(id, rec)| {
                rec.queue_id == queue_id
                    && self
                        .runtime
                        .get(*id)
                        .map(|rt| rt.active_task || rt.torrent_slot)
                        .unwrap_or(false)
            })
            .count() as u32
    }

    fn queue_has_queued(&self, queue_id: i64) -> bool {
        self.records
            .iter()
            .any(|(_, rec)| rec.queue_id == queue_id && rec.status == DownloadStatus::Queued)
    }

    fn queue_has_paused(&self, queue_id: i64) -> bool {
        self.records.iter().any(|(_, rec)| {
            rec.queue_id == queue_id
                && matches!(
                    rec.status,
                    DownloadStatus::Paused | DownloadStatus::NeedsDecision
                )
        })
    }

    fn queue_has_needs_decision(&self, queue_id: i64) -> bool {
        self.records
            .iter()
            .any(|(_, rec)| rec.queue_id == queue_id && rec.status == DownloadStatus::NeedsDecision)
    }

    fn persist(&self, id: Uuid) {
        if let Some(rec) = self.records.get(&id) {
            if let Err(e) = self.store.update_download(rec) {
                tracing::error!("could not persist download {id}: {e}");
            }
        }
    }

    fn persist_checked(&self, id: Uuid) -> Result<(), String> {
        if let Some(rec) = self.records.get(&id) {
            self.store
                .update_download(rec)
                .map_err(|e| format!("could not save download: {e}"))
        } else {
            Ok(())
        }
    }

    fn pump_queues(&mut self) {
        if self.shutting_down {
            return;
        }
        let queues = self.queues.clone();
        let now = Instant::now();
        for queue in queues {
            if !self.queue_running.get(&queue.id).copied().unwrap_or(false) {
                continue;
            }
            let active = self.active_slot_count(queue.id);
            let slots = queue.max_concurrent.saturating_sub(active);
            if slots == 0 {
                continue;
            }
            let mut candidates: Vec<(i64, i64, Uuid)> = self
                .records
                .iter()
                .filter_map(|(id, rec)| {
                    if rec.queue_id != queue.id || rec.status != DownloadStatus::Queued {
                        return None;
                    }
                    let rt = self.runtime.get(id)?;
                    if rt.active_task
                        || rt.torrent_slot
                        || rt.manual_pause
                        || rt.removed
                        || rt.folder_move_pending
                    {
                        return None;
                    }
                    if rec.kind == DownloadKind::Torrent
                        && rec
                            .torrent_selected_files
                            .as_ref()
                            .is_some_and(|files| files.is_empty())
                    {
                        return None;
                    }
                    if rt.retry_at.map(|t| t > now).unwrap_or(false) {
                        return None;
                    }
                    Some((rec.position, rec.added_at, *id))
                })
                .collect();
            candidates.sort_by_key(|(position, added, _)| (*position, *added));
            for (_, _, id) in candidates.into_iter().take(slots as usize) {
                let kind = self.records.get(&id).map(|r| r.kind);
                match kind {
                    Some(DownloadKind::Http) => self.start_http_download(id),
                    Some(DownloadKind::Torrent) => self.start_torrent(id),
                    None => {}
                }
            }
        }
    }

    fn start_http_download(&mut self, id: Uuid) {
        let now = Instant::now();
        let settings_snapshot = self.settings.clone();
        let (request, rec_clone, cancel, local_limiter) = {
            let Some(rec) = self.records.get_mut(&id) else {
                return;
            };
            let rt = self.runtime.entry(id).or_default();
            if rt.active_task || rt.removed {
                return;
            }
            // Defensive repair for an inconsistent persisted record: normally the Destination
            // event clears auto_organize before any checkpoint/resume state exists. Only adopt
            // the resolved folder when its part file actually exists there; otherwise keep the
            // stored folder and let resume fail cleanly instead of pointing at a missing part.
            if rec.auto_organize && rec.resume.is_some() {
                if !rec.filename.is_empty() {
                    let candidate = resolve_download_folder(
                        &settings_snapshot,
                        DownloadKind::Http,
                        &rec.filename,
                        None,
                    )
                    .directory;
                    if candidate
                        .join(format!("{}.flit.part", rec.filename))
                        .exists()
                    {
                        rec.save_dir = candidate.to_string_lossy().to_string();
                    }
                }
                rec.auto_organize = false;
            }
            let needs_resolver = rec.auto_organize && rec.resume.is_none();
            let folder_resolver = if needs_resolver {
                let resolver_settings = settings_snapshot.clone();
                Some(FolderResolver::new(move |filename: &str| {
                    resolve_download_folder(&resolver_settings, DownloadKind::Http, filename, None)
                        .directory
                }))
            } else {
                None
            };
            rec.status = DownloadStatus::Downloading;
            rec.error = None;
            rec.started_at = Some(now_unix());
            rec.finished_at = None;
            let connections = rec
                .connections
                .unwrap_or(settings_snapshot.default_connections)
                .clamp(1, 32);
            let request = HttpRequest {
                download_id: id,
                url: rec.url.clone(),
                dest_dir: PathBuf::from(&rec.save_dir),
                filename_override: if rec.filename.is_empty() {
                    None
                } else {
                    Some(rec.filename.clone())
                },
                connections,
                headers: rt.headers.clone(),
                resume: rec.resume.clone(),
                folder_resolver,
                conflict_resolution: rec.conflict_resolution,
            };
            let cancel = CancellationToken::new();
            let local_limiter = rt
                .local_limiter
                .clone()
                .unwrap_or_else(|| Arc::new(RateLimiter::new(0)));
            rt.active_task = true;
            rt.cancel = Some(cancel.clone());
            rt.local_limiter = Some(local_limiter.clone());
            rt.manual_pause = false;
            rt.removed = false;
            rt.retry_at = None;
            rt.speed_bps = 0;
            rt.last_bytes = rec.downloaded;
            rt.last_time = Some(now);
            rt.segments.clear();
            rt.conflict_complete = false;
            (request, rec.clone(), cancel, local_limiter)
        };
        if let Err(e) = self.store.update_download(&rec_clone) {
            tracing::error!("could not persist started download: {e}");
        }

        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<DownloadEvent>();
        let service_tx = self.events_tx.clone();
        let forward_tx = service_tx.clone();
        let event_id = id;
        let forward = tokio::spawn(async move {
            while let Some(event) = ev_rx.recv().await {
                if forward_tx
                    .send(ServiceEvent::HttpEvent {
                        id: event_id,
                        event,
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        let client = self.client.clone();
        let global = self.global_limiter.clone();
        tokio::spawn(async move {
            let outcome = run_download(
                request,
                &client,
                cancel,
                local_limiter,
                Some(global),
                Some(ev_tx),
            )
            .await;
            let _ = forward.await;
            let _ = service_tx.send(ServiceEvent::HttpDone { id, outcome });
        });
    }

    fn start_torrent(&mut self, id: Uuid) {
        let existing_hashes = self
            .records
            .values()
            .filter(|r| r.id != id)
            .filter_map(|r| r.torrent_info_hash.clone())
            .collect::<Vec<_>>();
        let existing_snapshot = self
            .records
            .get(&id)
            .and_then(|rec| rec.torrent_info_hash.as_deref())
            .and_then(|hash| self.torrent.as_ref()?.snapshot(hash).ok());
        let existing_hash = self
            .records
            .get(&id)
            .and_then(|rec| rec.torrent_info_hash.clone());
        let (url, save_dir, selected, rec_clone, overwrite_confirmed) = {
            let Some(rec) = self.records.get_mut(&id) else {
                return;
            };
            let rt = self.runtime.entry(id).or_default();
            if rt.active_task || rt.removed {
                return;
            }
            rec.status = DownloadStatus::Downloading;
            rec.error = None;
            rec.started_at = Some(now_unix());
            rec.finished_at = None;
            rt.active_task = true;
            rt.cancel = Some(CancellationToken::new());
            rt.manual_pause = false;
            rt.retry_at = None;
            rt.speed_bps = 0;
            rt.seeding_active = false;
            rt.seeding_started = None;
            rt.torrent_slot = false;
            (
                rec.url.clone(),
                PathBuf::from(&rec.save_dir),
                rec.torrent_selected_files.clone(),
                rec.clone(),
                rec.conflict_resolution == ConflictResolution::Overwrite,
            )
        };
        let _ = self.store.update_download(&rec_clone);
        let manager = self.torrent.clone();
        let events_tx = self.events_tx.clone();
        if let (Some(manager), Some(hash), Some(snapshot)) =
            (manager.clone(), existing_hash, existing_snapshot)
        {
            tokio::spawn(async move {
                if snapshot.paused {
                    if let Err(e) = manager.resume(&hash).await {
                        let _ = events_tx.send(ServiceEvent::TorrentAdded {
                            id,
                            result: Err(TorrentAddError::Other(e.to_string())),
                        });
                        return;
                    }
                }
                let result = match manager.snapshot(&hash) {
                    Ok(snapshot) => Ok(TorrentAdded {
                        info_hash: hash,
                        name: snapshot.name.clone(),
                        already_managed: true,
                        snapshot,
                    }),
                    Err(e) => Err(TorrentAddError::Other(e.to_string())),
                };
                let _ = events_tx.send(ServiceEvent::TorrentAdded { id, result });
            });
            return;
        }
        let upload_limit = if self.settings.seed_after_complete {
            None
        } else {
            Some(1_048_576u64)
        };
        tokio::spawn(async move {
            let result = run_torrent_add_task(
                manager,
                url,
                save_dir,
                selected,
                upload_limit,
                overwrite_confirmed,
                existing_hashes,
            )
            .await;
            let _ = events_tx.send(ServiceEvent::TorrentAdded { id, result });
        });
    }

    fn handle_http_event(&mut self, id: Uuid, event: DownloadEvent) {
        if !self.records.contains_key(&id) {
            return;
        }
        if self.runtime.get(&id).map(|r| r.removed).unwrap_or(false) {
            return;
        }
        let mut should_publish = false;
        let mut persist_record: Option<DownloadRecord> = None;
        match event {
            DownloadEvent::Destination { dest_dir, filename } => {
                if let Some(rec) = self.records.get_mut(&id) {
                    rec.save_dir = dest_dir.to_string_lossy().to_string();
                    if !filename.is_empty() {
                        rec.filename = filename;
                    }
                    rec.auto_organize = false;
                    persist_record = Some(rec.clone());
                    should_publish = true;
                }
            }
            DownloadEvent::Probe(info) => {
                let Some(rec) = self.records.get_mut(&id) else {
                    return;
                };
                if !info.filename.is_empty() {
                    rec.filename = info.filename.clone();
                }
                if info.total_size.is_some() {
                    rec.size = info.total_size;
                }
                let existing_segments = rec
                    .resume
                    .as_ref()
                    .map(|r| r.segments.clone())
                    .unwrap_or_default();
                rec.resume = Some(HttpResume {
                    probe: info,
                    segments: existing_segments,
                });
                persist_record = Some(rec.clone());
                should_publish = true;
            }
            DownloadEvent::Progress(snapshot) => {
                self.apply_http_progress(id, snapshot);
                should_publish = true;
            }
            DownloadEvent::Checkpoint(checkpoint) => {
                let Some(rec) = self.records.get_mut(&id) else {
                    return;
                };
                apply_checkpoint(rec, &checkpoint, None);
                if let Some(rt) = self.runtime.get_mut(&id) {
                    rt.segments = segments_progress(&checkpoint);
                }
                persist_record = Some(rec.clone());
            }
        }
        if let Some(rec) = persist_record {
            if let Err(e) = self.store.update_download(&rec) {
                tracing::warn!("checkpoint save failed: {e}");
            }
        }
        if should_publish {
            self.publish_snapshot();
        }
    }

    fn apply_http_progress(&mut self, id: Uuid, snapshot: ProgressSnapshot) {
        let now = Instant::now();
        let Some(rec) = self.records.get_mut(&id) else {
            return;
        };
        rec.downloaded = snapshot.downloaded;
        if let Some(total) = snapshot.total {
            rec.size = Some(total);
        }
        let rt = self.runtime.entry(id).or_default();
        rt.segments = snapshot.segments;
        if rt.active_task {
            let elapsed = rt
                .last_time
                .map(|t| now.duration_since(t).as_secs_f64())
                .unwrap_or(0.0);
            let delta = snapshot.downloaded.saturating_sub(rt.last_bytes);
            if elapsed >= 0.05 {
                let instant_speed = delta as f64 / elapsed;
                // Light smoothing keeps the UI readable without lagging far behind.
                rt.speed_bps = if rt.speed_bps == 0 {
                    instant_speed as u64
                } else {
                    ((rt.speed_bps as f64 * 0.35) + (instant_speed * 0.65)) as u64
                };
                rt.last_time = Some(now);
                rt.last_bytes = snapshot.downloaded;
            }
        }
    }

    fn handle_http_done(&mut self, id: Uuid, outcome: HttpOutcome) {
        // Removed while running: clean up runtime and any requested partial file.
        if let Some(rt) = self.runtime.get(&id) {
            if rt.removed {
                let cleanup_dir = rt.cleanup_dir.clone();
                let cleanup_filename = rt.cleanup_filename.clone();
                let delete = rt.removed_delete_file;
                self.runtime.remove(&id);
                if delete {
                    if let (Some(dir), Some(filename)) = (cleanup_dir, cleanup_filename) {
                        let part = dir.join(format!("{filename}.flit.part"));
                        let final_path = dir.join(&filename);
                        tokio::spawn(async move {
                            let _ = tokio::fs::remove_file(part).await;
                            let _ = tokio::fs::remove_file(final_path).await;
                        });
                    }
                }
                return;
            }
        }
        let Some(rec_snapshot) = self.records.get(&id).cloned() else {
            if let Some(rt) = self.runtime.get_mut(&id) {
                rt.active_task = false;
                rt.cancel = None;
            }
            return;
        };
        if let Some(rt) = self.runtime.get_mut(&id) {
            rt.active_task = false;
            rt.cancel = None;
            rt.speed_bps = 0;
        }
        match outcome {
            HttpOutcome::Completed { path, size, probe } => {
                if let Some(rec) = self.records.get_mut(&id) {
                    rec.status = DownloadStatus::Completed;
                    if !probe.filename.is_empty() {
                        rec.filename = probe.filename;
                    }
                    rec.size = Some(size);
                    rec.downloaded = size;
                    rec.final_path = Some(path.to_string_lossy().to_string());
                    rec.error = None;
                    rec.resume = None;
                    rec.finished_at = Some(now_unix());
                }
                if let Some(rt) = self.runtime.get_mut(&id) {
                    rt.segments.clear();
                    rt.retry_at = None;
                    rt.retry_count = 0;
                    rt.manual_pause = false;
                }
                self.persist(id);
            }
            HttpOutcome::Paused { checkpoint, probe } => {
                if let Some(rec) = self.records.get_mut(&id) {
                    rec.status = DownloadStatus::Paused;
                    rec.error = None;
                    rec.finished_at = None;
                    apply_checkpoint(rec, &checkpoint, probe);
                }
                if let Some(rt) = self.runtime.get_mut(&id) {
                    rt.segments = segments_progress(&checkpoint);
                    rt.retry_at = None;
                }
                self.persist(id);
            }
            HttpOutcome::NeedsDecision {
                final_path,
                part_path,
                complete,
                probe,
                checkpoint,
            } => {
                let _ = (&final_path, &part_path, &checkpoint);
                if let Some(rec) = self.records.get_mut(&id) {
                    if !probe.filename.is_empty() {
                        rec.filename = probe.filename.clone();
                    }
                    rec.status = DownloadStatus::NeedsDecision;
                    rec.error = None;
                    rec.finished_at = None;
                    rec.conflict_complete = complete;
                    if !complete {
                        rec.conflict_resolution = ConflictResolution::Ask;
                    }
                }
                if let Some(rt) = self.runtime.get_mut(&id) {
                    rt.conflict_complete = complete;
                    rt.retry_at = None;
                    rt.manual_pause = false;
                }
                let filename = self
                    .records
                    .get(&id)
                    .map(|r| r.filename.clone())
                    .unwrap_or_default();
                self.persist(id);
                self.set_notice(
                    format!(
                        "“{filename}” already exists. Choose Overwrite or Keep both to continue.",
                    ),
                    false,
                );
            }
            HttpOutcome::Failed {
                error,
                checkpoint,
                probe,
            } => {
                if let Some(rec) = self.records.get_mut(&id) {
                    apply_checkpoint(rec, &checkpoint, probe);
                }
                if let Some(rt) = self.runtime.get_mut(&id) {
                    rt.segments = segments_progress(&checkpoint);
                }
                // Record was loaded above; handle_download_failure will update state and persist.
                let _ = rec_snapshot;
                self.handle_download_failure(id, error.to_string());
            }
        }
        self.pump_queues();
        self.finalize_idle_queues();
        self.publish_snapshot();
    }

    fn resolve_conflict(&mut self, id: Uuid, resolution: ConflictResolution) {
        if !matches!(
            resolution,
            ConflictResolution::Overwrite | ConflictResolution::KeepBoth
        ) {
            return;
        }
        let Some(rec_snapshot) = self.records.get(&id).cloned() else {
            return;
        };
        if rec_snapshot.status != DownloadStatus::NeedsDecision {
            return;
        }
        if rec_snapshot.conflict_complete {
            let dir = PathBuf::from(&rec_snapshot.save_dir);
            let desired = rec_snapshot.filename.clone();
            if desired.is_empty() {
                self.set_notice("The conflicting filename is missing.", true);
                return;
            }
            let part = dir.join(format!("{desired}.flit.part"));
            if !part.exists() {
                self.set_notice(
                    format!(
                        "The completed part file could not be found at {}. Resume the download to try again.",
                        part.display()
                    ),
                    true,
                );
                return;
            }
            let moved: Result<(PathBuf, String), String> = match resolution {
                ConflictResolution::Overwrite => {
                    let final_path = dir.join(&desired);
                    match rename_replace(&part, &final_path) {
                        Ok(()) => Ok((final_path, desired.clone())),
                        Err(e) => Err(format!("Could not replace {}: {e}", final_path.display())),
                    }
                }
                ConflictResolution::KeepBoth => {
                    let mut outcome = None;
                    let mut last_error = None;
                    for n in 0..10_000u32 {
                        let candidate = if n == 0 {
                            desired.clone()
                        } else {
                            numbered_filename(&desired, n)
                        };
                        let final_path = dir.join(&candidate);
                        if final_path.exists() {
                            continue;
                        }
                        match rename_no_replace(&part, &final_path) {
                            Ok(()) => {
                                outcome = Some((final_path, candidate));
                                break;
                            }
                            Err(e) if final_path.exists() => {
                                last_error = Some(e);
                                continue;
                            }
                            Err(e) => {
                                last_error = Some(e);
                                break;
                            }
                        }
                    }
                    match outcome {
                        Some(done) => Ok(done),
                        None => Err(format!(
                            "Could not move the completed download: {}",
                            last_error
                                .map(|e| e.to_string())
                                .unwrap_or_else(|| "no free filename".to_string())
                        )),
                    }
                }
                ConflictResolution::Ask => unreachable!(),
            };
            match moved {
                Ok((path, name)) => {
                    let size = std::fs::metadata(&path)
                        .map(|m| m.len())
                        .unwrap_or(rec_snapshot.downloaded);
                    if let Some(rec) = self.records.get_mut(&id) {
                        rec.conflict_resolution = resolution;
                        rec.conflict_complete = false;
                        rec.status = DownloadStatus::Completed;
                        rec.filename = name;
                        rec.final_path = Some(path.to_string_lossy().to_string());
                        rec.size = Some(size);
                        rec.downloaded = size;
                        rec.resume = None;
                        rec.error = None;
                        rec.finished_at = Some(now_unix());
                    }
                    if let Some(rt) = self.runtime.get_mut(&id) {
                        rt.conflict_complete = false;
                        rt.segments.clear();
                        rt.retry_at = None;
                        rt.retry_count = 0;
                        rt.manual_pause = false;
                    }
                    self.persist(id);
                    self.set_notice("Download complete.", false);
                }
                Err(e) => self.set_notice(e, true),
            }
            return;
        }
        // Conflict was found before work started/resumed. Remember the choice and queue the
        // download so the engine can reserve the right path and proceed without asking again.
        let qid = rec_snapshot.queue_id;
        if let Some(rec) = self.records.get_mut(&id) {
            rec.conflict_resolution = resolution;
            rec.conflict_complete = false;
            rec.status = DownloadStatus::Queued;
            rec.error = None;
            rec.finished_at = None;
        }
        if let Some(rt) = self.runtime.get_mut(&id) {
            rt.conflict_complete = false;
            rt.manual_pause = false;
            rt.retry_at = None;
            rt.retry_count = 0;
        }
        self.persist(id);
        self.countdown = None;
        self.queue_running.insert(qid, true);
    }

    fn change_download_folder(&mut self, id: Uuid, folder: &str) {
        let folder = folder.trim().to_string();
        if folder.is_empty() {
            self.set_notice("Choose a folder first.", true);
            return;
        }
        let new_dir = PathBuf::from(&folder);
        if !new_dir.is_absolute() {
            self.set_notice("Choose a full folder path (use Browse…).", true);
            return;
        }
        let Some(rec_snapshot) = self.records.get(&id).cloned() else {
            return;
        };
        if rec_snapshot.status == DownloadStatus::Completed {
            self.set_notice("Completed files cannot be moved from Flit yet.", true);
            return;
        }
        if self
            .runtime
            .get(&id)
            .map(|rt| rt.folder_move_pending)
            .unwrap_or(false)
        {
            self.set_notice(
                "A folder move is already in progress for this download.",
                true,
            );
            return;
        }
        let active = self
            .runtime
            .get(&id)
            .map(|rt| rt.active_task || rt.torrent_slot)
            .unwrap_or(false);
        if active {
            self.set_notice("Pause the download before changing its folder.", true);
            return;
        }
        if rec_snapshot.kind == DownloadKind::Torrent && rec_snapshot.torrent_info_hash.is_some() {
            self.set_notice(
                "This torrent has already started; its folder can't be changed from here.",
                true,
            );
            return;
        }
        if let Err(e) = std::fs::create_dir_all(&new_dir) {
            self.set_notice(format!("Could not create folder: {e}"), true);
            return;
        }
        // For a paused HTTP download move its part file so resume continues in the new folder.
        if rec_snapshot.kind == DownloadKind::Http && !rec_snapshot.filename.is_empty() {
            let old_dir = PathBuf::from(&rec_snapshot.save_dir);
            let old_part = old_dir.join(format!("{}.flit.part", rec_snapshot.filename));
            if old_part.exists() {
                let new_part = new_dir.join(format!("{}.flit.part", rec_snapshot.filename));
                if new_part.exists() {
                    self.set_notice(
                        format!(
                            "A file named {} already exists in the new folder.",
                            new_part.display()
                        ),
                        true,
                    );
                    return;
                }
                let new_dir_string = new_dir.to_string_lossy().to_string();
                let pending = PendingMove {
                    download_id: id,
                    old_dir: rec_snapshot.save_dir.clone(),
                    new_dir: new_dir_string.clone(),
                    filename: rec_snapshot.filename.clone(),
                    created_at: now_unix(),
                };
                if let Err(e) = self.store.record_pending_move(&pending) {
                    self.set_notice(format!("Could not record the folder move: {e}"), true);
                    return;
                }
                self.runtime.entry(id).or_default().folder_move_pending = true;
                self.publish_snapshot();
                let events_tx = self.events_tx.clone();
                tokio::spawn(async move {
                    let old_part_worker = old_part.clone();
                    let new_part_worker = new_part.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        move_part_file_create_new(&old_part_worker, &new_part_worker)
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("folder move task failed: {e}")));
                    let _ = events_tx.send(ServiceEvent::FolderMoved {
                        id,
                        new_dir: new_dir_string,
                        result,
                    });
                });
                return;
            }
        }
        // No part file to move (queued download, non-resumable record, or torrent not started).
        let old_save_dir = rec_snapshot.save_dir.clone();
        let old_auto_organize = rec_snapshot.auto_organize;
        let was_needs_decision = rec_snapshot.status == DownloadStatus::NeedsDecision;
        let qid = rec_snapshot.queue_id;
        if let Some(rec) = self.records.get_mut(&id) {
            rec.save_dir = new_dir.to_string_lossy().to_string();
            rec.auto_organize = false;
            if rec.kind == DownloadKind::Torrent && was_needs_decision {
                rec.status = DownloadStatus::Queued;
                rec.conflict_resolution = ConflictResolution::Ask;
                rec.conflict_complete = false;
                rec.error = None;
                rec.finished_at = None;
            }
        }
        if let Some(rt) = self.runtime.get_mut(&id) {
            // Moving a queued item to a new folder keeps its paused state if the user paused it.
            if !matches!(rec_snapshot.status, DownloadStatus::Paused) {
                rt.manual_pause = false;
            }
            rt.retry_at = None;
        }
        if let Err(e) = self.persist_checked(id) {
            if let Some(rec) = self.records.get_mut(&id) {
                rec.save_dir = old_save_dir;
                rec.auto_organize = old_auto_organize;
            }
            self.set_notice(e, true);
            return;
        }
        if was_needs_decision && rec_snapshot.kind == DownloadKind::Torrent {
            self.queue_running.insert(qid, true);
        }
        self.set_notice("Download folder changed.", false);
    }

    fn handle_folder_moved(&mut self, id: Uuid, new_dir: String, result: Result<(), String>) {
        let removed = self.runtime.get(&id).map(|rt| rt.removed).unwrap_or(false);
        if removed {
            let delete = self
                .runtime
                .get(&id)
                .map(|rt| rt.removed_delete_file)
                .unwrap_or(false);
            let cleanup_dir = self.runtime.get(&id).and_then(|rt| rt.cleanup_dir.clone());
            let cleanup_filename = self
                .runtime
                .get(&id)
                .and_then(|rt| rt.cleanup_filename.clone());
            self.runtime.remove(&id);
            let _ = self.store.clear_pending_move(id);
            // Only touch the destination folder when the move actually succeeded: on a
            // collision/failure the new path may belong to an unrelated pre-existing file.
            let moved = result.is_ok();
            if delete {
                tokio::spawn(async move {
                    let Some(filename) = cleanup_filename else {
                        return;
                    };
                    if moved {
                        let new_dir_path = PathBuf::from(&new_dir);
                        let _ = tokio::fs::remove_file(
                            new_dir_path.join(format!("{filename}.flit.part")),
                        )
                        .await;
                        let _ = tokio::fs::remove_file(new_dir_path.join(&filename)).await;
                    }
                    if let Some(old_dir) = cleanup_dir {
                        let _ =
                            tokio::fs::remove_file(old_dir.join(format!("{filename}.flit.part")))
                                .await;
                        let _ = tokio::fs::remove_file(old_dir.join(&filename)).await;
                    }
                });
            }
            self.pump_queues();
            self.finalize_idle_queues();
            self.publish_snapshot();
            return;
        }
        if let Some(rt) = self.runtime.get_mut(&id) {
            rt.folder_move_pending = false;
        }
        match result {
            Ok(()) => {
                if let Some(rec) = self.records.get_mut(&id) {
                    rec.save_dir = new_dir;
                    rec.auto_organize = false;
                } else {
                    let _ = self.store.clear_pending_move(id);
                    self.set_notice("Download folder changed.", false);
                    self.pump_queues();
                    self.finalize_idle_queues();
                    self.publish_snapshot();
                    return;
                }
                match self.persist_checked(id) {
                    Ok(()) => {
                        let _ = self.store.clear_pending_move(id);
                        self.set_notice("Download folder changed.", false);
                    }
                    Err(e) => {
                        // Keep the pending-move journal row so the next startup can reconcile
                        // the moved part file with the database.
                        self.set_notice(
                            format!(
                                "The partial file was moved, but the new folder could not be saved: {e}. Flit will reconcile it on the next start."
                            ),
                            true,
                        );
                    }
                }
            }
            Err(e) => {
                let _ = self.store.clear_pending_move(id);
                self.set_notice(format!("Could not move the partial file: {e}"), true);
            }
        }
        self.pump_queues();
        self.finalize_idle_queues();
        self.publish_snapshot();
    }

    fn pause_download(&mut self, id: Uuid) {
        let Some(rec_snapshot) = self.records.get(&id).cloned() else {
            return;
        };
        if rec_snapshot.status == DownloadStatus::Completed {
            return;
        }
        let kind = rec_snapshot.kind;
        let mut pause_torrent_hash: Option<String> = None;
        let mut cancel_token: Option<CancellationToken> = None;
        {
            let Some(rec) = self.records.get_mut(&id) else {
                return;
            };
            let rt = self.runtime.entry(id).or_default();
            rt.manual_pause = true;
            rt.paused_for_empty_selection = false;
            match kind {
                DownloadKind::Http => {
                    if rec.status == DownloadStatus::Queued {
                        rec.status = DownloadStatus::Paused;
                        rec.error = None;
                        rec.finished_at = None;
                        rt.retry_at = None;
                    }
                    if rt.active_task {
                        cancel_token = rt.cancel.clone();
                    }
                }
                DownloadKind::Torrent => {
                    rt.torrent_slot = false;
                    if rec.status == DownloadStatus::Queued
                        || rec.status == DownloadStatus::Downloading
                    {
                        rec.status = DownloadStatus::Paused;
                        rec.error = None;
                        rec.finished_at = None;
                        rt.retry_at = None;
                    }
                    if rec.torrent_info_hash.is_some()
                        && (rt.active_task
                            || matches!(
                                rec_snapshot.status,
                                DownloadStatus::Downloading | DownloadStatus::Queued
                            ))
                    {
                        pause_torrent_hash = rec.torrent_info_hash.clone();
                    }
                }
            }
            if rec.status == DownloadStatus::Paused {
                self.persist(id);
            }
        }
        if let Some(token) = cancel_token {
            token.cancel();
        }
        if let Some(hash) = pause_torrent_hash {
            self.spawn_torrent_pause(hash);
        }
    }

    fn resume_download(&mut self, id: Uuid) {
        if self
            .runtime
            .get(&id)
            .map(|rt| rt.folder_move_pending)
            .unwrap_or(false)
        {
            self.set_notice(
                "Wait for the folder move to finish before resuming this download.",
                true,
            );
            return;
        }
        let Some(rec_snapshot) = self.records.get(&id).cloned() else {
            return;
        };
        if rec_snapshot.status == DownloadStatus::Completed {
            return;
        }
        let qid = rec_snapshot.queue_id;
        {
            let Some(rec) = self.records.get_mut(&id) else {
                return;
            };
            let rt = self.runtime.entry(id).or_default();
            rt.manual_pause = false;
            rt.paused_for_empty_selection = false;
            rt.retry_at = None;
            rt.retry_count = 0;
            rec.status = DownloadStatus::Queued;
            rec.error = None;
            rec.finished_at = None;
        }
        self.persist(id);
        self.countdown = None;
        self.queue_running.insert(qid, true);
    }

    fn remove_download(&mut self, id: Uuid, delete_file: bool) {
        let Some(rec) = self.records.get(&id).cloned() else {
            return;
        };
        let rt = self.runtime.get(&id);
        let active = rt.map(|r| r.active_task || r.torrent_slot).unwrap_or(false);
        let moving = rt.map(|r| r.folder_move_pending).unwrap_or(false);
        if let Err(e) = self.store.delete_download(id) {
            self.set_notice(
                format!(
                    "Could not remove {} from Flit: {e}. Nothing was deleted.",
                    display_name(&rec)
                ),
                true,
            );
            return;
        }

        match rec.kind {
            DownloadKind::Http => {
                if moving {
                    // Keep the runtime entry until the FolderMoved event arrives so the worker's
                    // result can honor the delete request on the new/old part file.
                    if let Some(rt) = self.runtime.get_mut(&id) {
                        rt.removed = true;
                        rt.removed_delete_file = delete_file;
                        rt.cleanup_dir = Some(PathBuf::from(&rec.save_dir));
                        rt.cleanup_filename = Some(rec.filename.clone());
                    }
                    self.records.remove(&id);
                } else if active {
                    if let Some(rt) = self.runtime.get_mut(&id) {
                        rt.removed = true;
                        rt.removed_delete_file = delete_file;
                        rt.cleanup_dir = Some(PathBuf::from(&rec.save_dir));
                        rt.cleanup_filename = Some(rec.filename.clone());
                        if let Some(token) = rt.cancel.take() {
                            token.cancel();
                        }
                        rt.manual_pause = true;
                    }
                    self.records.remove(&id);
                } else {
                    self.runtime.remove(&id);
                    self.records.remove(&id);
                    if delete_file {
                        let dir = PathBuf::from(&rec.save_dir);
                        let filename = rec.filename.clone();
                        let final_path = rec
                            .final_path
                            .clone()
                            .filter(|p| !p.is_empty())
                            .map(PathBuf::from)
                            .unwrap_or_else(|| dir.join(&filename));
                        tokio::spawn(async move {
                            if final_path.exists() {
                                let _ = tokio::fs::remove_file(&final_path).await;
                            }
                            if !filename.is_empty() {
                                let part = dir.join(format!("{filename}.flit.part"));
                                if part.exists() {
                                    let _ = tokio::fs::remove_file(&part).await;
                                }
                            }
                        });
                    }
                }
            }
            DownloadKind::Torrent => {
                let hash = rec.torrent_info_hash.clone();
                if active {
                    // If an add task is still in flight, mark it removed and let TorrentAdded clean up.
                    if let Some(rt) = self.runtime.get_mut(&id) {
                        if rt.active_task && hash.is_none() {
                            rt.removed = true;
                            rt.removed_delete_file = delete_file;
                            self.records.remove(&id);
                            return;
                        }
                    }
                }
                self.runtime.remove(&id);
                self.records.remove(&id);
                if let Some(hash) = hash {
                    self.spawn_torrent_delete(hash, delete_file);
                }
            }
        }
    }

    fn handle_download_failure(&mut self, id: Uuid, error: String) {
        let Some(rec_snapshot) = self.records.get(&id).cloned() else {
            return;
        };
        let q_running = self
            .queue_running
            .get(&rec_snapshot.queue_id)
            .copied()
            .unwrap_or(false);
        let limit = self.retry_limit_for_queue(rec_snapshot.queue_id);
        let now = Instant::now();
        {
            let Some(rec) = self.records.get_mut(&id) else {
                return;
            };
            let rt = self.runtime.entry(id).or_default();
            rt.active_task = false;
            rt.torrent_slot = false;
            rt.cancel = None;
            rt.speed_bps = 0;
            if q_running && !rt.manual_pause && rt.retry_count < limit {
                rt.retry_count += 1;
                rt.retry_at = Some(now + Duration::from_secs(RETRY_BACKOFF_SECS));
                rec.status = DownloadStatus::Queued;
                rec.error = Some(format!(
                    "Retry {} of {} in {}s: {}",
                    rt.retry_count, limit, RETRY_BACKOFF_SECS, error
                ));
                rec.finished_at = None;
            } else {
                rec.status = DownloadStatus::Failed;
                rec.error = Some(error);
                rec.finished_at = Some(now_unix());
                rt.retry_at = None;
                rt.manual_pause = false;
            }
        }
        self.persist(id);
        self.pump_queues();
        self.finalize_idle_queues();
        self.publish_snapshot();
    }

    // ---------------------------------------------------------------------
    // Torrents
    // ---------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn add_torrent_record(
        &mut self,
        input: TorrentInput,
        output_dir: Option<String>,
        queue_id: Option<i64>,
        selected_files: Option<Vec<usize>>,
        filename: Option<String>,
        start_now: bool,
        overwrite_existing: bool,
    ) -> bool {
        let default_queue_id = self
            .queues
            .iter()
            .find(|q| q.is_default)
            .map(|q| q.id)
            .unwrap_or(1);
        let qid = queue_id
            .filter(|id| self.queues.iter().any(|q| q.id == *id))
            .unwrap_or(default_queue_id);
        let save_dir = match output_dir {
            Some(raw) => {
                let dir = raw.trim().to_string();
                if dir.is_empty() {
                    self.set_notice("Choose a folder for this torrent.", true);
                    return false;
                }
                if !Path::new(&dir).is_absolute() {
                    self.set_notice(
                        "Torrent folder must be a full folder path (use Browse…).",
                        true,
                    );
                    return false;
                }
                dir
            }
            None => self
                .settings
                .resolved_torrent_dir()
                .to_string_lossy()
                .to_string(),
        };
        let selected_files = match selected_files {
            Some(list) if list.is_empty() => {
                self.set_notice("Select at least one torrent file to download.", true);
                return false;
            }
            Some(mut list) => {
                list.sort_unstable();
                list.dedup();
                Some(list)
            }
            None => None,
        };
        let stored_url = match input {
            TorrentInput::Url(url) => url,
            TorrentInput::Bytes(bytes) => {
                // Save the .torrent bytes so the torrent can be re-added after an app restart.
                let dir = paths::app_data_dir().join("torrents").join("inputs");
                if let Err(e) = std::fs::create_dir_all(&dir) {
                    self.set_notice(format!("Could not save torrent file: {e}"), true);
                    return false;
                }
                let path = dir.join(format!("{}.torrent", Uuid::new_v4().simple()));
                if let Err(e) = std::fs::write(&path, &bytes) {
                    self.set_notice(format!("Could not save torrent file: {e}"), true);
                    return false;
                }
                path.to_string_lossy().to_string()
            }
        };
        let filename = filename
            .and_then(|f| flit_http::sanitize_filename(&f))
            .filter(|f| !f.is_empty())
            .unwrap_or_else(|| "Torrent".to_string());
        let next_pos = self
            .records
            .values()
            .filter(|r| r.queue_id == qid)
            .map(|r| r.position)
            .max()
            .unwrap_or(0)
            + 1;
        let id = Uuid::new_v4();
        let rec = DownloadRecord {
            id,
            kind: DownloadKind::Torrent,
            url: stored_url,
            filename,
            save_dir,
            final_path: None,
            queue_id: qid,
            position: next_pos,
            status: DownloadStatus::Queued,
            auto_organize: false,
            conflict_resolution: if overwrite_existing {
                ConflictResolution::Overwrite
            } else {
                ConflictResolution::Ask
            },
            conflict_complete: false,
            size: None,
            downloaded: 0,
            error: None,
            resume: None,
            torrent_info_hash: None,
            torrent_selected_files: selected_files,
            connections: None,
            added_at: now_unix(),
            started_at: None,
            finished_at: None,
        };
        if let Err(e) = self.store.insert_download(&rec) {
            self.set_notice(format!("Could not save torrent: {e}"), true);
            return false;
        }
        self.records.insert(id, rec);
        self.runtime.insert(id, DownloadRuntime::default());
        if start_now {
            self.countdown = None;
            self.queue_running.insert(qid, true);
        }
        true
    }

    fn start_torrent_preview(&mut self, token: u64, input: TorrentInput, output_dir: String) {
        self.torrent_preview = Some(TorrentPreviewUi {
            token,
            loading: true,
            result: None,
        });
        let manager = self.torrent.clone();
        let events_tx = self.events_tx.clone();
        let output_dir = output_dir.trim().to_string();
        let output_dir = if output_dir.is_empty() {
            self.settings
                .resolved_torrent_dir()
                .to_string_lossy()
                .to_string()
        } else {
            output_dir
        };
        tokio::spawn(async move {
            let result = match manager {
                Some(manager) => manager
                    .preview(&input, Path::new(&output_dir), Duration::from_secs(90))
                    .await
                    .map_err(|e| e.to_string()),
                None => Err("Torrent engine is not available.".to_string()),
            };
            let _ = events_tx.send(ServiceEvent::TorrentPreviewDone { token, result });
        });
    }

    fn handle_torrent_added(&mut self, id: Uuid, result: Result<TorrentAdded, TorrentAddError>) {
        if let Some(rt) = self.runtime.get(&id) {
            if rt.removed {
                let delete_file = rt.removed_delete_file;
                self.runtime.remove(&id);
                if let Ok(added) = result {
                    let owned_elsewhere = self.records.values().any(|r| {
                        r.id != id
                            && r.torrent_info_hash.as_deref() == Some(added.info_hash.as_str())
                    });
                    // Never delete a torrent that was already managed (owned by another record or
                    // by a previous session) just because a duplicate add was removed mid-flight.
                    if !added.already_managed && !owned_elsewhere {
                        self.spawn_torrent_delete(added.info_hash, delete_file);
                    }
                }
                return;
            }
        }
        if let Some(rt) = self.runtime.get_mut(&id) {
            rt.active_task = false;
            rt.cancel = None;
            rt.speed_bps = 0;
            rt.torrent_slot = false;
        }
        match result {
            Err(TorrentAddError::Conflict(paths)) => {
                let message = format!(
                    "These files already exist in the destination folder:\n{}",
                    paths
                        .iter()
                        .take(8)
                        .map(|p| p.to_string_lossy().to_string())
                        .collect::<Vec<_>>()
                        .join("\n")
                );
                if let Some(rec) = self.records.get_mut(&id) {
                    rec.status = DownloadStatus::NeedsDecision;
                    rec.conflict_resolution = ConflictResolution::Ask;
                    rec.conflict_complete = false;
                    rec.error = Some(message);
                    rec.finished_at = None;
                }
                self.persist(id);
                self.set_notice(
                    "Some torrent files already exist. Choose Overwrite existing files or change the folder.",
                    false,
                );
            }
            Err(TorrentAddError::Other(e)) => {
                self.handle_download_failure(id, e);
            }
            Ok(added) => {
                // Duplicate torrent already represented by another record in the list.
                let duplicate_other = self.records.values().any(|r| {
                    r.id != id && r.torrent_info_hash.as_deref() == Some(added.info_hash.as_str())
                });
                if added.already_managed && duplicate_other {
                    if let Some(rec) = self.records.get_mut(&id) {
                        rec.status = DownloadStatus::Failed;
                        rec.error = Some("This torrent is already in Flit.".to_string());
                        rec.finished_at = Some(now_unix());
                    }
                    if let Some(rt) = self.runtime.get_mut(&id) {
                        rt.torrent_slot = false;
                        rt.retry_at = None;
                        rt.manual_pause = false;
                    }
                    self.persist(id);
                } else {
                    {
                        let Some(rec) = self.records.get_mut(&id) else {
                            return;
                        };
                        rec.torrent_info_hash = Some(added.info_hash.clone());
                        if let Some(name) = added.name.clone().filter(|n| !n.is_empty()) {
                            rec.filename = name;
                        } else if rec.filename.is_empty() {
                            rec.filename = "Torrent".to_string();
                        }
                        if added.snapshot.total_bytes > 0 {
                            rec.size = Some(added.snapshot.total_bytes);
                        }
                        rec.downloaded = added.snapshot.progress_bytes;
                    }
                    self.apply_torrent_snapshot(id, added.snapshot);
                }
            }
        }
        self.pump_queues();
        self.finalize_idle_queues();
        self.publish_snapshot();
    }

    fn restore_torrents_on_startup(&mut self) {
        let Some(manager) = self.torrent.clone() else {
            return;
        };
        let ids: Vec<Uuid> = self
            .records
            .values()
            .filter(|rec| {
                rec.kind == DownloadKind::Torrent
                    && rec.status != DownloadStatus::Failed
                    && rec
                        .torrent_info_hash
                        .as_deref()
                        .is_some_and(|hash| !hash.is_empty())
            })
            .map(|rec| rec.id)
            .collect();
        for id in ids {
            let Some(rec) = self.records.get(&id).cloned() else {
                continue;
            };
            let Some(hash) = rec.torrent_info_hash.clone() else {
                continue;
            };
            if manager.snapshot(&hash).is_ok() {
                continue;
            }
            if let Some(rt) = self.runtime.get_mut(&id) {
                rt.active_task = true;
                rt.manual_pause = true;
                rt.torrent_slot = false;
                rt.speed_bps = 0;
            }
            let events_tx = self.events_tx.clone();
            let manager = manager.clone();
            let url = rec.url.clone();
            let save_dir = PathBuf::from(&rec.save_dir);
            let selected = rec.torrent_selected_files.clone();
            tokio::spawn(async move {
                let result = run_torrent_restore_task(manager, url, save_dir, selected).await;
                let _ = events_tx.send(ServiceEvent::TorrentRestored { id, result });
            });
        }
    }

    fn handle_torrent_restored(&mut self, id: Uuid, result: Result<TorrentAdded, TorrentAddError>) {
        if let Some(rt) = self.runtime.get_mut(&id) {
            rt.active_task = false;
            rt.cancel = None;
            rt.manual_pause = false;
        }
        let record_exists = self.records.contains_key(&id);
        match result {
            Ok(added) => {
                if !record_exists {
                    if !added.already_managed {
                        self.spawn_torrent_delete(added.info_hash, false);
                    }
                    return;
                }
                let empty_selection = !added.snapshot.files.is_empty()
                    && added
                        .snapshot
                        .only_files
                        .as_ref()
                        .is_some_and(|files| files.is_empty());
                let completed = self
                    .records
                    .get(&id)
                    .map(|rec| rec.status == DownloadStatus::Completed)
                    .unwrap_or(false);
                if let Some(rt) = self.runtime.get_mut(&id) {
                    rt.paused_for_empty_selection = empty_selection && !completed;
                    rt.manual_pause = empty_selection && !completed;
                }
                self.apply_torrent_snapshot(id, added.snapshot);
                if completed {
                    if let Some(rec) = self.records.get_mut(&id) {
                        rec.status = DownloadStatus::Completed;
                    }
                } else if empty_selection {
                    if let Some(rec) = self.records.get_mut(&id) {
                        rec.status = DownloadStatus::Paused;
                        rec.error = None;
                        rec.finished_at = None;
                    }
                    if let Some(rt) = self.runtime.get_mut(&id) {
                        rt.manual_pause = true;
                        rt.torrent_slot = false;
                        rt.speed_bps = 0;
                    }
                }
                self.persist(id);
                self.finalize_idle_queues();
                self.publish_snapshot();
            }
            Err(e) => {
                if record_exists {
                    tracing::warn!("could not restore torrent {id}: {e:?}");
                }
                self.publish_snapshot();
            }
        }
    }

    fn monitor_torrents(&mut self) {
        let Some(manager) = self.torrent.clone() else {
            return;
        };
        let ids: Vec<Uuid> = self
            .records
            .values()
            .filter(|rec| {
                if rec.kind != DownloadKind::Torrent {
                    return false;
                }
                let Some(hash) = rec.torrent_info_hash.as_deref() else {
                    return false;
                };
                if hash.is_empty() || rec.status == DownloadStatus::Failed {
                    return false;
                }
                let seeding = self
                    .runtime
                    .get(&rec.id)
                    .map(|r| r.seeding_active)
                    .unwrap_or(false);
                if rec.status == DownloadStatus::Completed && !seeding {
                    return false;
                }
                if let Some(rt) = self.runtime.get(&rec.id) {
                    if rt.removed || (rt.active_task && rt.torrent_snapshot.is_none()) {
                        return false;
                    }
                }
                true
            })
            .map(|rec| rec.id)
            .collect();

        for id in ids {
            let Some(hash) = self
                .records
                .get(&id)
                .and_then(|r| r.torrent_info_hash.clone())
            else {
                continue;
            };
            match manager.snapshot(&hash) {
                Ok(snapshot) => self.apply_torrent_snapshot(id, snapshot),
                Err(flit_torrent::TorrentError::NotFound(_)) => {}
                Err(e) => {
                    tracing::warn!("torrent snapshot failed: {e}");
                }
            }
        }
    }

    fn apply_torrent_snapshot(&mut self, id: Uuid, snapshot: TorrentSnapshot) {
        let seed_after = self.settings.seed_after_complete;
        let ratio_limit = self.settings.seed_ratio_limit;
        let time_limit_minutes = self.settings.seed_time_limit_minutes;
        let mut pause_hash: Option<String> = None;
        let mut failure: Option<String> = None;
        let mut completed_now = false;
        let mut state_changed = false;

        {
            let Some(rec) = self.records.get_mut(&id) else {
                return;
            };
            let rt = self.runtime.entry(id).or_default();
            rt.torrent_snapshot = Some(snapshot.clone());
            rt.speed_bps = if snapshot.paused || snapshot.finished {
                0
            } else {
                snapshot.download_speed_bps
            };
            if snapshot.total_bytes > 0 {
                rec.size = Some(snapshot.total_bytes);
            }
            if let Some(name) = snapshot.name.clone().filter(|n| !n.is_empty()) {
                rec.filename = name;
            }
            let output_root = if snapshot.output_folder.trim().is_empty() {
                PathBuf::from(&rec.save_dir)
            } else {
                PathBuf::from(&snapshot.output_folder)
            };
            if snapshot.files.len() == 1 {
                let path = output_root.join(&snapshot.files[0].name);
                rec.final_path = Some(path.to_string_lossy().to_string());
            } else if snapshot.files.len() > 1 {
                rec.final_path = None;
            }
            let no_files_selected = !snapshot.files.is_empty()
                && snapshot
                    .only_files
                    .as_ref()
                    .is_some_and(|files| files.is_empty());
            if no_files_selected && rec.status != DownloadStatus::Completed {
                rec.status = DownloadStatus::Paused;
                rec.error = None;
                rec.finished_at = None;
                rt.torrent_slot = false;
                rt.seeding_active = false;
                rt.seeding_started = None;
                rt.manual_pause = true;
                rt.speed_bps = 0;
                state_changed = true;
            } else if rec.status == DownloadStatus::Completed {
                if rt.seeding_active {
                    rec.downloaded = snapshot.progress_bytes;
                    let time_hit = time_limit_minutes > 0
                        && rt
                            .seeding_started
                            .map(|t| {
                                t.elapsed()
                                    >= Duration::from_secs(u64::from(time_limit_minutes) * 60)
                            })
                            .unwrap_or(false);
                    let ratio_hit = ratio_limit > 0.0 && snapshot.ratio() >= ratio_limit;
                    if !seed_after || time_hit || ratio_hit || snapshot.paused {
                        rt.seeding_active = false;
                        rt.seeding_started = None;
                        rt.torrent_slot = false;
                        if !snapshot.paused {
                            pause_hash = rec.torrent_info_hash.clone();
                        }
                    }
                }
            } else if snapshot.state == "error"
                || (snapshot.error.is_some() && snapshot.state == "error")
            {
                rt.torrent_slot = false;
                rt.seeding_active = false;
                rt.seeding_started = None;
                failure = Some(
                    snapshot
                        .error
                        .clone()
                        .unwrap_or_else(|| "Torrent engine reported an error".to_string()),
                );
            } else if snapshot.finished {
                if rec.status != DownloadStatus::Completed {
                    rec.status = DownloadStatus::Completed;
                    rec.downloaded = if snapshot.total_bytes > 0 {
                        snapshot.total_bytes
                    } else {
                        snapshot.progress_bytes
                    };
                    rec.error = None;
                    rec.finished_at = Some(now_unix());
                    rt.torrent_slot = false;
                    rt.retry_at = None;
                    rt.retry_count = 0;
                    rt.speed_bps = 0;
                    rt.manual_pause = false;
                    if seed_after {
                        rt.seeding_active = true;
                        rt.seeding_started = Some(Instant::now());
                    } else {
                        rt.seeding_active = false;
                        rt.seeding_started = None;
                        pause_hash = rec.torrent_info_hash.clone();
                    }
                    completed_now = true;
                    state_changed = true;
                }
            } else if snapshot.paused {
                if rec.status != DownloadStatus::Paused {
                    rec.status = DownloadStatus::Paused;
                    rec.error = None;
                    rec.finished_at = None;
                    rt.torrent_slot = false;
                    rt.seeding_active = false;
                    rt.speed_bps = 0;
                    state_changed = true;
                }
                rec.downloaded = snapshot.progress_bytes;
            } else {
                // Live or initializing.
                if rec.status != DownloadStatus::Downloading
                    && rec.status != DownloadStatus::Completed
                {
                    rec.status = DownloadStatus::Downloading;
                    rec.error = None;
                    rec.finished_at = None;
                    if rec.started_at.is_none() {
                        rec.started_at = Some(now_unix());
                    }
                    rt.retry_at = None;
                    rt.retry_count = 0;
                    state_changed = true;
                }
                if !rt.manual_pause {
                    rt.torrent_slot = true;
                    rt.speed_bps = snapshot.download_speed_bps;
                } else {
                    rt.torrent_slot = false;
                }
                rec.downloaded = snapshot.progress_bytes;
                if rec.error.is_some() && rec.status == DownloadStatus::Downloading {
                    rec.error = None;
                }
            }
        }

        if let Some(hash) = pause_hash {
            self.spawn_torrent_pause(hash);
        }
        if let Some(error) = failure {
            self.handle_download_failure(id, error);
            return;
        }
        // Persist state/progress updates. This is at most once per second per torrent.
        if self.records.contains_key(&id) {
            self.persist(id);
        }
        let _ = completed_now;
        let _ = state_changed;
    }

    fn set_torrent_file_enabled(&mut self, id: Uuid, file_index: usize, enabled: bool) {
        let Some(rec) = self.records.get(&id) else {
            return;
        };
        let Some(hash) = rec.torrent_info_hash.clone() else {
            self.set_notice(
                "Wait for the torrent metadata before changing its files.",
                true,
            );
            return;
        };
        let Some(manager) = self.torrent.clone() else {
            self.set_notice("Torrent engine unavailable.", true);
            return;
        };
        if let Some(rt) = self.runtime.get_mut(&id) {
            if rt.file_selection_updating {
                return;
            }
            rt.file_selection_updating = true;
        }
        let events_tx = self.events_tx.clone();
        tokio::spawn(async move {
            let result = manager
                .set_file_enabled(&hash, file_index, enabled)
                .await
                .map_err(|e| e.to_string());
            let _ = events_tx.send(ServiceEvent::TorrentFileSelection { id, result });
        });
    }

    fn handle_torrent_file_selection(&mut self, id: Uuid, result: Result<TorrentSnapshot, String>) {
        if let Some(rt) = self.runtime.get_mut(&id) {
            rt.file_selection_updating = false;
        }
        let record_exists = self.records.contains_key(&id);
        if !record_exists {
            return;
        }
        let snapshot = match result {
            Ok(snapshot) => snapshot,
            Err(e) => {
                self.set_notice(format!("Could not update torrent files: {e}"), true);
                self.publish_snapshot();
                return;
            }
        };
        let file_count = snapshot.files.len();
        let normalized = match &snapshot.only_files {
            None => None,
            Some(list) if file_count > 0 && list.len() == file_count => None,
            Some(list) => Some(list.clone()),
        };
        if let Some(rec) = self.records.get_mut(&id) {
            rec.torrent_selected_files = normalized;
        }
        let selected_count = match &snapshot.only_files {
            None => file_count,
            Some(list) => list.len(),
        };
        let empty = file_count > 0 && selected_count == 0;
        let was_active = self
            .records
            .get(&id)
            .map(|rec| {
                matches!(
                    rec.status,
                    DownloadStatus::Downloading | DownloadStatus::Probing | DownloadStatus::Queued
                )
            })
            .unwrap_or(false);
        let was_completed = self
            .records
            .get(&id)
            .map(|rec| rec.status == DownloadStatus::Completed)
            .unwrap_or(false);
        let completed_needs_restart =
            was_completed && !snapshot.finished && !empty && file_count > 0;
        if completed_needs_restart {
            if let Some(rec) = self.records.get_mut(&id) {
                rec.status = DownloadStatus::Paused;
                rec.finished_at = None;
                rec.error = None;
            }
            if let Some(rt) = self.runtime.get_mut(&id) {
                rt.seeding_active = false;
                rt.seeding_started = None;
                rt.torrent_slot = false;
                rt.manual_pause = false;
            }
        }
        let was_auto_paused = self
            .runtime
            .get(&id)
            .map(|rt| rt.paused_for_empty_selection)
            .unwrap_or(false);
        self.apply_torrent_snapshot(id, snapshot);
        if empty {
            if was_active {
                if let Some(rt) = self.runtime.get_mut(&id) {
                    rt.paused_for_empty_selection = true;
                    rt.manual_pause = true;
                    rt.torrent_slot = false;
                    rt.speed_bps = 0;
                }
                if let Some(rec) = self.records.get_mut(&id) {
                    rec.status = DownloadStatus::Paused;
                    rec.finished_at = None;
                    rec.error = None;
                }
                if let Some(hash) = self
                    .records
                    .get(&id)
                    .and_then(|rec| rec.torrent_info_hash.clone())
                {
                    self.spawn_torrent_pause(hash);
                }
                self.persist(id);
            }
        } else if completed_needs_restart || was_auto_paused {
            let can_resume = self
                .runtime
                .get(&id)
                .map(|rt| !rt.folder_move_pending)
                .unwrap_or(true)
                && self
                    .records
                    .get(&id)
                    .map(|rec| rec.status != DownloadStatus::Completed)
                    .unwrap_or(false);
            if can_resume {
                let queue_id = self.records.get(&id).map(|rec| rec.queue_id);
                let queue_running = queue_id
                    .and_then(|qid| self.queue_running.get(&qid).copied())
                    .unwrap_or(false);
                if was_auto_paused {
                    if let Some(rt) = self.runtime.get_mut(&id) {
                        rt.paused_for_empty_selection = false;
                    }
                }
                if queue_running {
                    self.resume_download(id);
                } else {
                    if let Some(rt) = self.runtime.get_mut(&id) {
                        rt.manual_pause = false;
                        rt.torrent_slot = false;
                        rt.speed_bps = 0;
                    }
                    if let Some(rec) = self.records.get_mut(&id) {
                        rec.status = DownloadStatus::Paused;
                        rec.error = None;
                        rec.finished_at = None;
                    }
                    self.persist(id);
                }
            }
        }
        self.pump_queues();
        self.finalize_idle_queues();
        self.persist(id);
        self.publish_snapshot();
    }

    fn spawn_torrent_pause(&self, hash: String) {
        let Some(manager) = self.torrent.clone() else {
            return;
        };
        tokio::spawn(async move {
            if let Err(e) = manager.pause(&hash).await {
                tracing::warn!("could not pause torrent {hash}: {e}");
            }
        });
    }

    fn spawn_torrent_delete(&self, hash: String, delete_files: bool) {
        let Some(manager) = self.torrent.clone() else {
            return;
        };
        tokio::spawn(async move {
            if let Err(e) = manager.delete(&hash, delete_files).await {
                tracing::warn!("could not delete torrent {hash}: {e}");
            }
        });
    }

    // ---------------------------------------------------------------------
    // Queues and schedules
    // ---------------------------------------------------------------------

    fn start_queue_internal(&mut self, queue_id: i64) {
        if !self.queues.iter().any(|q| q.id == queue_id) {
            return;
        }
        if self.countdown.is_some() {
            self.countdown = None;
            self.set_notice(
                "Pending power action canceled because a queue started.",
                false,
            );
        }
        self.queue_running.insert(queue_id, true);
        // Requeue items that were paused by a previous queue stop (but not individually paused ones).
        let ids: Vec<Uuid> = self
            .records
            .iter()
            .filter_map(|(id, rec)| {
                if rec.queue_id == queue_id && rec.status == DownloadStatus::Paused {
                    if rec.kind == DownloadKind::Torrent
                        && rec
                            .torrent_selected_files
                            .as_ref()
                            .is_some_and(|files| files.is_empty())
                    {
                        return None;
                    }
                    let manual = self
                        .runtime
                        .get(id)
                        .map(|r| r.manual_pause)
                        .unwrap_or(false);
                    if manual {
                        None
                    } else {
                        Some(*id)
                    }
                } else {
                    None
                }
            })
            .collect();
        for id in ids {
            let mut changed = false;
            if let Some(rec) = self.records.get_mut(&id) {
                rec.status = DownloadStatus::Queued;
                rec.error = None;
                rec.finished_at = None;
                changed = true;
            }
            if let Some(rt) = self.runtime.get_mut(&id) {
                rt.retry_at = None;
            }
            if changed {
                self.persist(id);
            }
        }
    }

    fn stop_queue_internal(&mut self, queue_id: i64) {
        self.queue_running.insert(queue_id, false);
        self.scheduled_run_queues.remove(&queue_id);
        if self
            .countdown
            .as_ref()
            .map(|c| c.queue_id == queue_id)
            .unwrap_or(false)
        {
            self.countdown = None;
        }
        let ids: Vec<Uuid> = self
            .records
            .iter()
            .filter_map(|(id, rec)| {
                if rec.queue_id == queue_id {
                    Some(*id)
                } else {
                    None
                }
            })
            .collect();
        let mut tokens_to_cancel = Vec::new();
        let mut pause_torrents = Vec::new();
        for id in ids {
            let Some(rec_snapshot) = self.records.get(&id).cloned() else {
                continue;
            };
            match rec_snapshot.kind {
                DownloadKind::Http => {
                    let mut changed = false;
                    if let Some(rt) = self.runtime.get_mut(&id) {
                        rt.manual_pause = false;
                        if rt.retry_at.take().is_some()
                            && rec_snapshot.status == DownloadStatus::Queued
                        {
                            if let Some(rec) = self.records.get_mut(&id) {
                                rec.error = None;
                                changed = true;
                            }
                        }
                        if rt.active_task {
                            if let Some(token) = rt.cancel.take() {
                                tokens_to_cancel.push(token);
                            }
                        }
                    }
                    if changed {
                        self.persist(id);
                    }
                }
                DownloadKind::Torrent => {
                    if rec_snapshot.status == DownloadStatus::Completed
                        && !self
                            .runtime
                            .get(&id)
                            .map(|r| r.seeding_active)
                            .unwrap_or(false)
                    {
                        continue;
                    }
                    if rec_snapshot.status == DownloadStatus::Failed {
                        continue;
                    }
                    let mut changed = false;
                    let was_active = self
                        .runtime
                        .get(&id)
                        .map(|r| r.active_task || r.torrent_slot)
                        .unwrap_or(false);
                    if let Some(rt) = self.runtime.get_mut(&id) {
                        rt.manual_pause = false;
                        rt.paused_for_empty_selection = false;
                        rt.torrent_slot = false;
                        rt.retry_at = None;
                        rt.speed_bps = 0;
                    }
                    if let Some(rec) = self.records.get_mut(&id) {
                        if rec.status == DownloadStatus::Queued
                            || rec.status == DownloadStatus::Downloading
                            || rec.status == DownloadStatus::Paused
                        {
                            rec.status = DownloadStatus::Paused;
                            rec.error = None;
                            rec.finished_at = None;
                            changed = true;
                        }
                    }
                    if changed {
                        self.persist(id);
                    }
                    if was_active || rec_snapshot.status == DownloadStatus::Downloading {
                        if let Some(hash) = rec_snapshot.torrent_info_hash.clone() {
                            pause_torrents.push(hash);
                        }
                    }
                }
            }
        }
        for token in tokens_to_cancel {
            token.cancel();
        }
        for hash in pause_torrents {
            self.spawn_torrent_pause(hash);
        }
    }

    fn finalize_idle_queues(&mut self) {
        let mut queue_ids: Vec<i64> = self
            .queue_running
            .iter()
            .filter_map(|(id, running)| if *running { Some(*id) } else { None })
            .collect();
        for id in self.scheduled_run_queues.keys() {
            if !queue_ids.contains(id) {
                queue_ids.push(*id);
            }
        }
        for queue_id in queue_ids {
            if self.active_slot_count(queue_id) > 0
                || self.queue_has_queued(queue_id)
                || (self.queue_running.get(&queue_id).copied().unwrap_or(false)
                    && self.queue_has_needs_decision(queue_id))
            {
                continue;
            }
            if self.queue_running.get(&queue_id).copied().unwrap_or(false) {
                self.queue_running.insert(queue_id, false);
            }
            if let Some(schedule_id) = self.scheduled_run_queues.remove(&queue_id) {
                if self.queue_has_paused(queue_id) {
                    self.set_notice(
                        format!(
                            "Scheduled action for “{}” was skipped because some items are paused or need a decision.",
                            self.queue_name(queue_id)
                        ),
                        false,
                    );
                } else {
                    self.trigger_after_finish(queue_id, schedule_id);
                }
            }
        }
    }

    fn trigger_after_finish(&mut self, queue_id: i64, schedule_id: i64) {
        let Some(schedule) = self.schedules.iter().find(|s| s.id == schedule_id).cloned() else {
            return;
        };
        let action = schedule.after_finish;
        if action == AfterFinish::None {
            self.set_notice(
                format!("Queue “{}” finished.", self.queue_name(queue_id)),
                false,
            );
            return;
        }
        let any_failed = self
            .records
            .values()
            .any(|r| r.queue_id == queue_id && r.status == DownloadStatus::Failed);
        if any_failed {
            self.set_notice(
                format!(
                    "Queue “{}” finished with failed items. Scheduled {} was skipped to keep your PC on.",
                    self.queue_name(queue_id),
                    action.label().to_lowercase()
                ),
                true,
            );
            return;
        }
        self.countdown = ActionCountdown::new(queue_id, action);
    }

    fn execute_after_finish(&mut self, queue_id: i64, action: AfterFinish) {
        match action {
            AfterFinish::None => {}
            AfterFinish::ExitApp => {
                self.exit_requested = true;
                self.set_notice("Exiting Flit as scheduled.", false);
            }
            AfterFinish::Sleep => {
                let power = flit_platform::WindowsPower;
                match power.sleep() {
                    Ok(()) => self.set_notice("Sleep requested as scheduled.", false),
                    Err(e) => self.set_notice(
                        format!(
                            "Scheduled sleep for “{}” failed: {e}",
                            self.queue_name(queue_id)
                        ),
                        true,
                    ),
                }
            }
            AfterFinish::Shutdown => {
                let power = flit_platform::WindowsPower;
                match power.shutdown() {
                    Ok(()) => self.set_notice("Shutdown requested as scheduled.", false),
                    Err(e) => self.set_notice(
                        format!(
                            "Scheduled shutdown for “{}” failed: {e}",
                            self.queue_name(queue_id)
                        ),
                        true,
                    ),
                }
            }
        }
    }

    fn move_queue_item(&mut self, id: Uuid, direction: i32) {
        let Some(rec) = self.records.get(&id) else {
            return;
        };
        let queue_id = rec.queue_id;
        let mut items: Vec<(i64, i64, Uuid)> = self
            .records
            .values()
            .filter(|r| r.queue_id == queue_id)
            .map(|r| (r.position, r.added_at, r.id))
            .collect();
        items.sort_by_key(|(position, added, _)| (*position, *added));
        let Some(index) = items.iter().position(|(_, _, item_id)| *item_id == id) else {
            return;
        };
        let target = index as i32 + direction.signum();
        if target < 0 || target as usize >= items.len() {
            return;
        }
        let target = target as usize;
        let (pos_a, pos_b) = (items[index].0, items[target].0);
        if let Some(a) = self.records.get_mut(&id) {
            a.position = pos_b;
        }
        let other_id = items[target].2;
        if let Some(b) = self.records.get_mut(&other_id) {
            b.position = pos_a;
        }
        self.persist(id);
        self.persist(other_id);
    }

    fn save_schedule(&mut self, id: Option<i64>, draft: ScheduleDraft) {
        if !self.queues.iter().any(|q| q.id == draft.queue_id) {
            self.set_notice("Choose a valid queue for the schedule.", true);
            return;
        }
        let record = ScheduleRecord {
            id: id.unwrap_or(0),
            queue_id: draft.queue_id,
            enabled: draft.enabled,
            start: draft.start,
            stop_time: draft.stop_time,
            retries: draft.retries,
            after_finish: draft.after_finish,
        };
        if let Err(message) = validate_schedule(&record, Local::now().naive_local()) {
            self.set_notice(message, true);
            return;
        }
        match id {
            Some(existing_id) => {
                let mut updated = record;
                updated.id = existing_id;
                match self.store.update_schedule(&updated) {
                    Ok(()) => {
                        self.stop_queues_for_schedule(existing_id);
                        self.schedule_engine.forget(existing_id);
                        self.reload_schedules();
                        self.set_notice(
                            "Schedule saved. It applies while Flit is running in the tray.",
                            false,
                        );
                    }
                    Err(e) => self.set_notice(format!("Could not save schedule: {e}"), true),
                }
            }
            None => match self.store.insert_schedule(&record) {
                Ok(new_id) => {
                    self.schedule_engine.forget(new_id);
                    self.reload_schedules();
                    self.set_notice(
                        "Schedule created. It applies while Flit is running in the tray.",
                        false,
                    );
                }
                Err(e) => self.set_notice(format!("Could not save schedule: {e}"), true),
            },
        }
    }

    fn stop_queues_for_schedule(&mut self, schedule_id: i64) {
        let queue_ids: Vec<i64> = self
            .scheduled_run_queues
            .iter()
            .filter_map(|(queue_id, mapped)| (*mapped == schedule_id).then_some(*queue_id))
            .collect();
        for queue_id in queue_ids {
            self.scheduled_run_queues.remove(&queue_id);
            if self.queue_running.get(&queue_id).copied().unwrap_or(false) {
                self.stop_queue_internal(queue_id);
            }
        }
    }

    fn reload_schedules(&mut self) {
        match self.store.list_schedules() {
            Ok(schedules) => self.schedules = schedules,
            Err(e) => self.set_notice(format!("Could not load schedules: {e}"), true),
        }
    }

    fn delete_queue(&mut self, queue_id: i64) {
        let Some(queue) = self.queues.iter().find(|q| q.id == queue_id).cloned() else {
            return;
        };
        if queue.is_default {
            self.set_notice("The default queue cannot be deleted.", true);
            return;
        }
        let default_id = match self.store.default_queue() {
            Ok(q) => q.id,
            Err(e) => {
                self.set_notice(format!("Could not find default queue: {e}"), true);
                return;
            }
        };
        self.stop_queue_internal(queue_id);
        match self.store.delete_queue(queue_id) {
            Ok(()) => {
                for rec in self.records.values_mut() {
                    if rec.queue_id == queue_id {
                        rec.queue_id = default_id;
                    }
                }
                let ids: Vec<Uuid> = self.records.keys().copied().collect();
                for id in ids {
                    self.persist(id);
                }
                self.queue_running.remove(&queue_id);
                self.scheduled_run_queues.remove(&queue_id);
                if self
                    .countdown
                    .as_ref()
                    .map(|c| c.queue_id == queue_id)
                    .unwrap_or(false)
                {
                    self.countdown = None;
                }
                self.queues = self
                    .store
                    .list_queues()
                    .unwrap_or_else(|_| self.queues.clone());
                self.reload_schedules();
                if let Some(schedule) = self.schedules.iter().find(|s| s.queue_id == queue_id) {
                    self.schedule_engine.forget(schedule.id);
                }
                self.set_notice(
                    format!(
                        "Queue “{}” deleted; its items moved to the default queue.",
                        queue.name
                    ),
                    false,
                );
            }
            Err(e) => self.set_notice(format!("Could not delete queue: {e}"), true),
        }
    }

    fn move_to_queue(&mut self, id: Uuid, queue_id: i64) {
        if !self.queues.iter().any(|q| q.id == queue_id) {
            return;
        }
        let Some(rec_snapshot) = self.records.get(&id).cloned() else {
            return;
        };
        if rec_snapshot.queue_id == queue_id {
            return;
        }
        let rt_active = self
            .runtime
            .get(&id)
            .map(|r| r.active_task || r.torrent_slot)
            .unwrap_or(false);
        let next_pos = self
            .records
            .values()
            .filter(|r| r.queue_id == queue_id)
            .map(|r| r.position)
            .max()
            .unwrap_or(0)
            + 1;
        if let Some(rec) = self.records.get_mut(&id) {
            rec.queue_id = queue_id;
            rec.position = next_pos;
            if rec.status == DownloadStatus::Queued {
                rec.error = None;
            }
        }
        let empty_selection = rec_snapshot.kind == DownloadKind::Torrent
            && rec_snapshot
                .torrent_selected_files
                .as_ref()
                .is_some_and(|files| files.is_empty());
        if !rt_active {
            if let Some(rt) = self.runtime.get_mut(&id) {
                rt.paused_for_empty_selection = false;
                rt.manual_pause = empty_selection;
                rt.retry_at = None;
            }
            if !empty_selection {
                if let Some(rec) = self.records.get_mut(&id) {
                    if rec.status == DownloadStatus::Paused {
                        rec.status = DownloadStatus::Queued;
                        rec.finished_at = None;
                    }
                }
            }
        }
        self.persist(id);
        // A running target queue picks the item up via pump; leave the source queue as is.
        let _ = rec_snapshot;
    }

    fn save_settings(&mut self, mut new_settings: Settings) -> bool {
        let old = self.settings.clone();
        new_settings.default_save_dir = new_settings.default_save_dir.trim().to_string();
        if new_settings.default_save_dir.is_empty() {
            new_settings.default_save_dir = old.default_save_dir.clone();
        }
        new_settings.default_connections = new_settings.default_connections.clamp(1, 32);
        new_settings.max_concurrent = new_settings.max_concurrent.clamp(1, 64);
        if !new_settings.seed_ratio_limit.is_finite() || new_settings.seed_ratio_limit < 0.0 {
            new_settings.seed_ratio_limit = old.seed_ratio_limit;
        }
        if new_settings.start_with_windows != old.start_with_windows {
            let exe = std::env::current_exe().unwrap_or_default();
            if let Err(e) =
                flit_platform::set_start_with_windows(new_settings.start_with_windows, &exe)
            {
                new_settings.start_with_windows = old.start_with_windows;
                self.set_notice(
                    format!("Could not update Windows startup setting: {e}"),
                    true,
                );
            }
        }
        self.global_limiter
            .set_rate(new_settings.global_download_limit_bps);
        self.settings = new_settings;
        if let Err(e) = self.settings.save(&paths::config_path()) {
            self.set_notice(format!("Could not save settings: {e}"), true);
            return false;
        }
        self.settings_save_ack = self.settings_save_ack.wrapping_add(1);
        if let Err(e) = ensure_settings_folders(&self.settings) {
            self.set_notice(
                format!("Settings saved, but a download folder could not be created: {e}"),
                true,
            );
            return true;
        }
        if self.status_notice.is_none()
            || self
                .status_notice
                .as_ref()
                .map(|n| !n.is_error)
                .unwrap_or(true)
        {
            self.set_notice("Settings saved.", false);
        }
        true
    }

    fn handle_ipc(&mut self, request: IpcRequest) -> IpcResponse {
        match request {
            IpcRequest::Ping => IpcResponse::accepted(),
            IpcRequest::CaptureDownload(capture) => self.handle_browser_capture(capture),
            IpcRequest::CollectLinks(collected) => {
                self.handle_collected_links(collected);
                IpcResponse::accepted()
            }
            IpcRequest::OpenInApp { target, request_id } => {
                let request_id = request_id.filter(|id| !id.trim().is_empty());
                if let Some(id) = &request_id {
                    if self.recent_ipc_requests.iter().any(|seen| seen == id) {
                        return IpcResponse::accepted();
                    }
                }
                if let Some(target) = target {
                    self.open_target(&target, true);
                    self.pump_queues();
                    self.finalize_idle_queues();
                    self.publish_snapshot();
                } else {
                    self.focus_request_id = self.focus_request_id.wrapping_add(1);
                    self.publish_snapshot();
                }
                if let Some(id) = request_id {
                    self.remember_ipc_request(id);
                }
                IpcResponse::accepted()
            }
            IpcRequest::Shutdown => {
                self.exit_requested = true;
                self.publish_snapshot();
                IpcResponse::accepted()
            }
        }
    }

    fn remember_ipc_request(&mut self, request_id: String) {
        const MAX_RECENT_IPC_REQUESTS: usize = 128;
        if self
            .recent_ipc_requests
            .iter()
            .any(|seen| seen == &request_id)
        {
            return;
        }
        self.recent_ipc_requests.push_back(request_id);
        while self.recent_ipc_requests.len() > MAX_RECENT_IPC_REQUESTS {
            self.recent_ipc_requests.pop_front();
        }
    }

    fn handle_browser_capture(&mut self, capture: BrowserCapture) -> IpcResponse {
        let request_id = capture
            .request_id
            .clone()
            .filter(|id| !id.trim().is_empty());
        if let Some(id) = &request_id {
            if self.recent_ipc_requests.iter().any(|seen| seen == id) {
                return IpcResponse::accepted();
            }
        }
        let url = capture.url.trim().to_string();
        let lower = url.to_ascii_lowercase();
        let is_magnet = lower.starts_with("magnet:");
        if !(lower.starts_with("http://") || lower.starts_with("https://") || is_magnet) {
            return IpcResponse::rejected("unsupported_url");
        }
        if url.len() > 64 * 1024 {
            return IpcResponse::rejected("url_too_long");
        }
        let mut headers = Vec::new();
        if !is_magnet {
            if let Some(cookie) = capture.cookies.filter(|c| !c.trim().is_empty()) {
                headers.push(("Cookie".to_string(), cookie));
            }
            if let Some(referrer) = capture.referrer.filter(|r| !r.trim().is_empty()) {
                headers.push(("Referer".to_string(), referrer));
            }
            if let Some(user_agent) = capture.user_agent.filter(|u| !u.trim().is_empty()) {
                headers.push(("User-Agent".to_string(), user_agent));
            }
        }
        let organize = self.settings.auto_organize;
        let added = self.add_urls_internal(
            vec![AddUrlItem {
                url,
                filename: capture.filename,
                headers,
                dest_dir: None,
            }],
            None,
            None,
            true,
            organize,
        );
        if added > 0 {
            if let Some(id) = request_id {
                self.remember_ipc_request(id);
            }
            self.pump_queues();
            self.finalize_idle_queues();
            self.publish_snapshot();
            IpcResponse::accepted()
        } else {
            IpcResponse::rejected("could_not_add")
        }
    }

    fn handle_collected_links(&mut self, collected: BrowserCollectedLinks) {
        let mut headers = Vec::new();
        if let Some(cookie) = collected.cookies.filter(|c| !c.trim().is_empty()) {
            headers.push(("Cookie".to_string(), cookie));
        }
        let referer = collected
            .referrer
            .clone()
            .filter(|r| !r.trim().is_empty())
            .unwrap_or_else(|| collected.page_url.clone());
        if !referer.trim().is_empty() {
            headers.push(("Referer".to_string(), referer));
        }
        let id = self.next_collection_id;
        self.next_collection_id = self.next_collection_id.wrapping_add(1);
        self.pending_collection = Some(PendingCollection {
            id,
            page_url: collected.page_url,
            page_title: collected.page_title,
            links: collected.links,
            headers,
        });
        self.publish_snapshot();
    }
}

/// Move a partial file to a new folder without ever overwriting an existing destination.
///
/// Same-volume moves use `rename` after an immediate collision check. Cross-volume moves fall
/// back to a `create_new` destination copy (so a file that appears concurrently is never
/// clobbered), sync the new file, then remove the old one. On any failure the old part file is
/// left untouched and a partial copy at the destination is cleaned up.
fn move_part_file_create_new(old_part: &Path, new_part: &Path) -> Result<(), String> {
    if new_part.exists() {
        return Err(format!(
            "A file named {} already exists in the new folder.",
            new_part.display()
        ));
    }
    match rename_no_replace(old_part, new_part) {
        Ok(()) => Ok(()),
        Err(rename_error) => {
            if new_part.exists() || rename_error.kind() == std::io::ErrorKind::AlreadyExists {
                return Err(format!(
                    "A file named {} already exists in the new folder.",
                    new_part.display()
                ));
            }
            let mut source = std::fs::File::open(old_part).map_err(|e| {
                format!(
                    "Could not reopen the partial file for copying (move failed: {rename_error}): {e}"
                )
            })?;
            let mut destination = match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(new_part)
            {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Err(format!(
                        "A file named {} already exists in the new folder.",
                        new_part.display()
                    ));
                }
                Err(e) => {
                    return Err(format!("Could not create the destination part file: {e}"));
                }
            };
            let copy_result =
                std::io::copy(&mut source, &mut destination).and_then(|_| destination.sync_all());
            if let Err(e) = copy_result {
                drop(destination);
                drop(source);
                let _ = std::fs::remove_file(new_part);
                return Err(format!(
                    "Could not copy the partial file to the new folder: {e}"
                ));
            }
            drop(destination);
            drop(source);
            if let Err(e) = std::fs::remove_file(old_part) {
                let _ = std::fs::remove_file(new_part);
                return Err(format!(
                    "Could not remove the old partial file after copying: {e}"
                ));
            }
            Ok(())
        }
    }
}

/// Create the downloads root, `Torrents`, and enabled category folders when auto-organize is on.
pub fn ensure_settings_folders(settings: &Settings) -> Result<(), String> {
    for dir in folders_to_create(settings) {
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    Ok(())
}

fn apply_checkpoint(
    rec: &mut DownloadRecord,
    checkpoint: &CheckpointData,
    probe: Option<ProbeInfo>,
) {
    if let Some(probe) = &probe {
        if !probe.filename.is_empty() {
            rec.filename = probe.filename.clone();
        }
    }
    if checkpoint.resumable && !checkpoint.segments.is_empty() {
        let probe = probe
            .or_else(|| rec.resume.as_ref().map(|r| r.probe.clone()))
            .unwrap_or_default();
        rec.resume = Some(HttpResume {
            probe,
            segments: checkpoint.segments.clone(),
        });
    } else if !checkpoint.resumable {
        rec.resume = None;
    } else if let Some(existing) = rec.resume.as_mut() {
        existing.segments = checkpoint.segments.clone();
    }
    rec.downloaded = checkpoint.downloaded;
    if checkpoint.total.is_some() {
        rec.size = checkpoint.total;
    }
}

fn segments_progress(checkpoint: &CheckpointData) -> Vec<SegmentProgress> {
    checkpoint
        .segments
        .iter()
        .map(|seg| SegmentProgress {
            start: seg.start,
            end: seg.end,
            position: seg.durable,
        })
        .collect()
}

#[derive(Debug)]
enum TorrentAddError {
    Conflict(Vec<PathBuf>),
    Other(String),
}

impl From<String> for TorrentAddError {
    fn from(value: String) -> Self {
        Self::Other(value)
    }
}

async fn torrent_input_from_url(url: &str) -> Result<TorrentInput, TorrentAddError> {
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("magnet:")
        || lower.starts_with("http://")
        || lower.starts_with("https://")
        || (url.len() == 40 && url.chars().all(|c| c.is_ascii_hexdigit()))
    {
        Ok(TorrentInput::Url(url.to_string()))
    } else {
        let path = PathBuf::from(url);
        match tokio::fs::read(&path).await {
            Ok(bytes) => Ok(TorrentInput::Bytes(bytes)),
            Err(e) => Err(TorrentAddError::Other(format!(
                "Could not read torrent file {}: {e}",
                path.display()
            ))),
        }
    }
}

async fn run_torrent_restore_task(
    manager: Arc<TorrentManager>,
    url: String,
    save_dir: PathBuf,
    selected: Option<Vec<usize>>,
) -> Result<TorrentAdded, TorrentAddError> {
    let input = torrent_input_from_url(&url).await?;
    manager
        .add(
            &input,
            &save_dir,
            selected,
            true,
            None,
            true,
            Duration::from_secs(120),
        )
        .await
        .map_err(|e| TorrentAddError::Other(e.to_string()))
}

async fn run_torrent_add_task(
    manager: Option<Arc<TorrentManager>>,
    url: String,
    save_dir: PathBuf,
    selected: Option<Vec<usize>>,
    upload_limit_bps: Option<u64>,
    overwrite: bool,
    existing_hashes: Vec<String>,
) -> Result<TorrentAdded, TorrentAddError> {
    let Some(manager) = manager else {
        return Err(TorrentAddError::Other(
            "Torrent engine is not available.".to_string(),
        ));
    };
    let input = torrent_input_from_url(&url).await?;
    if !overwrite {
        let preview = manager
            .preview(&input, &save_dir, Duration::from_secs(90))
            .await
            .map_err(|e| TorrentAddError::Other(e.to_string()))?;
        if !existing_hashes.contains(&preview.info_hash) {
            let conflicts = existing_output_files(&preview, &save_dir, selected.as_deref());
            if !conflicts.is_empty() {
                return Err(TorrentAddError::Conflict(conflicts));
            }
        }
    }
    let mut added = manager
        .add(
            &input,
            &save_dir,
            selected,
            false,
            upload_limit_bps,
            overwrite,
            Duration::from_secs(120),
        )
        .await
        .map_err(|e| TorrentAddError::Other(e.to_string()))?;
    // If the engine returned an existing paused torrent (or metadata resolution paused it), make
    // sure a requested start actually starts downloading; seeding is handled separately.
    if added.snapshot.paused && !added.snapshot.finished {
        if let Err(e) = manager.resume(&added.info_hash).await {
            tracing::warn!("could not resume torrent {}: {e}", added.info_hash);
        }
        if let Ok(snapshot) = manager.snapshot(&added.info_hash) {
            added.snapshot = snapshot;
        }
    }
    Ok(added)
}

/// Helper used by UI when formatting a missing filename.
pub fn display_name(rec: &DownloadRecord) -> String {
    if !rec.filename.is_empty() {
        return rec.filename.clone();
    }
    if rec.url.starts_with("magnet:") {
        return "Magnet torrent".to_string();
    }
    let tail = rec
        .url
        .split(['?', '#'])
        .next()
        .unwrap_or(&rec.url)
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("Download");
    let name = flit_http::sanitize_filename(tail).unwrap_or_else(|| "Download".to_string());
    if name.is_empty() {
        "Download".to_string()
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_case_dir(name: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "flit-move-test-{name}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn part_file_move_preserves_contents() {
        let dir = temp_case_dir("ok");
        let old_part = dir.join("old.part");
        let new_part = dir.join("new.part");
        std::fs::write(&old_part, b"partial-content").unwrap();
        move_part_file_create_new(&old_part, &new_part).unwrap();
        assert!(!old_part.exists());
        assert_eq!(std::fs::read(&new_part).unwrap(), b"partial-content");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn part_file_move_refuses_to_overwrite_existing_destination() {
        let dir = temp_case_dir("collision");
        let old_part = dir.join("old.part");
        let new_part = dir.join("new.part");
        std::fs::write(&old_part, b"old-partial").unwrap();
        std::fs::write(&new_part, b"existing-file").unwrap();
        let err = move_part_file_create_new(&old_part, &new_part).unwrap_err();
        assert!(err.contains("already exists"), "{err}");
        assert_eq!(std::fs::read(&old_part).unwrap(), b"old-partial");
        assert_eq!(std::fs::read(&new_part).unwrap(), b"existing-file");
        let _ = std::fs::remove_dir_all(dir);
    }

    fn sample_http_record(
        queue_id: i64,
        id: Uuid,
        save_dir: &str,
        filename: &str,
    ) -> DownloadRecord {
        DownloadRecord {
            id,
            kind: DownloadKind::Http,
            url: "http://example.test/file.bin".into(),
            filename: filename.into(),
            save_dir: save_dir.into(),
            final_path: None,
            queue_id,
            position: 1,
            status: DownloadStatus::Paused,
            auto_organize: false,
            conflict_resolution: ConflictResolution::Ask,
            conflict_complete: false,
            size: None,
            downloaded: 0,
            error: None,
            resume: None,
            torrent_info_hash: None,
            torrent_selected_files: None,
            connections: Some(8),
            added_at: now_unix(),
            started_at: None,
            finished_at: None,
        }
    }

    fn pending_move_for(id: Uuid, old_dir: &Path, new_dir: &Path, filename: &str) -> PendingMove {
        PendingMove {
            download_id: id,
            old_dir: old_dir.to_string_lossy().to_string(),
            new_dir: new_dir.to_string_lossy().to_string(),
            filename: filename.to_string(),
            created_at: now_unix(),
        }
    }

    #[test]
    fn reconcile_pending_move_adopts_completed_move() {
        let base = temp_case_dir("reconcile-moved");
        let old_dir = base.join("old");
        let new_dir = base.join("new");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::create_dir_all(&new_dir).unwrap();
        std::fs::write(new_dir.join("file.bin.flit.part"), b"partial").unwrap();
        let store = Store::open_in_memory().unwrap();
        let queue = store.default_queue().unwrap();
        let id = Uuid::new_v4();
        let mut rec = sample_http_record(queue.id, id, &old_dir.to_string_lossy(), "file.bin");
        rec.auto_organize = true;
        store.insert_download(&rec).unwrap();
        let pending = pending_move_for(id, &old_dir, &new_dir, "file.bin");
        store.record_pending_move(&pending).unwrap();
        let mut records = vec![rec];
        reconcile_pending_moves(&store, &mut records, &[pending]);
        let expected_new = new_dir.to_string_lossy().to_string();
        assert_eq!(records[0].save_dir, expected_new);
        assert!(!records[0].auto_organize);
        let stored = store.get_download(id).unwrap().unwrap();
        assert_eq!(stored.save_dir, expected_new);
        assert!(!stored.auto_organize);
        assert!(store.list_pending_moves().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn reconcile_pending_move_removes_orphaned_copy_when_both_parts_exist() {
        let base = temp_case_dir("reconcile-both");
        let old_dir = base.join("old");
        let new_dir = base.join("new");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::create_dir_all(&new_dir).unwrap();
        let old_part = old_dir.join("file.bin.flit.part");
        let new_part = new_dir.join("file.bin.flit.part");
        std::fs::write(&old_part, b"old-partial").unwrap();
        std::fs::write(&new_part, b"new-copy").unwrap();
        let store = Store::open_in_memory().unwrap();
        let queue = store.default_queue().unwrap();
        let id = Uuid::new_v4();
        let old_dir_str = old_dir.to_string_lossy().to_string();
        let rec = sample_http_record(queue.id, id, &old_dir_str, "file.bin");
        store.insert_download(&rec).unwrap();
        let pending = pending_move_for(id, &old_dir, &new_dir, "file.bin");
        store.record_pending_move(&pending).unwrap();
        let mut records = vec![rec];
        reconcile_pending_moves(&store, &mut records, &[pending]);
        assert_eq!(records[0].save_dir, old_dir_str);
        assert_eq!(std::fs::read(&old_part).unwrap(), b"old-partial");
        assert!(!new_part.exists());
        assert_eq!(
            store.get_download(id).unwrap().unwrap().save_dir,
            old_dir_str
        );
        assert!(store.list_pending_moves().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn reconcile_pending_move_clears_stale_entry_for_missing_record() {
        let base = temp_case_dir("reconcile-stale");
        let old_dir = base.join("old");
        let new_dir = base.join("new");
        let store = Store::open_in_memory().unwrap();
        let id = Uuid::new_v4();
        let pending = pending_move_for(id, &old_dir, &new_dir, "file.bin");
        store.record_pending_move(&pending).unwrap();
        let mut records: Vec<DownloadRecord> = Vec::new();
        reconcile_pending_moves(&store, &mut records, &[pending]);
        assert!(records.is_empty());
        assert!(store.list_pending_moves().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(base);
    }
}
