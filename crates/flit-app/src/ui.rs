//! egui desktop interface for Flit.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use chrono::{Duration as ChronoDuration, Local, NaiveDate, NaiveTime};
use eframe::egui::{
    self, Align, Align2, Color32, FontFamily, FontId, Layout, RichText, Sense, Stroke, Vec2,
};
use egui_extras::{Column, TableBuilder};
use flit_core::{
    default_categories, next_available_filename, normalize_extension, parse_extension_list,
    resolve_download_folder, sanitize_folder_name, AfterFinish, CategoryRule, ConflictResolution,
    DownloadKind, DownloadRecord, DownloadStatus, QueueRecord, ScheduleStart, Settings,
    ThemePreference,
};
use flit_http::{build_client, probe_url};
use flit_torrent::{existing_output_files, TorrentInput, TorrentPreview};
use uuid::Uuid;

use crate::service::{
    display_name, AddUrlItem, Command, PendingCollection, ScheduleDraft, UiDownload, UiHandle,
    UiSnapshot,
};
use crate::update::UpdateState;

const ACCENT: Color32 = Color32::from_rgb(37, 99, 235);
const GREEN: Color32 = Color32::from_rgb(22, 163, 74);
const AMBER: Color32 = Color32::from_rgb(217, 119, 6);
const RED: Color32 = Color32::from_rgb(220, 38, 38);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Unfinished,
    Finished,
    Http,
    Torrent,
    Queue(i64),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RowAction {
    None,
    OpenFile(Uuid),
    OpenFolder(Uuid),
    Pause(Uuid),
    Resume(Uuid),
    Details(Uuid),
    Remove(Uuid, bool),
    CopyUrl(Uuid),
    ResolveConflict(Uuid),
}

#[derive(Clone)]
struct TorrentSubmit {
    input: TorrentInput,
    selected_files: Option<Vec<usize>>,
    filename: Option<String>,
    start_now: bool,
    overwrite_existing: bool,
}

struct DeleteConfirm {
    id: Uuid,
    filename: String,
    delete_file: bool,
}

struct TrayState {
    icon: tray_icon::TrayIcon,
    _open_item: tray_icon::menu::MenuItem,
    _pause_item: tray_icon::menu::MenuItem,
    _resume_item: tray_icon::menu::MenuItem,
    _exit_item: tray_icon::menu::MenuItem,
    open_id: tray_icon::menu::MenuId,
    pause_id: tray_icon::menu::MenuId,
    resume_id: tray_icon::menu::MenuId,
    exit_id: tray_icon::menu::MenuId,
    last_tooltip: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DestinationMode {
    /// Automatic: HTTP files go to category folders, torrents to the resolved torrent folder.
    Auto,
    /// Specific folder for all selected items.
    Specific,
}

impl DestinationMode {
    fn label(self, auto_organize: bool) -> &'static str {
        match self {
            Self::Auto => {
                if auto_organize {
                    "Automatic by category"
                } else {
                    "Automatic (default folder)"
                }
            }
            Self::Specific => "Specific folder",
        }
    }
}

struct AddUrlState {
    open: bool,
    url: String,
    filename: String,
    dest_dir: String,
    dest_mode: DestinationMode,
    queue_id: i64,
    error: Option<String>,
}

#[derive(Clone)]
#[allow(dead_code)]
enum ProbeStatus {
    Queued,
    Checking,
    Ready(flit_core::ProbeInfo),
    Failed(String),
    NotProbed,
}

#[derive(Clone)]
struct LinkCandidate {
    id: usize,
    url: String,
    filename_hint: Option<String>,
    probed_name: Option<String>,
    size: Option<u64>,
    status: ProbeStatus,
    selected: bool,
    is_torrent: bool,
    label: Option<String>,
    already_added: bool,
}

struct LinkProbeMsg {
    id: usize,
    result: Result<flit_core::ProbeInfo, String>,
}

struct LinkPickerState {
    open: bool,
    raw_text: String,
    dest_mode: DestinationMode,
    specific_dir: String,
    queue_id: i64,
    source_note: String,
    error: Option<String>,
    candidates: Vec<LinkCandidate>,
    next_id: usize,
    filter_text: String,
    ext_filter: String,
    probe_queue: VecDeque<usize>,
    in_flight: HashSet<usize>,
    session_headers: Vec<(String, String)>,
    /// Origin of the page that supplied `session_headers`; headers are only sent to URLs on the
    /// same origin so page cookies are never leaked to third-party/collected hosts.
    session_headers_origin: Option<String>,
    label_map: HashMap<String, String>,
    last_clicked: Option<usize>,
}

impl LinkPickerState {
    fn new() -> Self {
        Self {
            open: false,
            raw_text: String::new(),
            dest_mode: DestinationMode::Auto,
            specific_dir: String::new(),
            queue_id: 1,
            source_note: String::new(),
            error: None,
            candidates: Vec::new(),
            next_id: 1,
            filter_text: String::new(),
            ext_filter: String::new(),
            probe_queue: VecDeque::new(),
            in_flight: HashSet::new(),
            session_headers: Vec::new(),
            session_headers_origin: None,
            label_map: HashMap::new(),
            last_clicked: None,
        }
    }
}

struct TorrentDialogState {
    open: bool,
    source_text: String,
    dest_dir: String,
    queue_id: i64,
    token: u64,
    loading: bool,
    preview: Option<TorrentPreview>,
    error: Option<String>,
    selected: HashSet<usize>,
    input: Option<TorrentInput>,
    conflicts: Vec<PathBuf>,
    pending_submit: Option<TorrentSubmit>,
}

impl TorrentDialogState {
    fn new() -> Self {
        Self {
            open: false,
            source_text: String::new(),
            dest_dir: String::new(),
            queue_id: 1,
            token: 0,
            loading: false,
            preview: None,
            error: None,
            selected: HashSet::new(),
            input: None,
            conflicts: Vec::new(),
            pending_submit: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SchedulerTab {
    Schedule,
    Files,
}

struct SchedulerState {
    open: bool,
    selected_queue: Option<i64>,
    tab: SchedulerTab,
    loaded_for: Option<i64>,
    new_name: String,
    new_max: u32,
    edit_max: u32,
    schedule_id: Option<i64>,
    enabled: bool,
    weekly: bool,
    once_date: String,
    weekdays: [bool; 7],
    start_time: String,
    stop_enabled: bool,
    stop_time: String,
    retries_text: String,
    after_finish: AfterFinish,
    error: Option<String>,
    pending_new: bool,
}

impl SchedulerState {
    fn new() -> Self {
        Self {
            open: false,
            selected_queue: None,
            tab: SchedulerTab::Schedule,
            loaded_for: None,
            new_name: String::new(),
            new_max: 4,
            edit_max: 4,
            schedule_id: None,
            enabled: true,
            weekly: true,
            once_date: String::new(),
            weekdays: [true, true, true, true, true, false, false],
            start_time: "02:00".to_string(),
            stop_enabled: false,
            stop_time: "06:00".to_string(),
            retries_text: "3".to_string(),
            after_finish: AfterFinish::None,
            error: None,
            pending_new: false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    Downloads,
    Torrents,
    General,
    Browser,
    Updates,
}

impl SettingsTab {
    const ALL: [SettingsTab; 5] = [
        SettingsTab::Downloads,
        SettingsTab::Torrents,
        SettingsTab::General,
        SettingsTab::Browser,
        SettingsTab::Updates,
    ];

    fn label(self) -> &'static str {
        match self {
            SettingsTab::Downloads => "Downloads",
            SettingsTab::Torrents => "Torrents",
            SettingsTab::General => "General",
            SettingsTab::Browser => "Browser integration",
            SettingsTab::Updates => "Updates & About",
        }
    }

    fn description(self) -> &'static str {
        match self {
            SettingsTab::Downloads => {
                "Download folder, category sorting, connections, and speed limits."
            }
            SettingsTab::Torrents => "Seeding, peer discovery, and the default torrent folder.",
            SettingsTab::General => "Theme, tray behavior, and Windows startup options.",
            SettingsTab::Browser => "Connect the Flit browser extension to the local native host.",
            SettingsTab::Updates => {
                "Check GitHub Releases for newer Flit versions and locate Flit data files."
            }
        }
    }

    fn keywords(self) -> &'static str {
        match self {
            SettingsTab::Downloads => {
                "folder destination root category categories extensions sort organize connections speed limit bandwidth throttle"
            }
            SettingsTab::Torrents => "torrent seed seeding ratio dht network peer magnet",
            SettingsTab::General => "theme appearance tray startup minimized window dark light",
            SettingsTab::Browser => "extension chrome brave chromium edge capture host register",
            SettingsTab::Updates => "update version about storage config database logs data",
        }
    }

    fn matches_search(self, query: &str) -> bool {
        let query = query.trim().to_ascii_lowercase();
        query.is_empty()
            || self.label().to_ascii_lowercase().contains(&query)
            || self.description().to_ascii_lowercase().contains(&query)
            || self.keywords().contains(&query)
    }

    fn search_match(query: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|tab| tab.matches_search(query))
    }
}

struct SettingsState {
    open: bool,
    tab: SettingsTab,
    search: String,
    form: Settings,
    saved_form: Settings,
    /// Editable comma-separated extension lists, parallel with `form.categories`.
    ext_texts: Vec<String>,
    saved_ext_texts: Vec<String>,
    global_limit_kbps: String,
    saved_global_limit_kbps: String,
    limit_unlimited: bool,
    saved_limit_unlimited: bool,
    error: Option<String>,
    error_category: Option<usize>,
    confirm_close: bool,
    pending_save: bool,
    last_save_ack: u64,
}

impl SettingsState {
    fn new() -> Self {
        let form = Settings::default();
        let ext_texts = form
            .categories
            .iter()
            .map(|category| category.extensions.join(", "))
            .collect::<Vec<_>>();
        Self {
            open: false,
            tab: SettingsTab::Downloads,
            search: String::new(),
            saved_form: form.clone(),
            form,
            saved_ext_texts: ext_texts.clone(),
            ext_texts,
            global_limit_kbps: "0".to_string(),
            saved_global_limit_kbps: "0".to_string(),
            limit_unlimited: true,
            saved_limit_unlimited: true,
            error: None,
            error_category: None,
            confirm_close: false,
            pending_save: false,
            last_save_ack: 0,
        }
    }

    fn is_dirty(&self) -> bool {
        self.form != self.saved_form
            || self.ext_texts != self.saved_ext_texts
            || self.global_limit_kbps != self.saved_global_limit_kbps
            || self.limit_unlimited != self.saved_limit_unlimited
    }

    fn snapshot_saved(&mut self) {
        self.mark_saved_from(&self.form.clone());
    }

    fn mark_saved_from(&mut self, settings: &Settings) {
        self.saved_form = settings.clone();
        self.saved_ext_texts = settings
            .categories
            .iter()
            .map(|category| category.extensions.join(", "))
            .collect();
        self.saved_limit_unlimited = settings.global_download_limit_bps == 0;
        self.saved_global_limit_kbps = if self.saved_limit_unlimited {
            "1000".to_string()
        } else {
            format!("{}", settings.global_download_limit_bps / 1024)
        };
        self.error = None;
        self.error_category = None;
        self.confirm_close = false;
        self.pending_save = false;
    }

    fn revert_to_saved(&mut self) {
        self.form = self.saved_form.clone();
        self.ext_texts = self.saved_ext_texts.clone();
        self.global_limit_kbps = self.saved_global_limit_kbps.clone();
        self.limit_unlimited = self.saved_limit_unlimited;
        self.error = None;
        self.error_category = None;
        self.confirm_close = false;
    }
}

pub struct FlitApp {
    handle: UiHandle,
    logo_texture: egui::TextureHandle,
    runtime: tokio::runtime::Handle,
    probe_client: reqwest::Client,
    probe_tx: Sender<LinkProbeMsg>,
    probe_rx: Receiver<LinkProbeMsg>,
    tray: Option<TrayState>,
    window_hidden: bool,
    should_exit: bool,
    theme_applied: Option<ThemePreference>,
    filter: Filter,
    selected: Option<Uuid>,
    filter_text: String,
    last_focus_request: u64,
    last_notice_id: u64,
    notice_text: String,
    notice_error: bool,
    notice_until: Option<Instant>,
    last_collection_id: u64,
    next_token: u64,
    countdown_was_active: bool,
    add_url: AddUrlState,
    links: LinkPickerState,
    torrent: TorrentDialogState,
    scheduler: SchedulerState,
    settings: SettingsState,
    delete_confirm: Option<DeleteConfirm>,
    detail_id: Option<Uuid>,
    detail_limit_kbps: String,
    detail_limit_for: Option<Uuid>,
    conflict_dismissed: HashSet<Uuid>,
    dismissed_open_error_dialog: Option<u64>,
    update: UpdateState,
}

impl FlitApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        handle: UiHandle,
        runtime: tokio::runtime::Handle,
        start_hidden: bool,
    ) -> Self {
        let ctx = &cc.egui_ctx;
        install_fonts(ctx);
        customize_theme(ctx, ThemePreference::System);
        let (probe_tx, probe_rx) = std::sync::mpsc::channel();
        let tray = create_tray().ok();
        // Ensures `logic` keeps running while the window starts hidden in the tray.
        ctx.request_repaint_after(Duration::from_millis(250));
        let (logo_rgba, logo_w, logo_h) = load_logo_png(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../assets/logo/icon-64.png"
        )));
        let logo_texture = ctx.load_texture(
            "flit-logo",
            egui::ColorImage::from_rgba_unmultiplied(
                [logo_w as usize, logo_h as usize],
                &logo_rgba,
            ),
            egui::TextureOptions::LINEAR,
        );
        let startup_update_error = crate::update::take_startup_update_error();
        Self {
            handle,
            logo_texture,
            runtime,
            probe_client: build_client().unwrap_or_else(|_| reqwest::Client::new()),
            probe_tx,
            probe_rx,
            tray,
            window_hidden: start_hidden,
            should_exit: false,
            theme_applied: Some(ThemePreference::System),
            filter: Filter::All,
            selected: None,
            filter_text: String::new(),
            last_focus_request: 0,
            last_notice_id: 0,
            notice_text: startup_update_error.clone().unwrap_or_default(),
            notice_error: startup_update_error.is_some(),
            notice_until: startup_update_error.map(|_| Instant::now() + Duration::from_secs(12)),
            last_collection_id: 0,
            next_token: 1,
            countdown_was_active: false,
            add_url: AddUrlState {
                open: false,
                url: String::new(),
                filename: String::new(),
                dest_dir: String::new(),
                dest_mode: DestinationMode::Auto,
                queue_id: 1,
                error: None,
            },
            links: LinkPickerState::new(),
            torrent: TorrentDialogState::new(),
            scheduler: SchedulerState::new(),
            settings: SettingsState::new(),
            delete_confirm: None,
            detail_id: None,
            detail_limit_kbps: "0".to_string(),
            detail_limit_for: None,
            conflict_dismissed: HashSet::new(),
            dismissed_open_error_dialog: None,
            update: UpdateState::new(),
        }
    }

    fn default_queue_id(snap: &UiSnapshot) -> i64 {
        snap.queues
            .iter()
            .find(|q| q.is_default)
            .map(|q| q.id)
            .or_else(|| snap.queues.first().map(|q| q.id))
            .unwrap_or(1)
    }

    fn show_window(&mut self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        self.window_hidden = false;
    }

    fn exit_app(&mut self, ctx: &egui::Context) {
        if self.should_exit {
            return;
        }
        self.should_exit = true;
        self.handle.send(Command::Shutdown);
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn poll_tray(&mut self, ctx: &egui::Context) {
        if self.tray.is_none() {
            return;
        }
        while let Ok(event) = tray_icon::menu::MenuEvent::receiver().try_recv() {
            let Some(tray) = &self.tray else { break };
            if event.id == tray.open_id {
                self.show_window(ctx);
            } else if event.id == tray.pause_id {
                let snap = self.handle.snapshot();
                self.pause_all(&snap);
            } else if event.id == tray.resume_id {
                let snap = self.handle.snapshot();
                self.resume_all(&snap);
            } else if event.id == tray.exit_id {
                self.exit_app(ctx);
            }
        }
        while let Ok(event) = tray_icon::TrayIconEvent::receiver().try_recv() {
            if let tray_icon::TrayIconEvent::Click {
                button: tray_icon::MouseButton::Left,
                button_state: tray_icon::MouseButtonState::Up,
                ..
            } = event
            {
                self.show_window(ctx);
            }
        }
    }

    fn update_tray_tooltip(&mut self, snap: &UiSnapshot) {
        let Some(tray) = self.tray.as_mut() else {
            return;
        };
        let active = snap
            .downloads
            .iter()
            .filter(|d| d.record.status.is_active())
            .count();
        let tooltip = if active > 0 {
            format!(
                "Flit — {active} active · {}",
                format_speed(snap.global_speed_bps)
            )
        } else {
            "Flit — downloads & torrents".to_string()
        };
        if tray.last_tooltip != tooltip {
            let _ = tray.icon.set_tooltip(Some(tooltip.as_str()));
            tray.last_tooltip = tooltip;
        }
    }

    fn start_link_parse(&mut self, snap: &UiSnapshot) {
        self.links.error = None;
        let urls = extract_links(&self.links.raw_text);
        let existing: HashSet<String> = snap
            .downloads
            .iter()
            .map(|d| d.record.url.trim().to_string())
            .collect();
        self.links.candidates.clear();
        self.links.probe_queue.clear();
        self.links.in_flight.clear();
        self.links.last_clicked = None;
        for extracted in urls {
            let id = self.links.next_id;
            self.links.next_id += 1;
            let is_torrent = extracted.url.to_ascii_lowercase().starts_with("magnet:");
            let already_added = existing.contains(&extracted.url);
            let label = extracted
                .label
                .or_else(|| self.links.label_map.get(&extracted.url).cloned())
                .filter(|s| !s.trim().is_empty());
            let status = if is_torrent {
                ProbeStatus::NotProbed
            } else {
                self.links.probe_queue.push_back(id);
                ProbeStatus::Queued
            };
            self.links.candidates.push(LinkCandidate {
                id,
                filename_hint: extracted.filename_hint,
                probed_name: None,
                size: None,
                status,
                selected: !already_added,
                is_torrent,
                label,
                already_added,
                url: extracted.url,
            });
        }
    }

    fn pump_link_probes(&mut self) {
        const MAX_PROBES: usize = 8;
        loop {
            if !self.links.open || self.links.in_flight.len() >= MAX_PROBES {
                break;
            }
            let Some(id) = self.links.probe_queue.pop_front() else {
                break;
            };
            let Some(cand) = self.links.candidates.iter_mut().find(|c| c.id == id) else {
                continue;
            };
            if !matches!(cand.status, ProbeStatus::Queued) {
                continue;
            }
            cand.status = ProbeStatus::Checking;
            let url = cand.url.clone();
            let headers = session_headers_for_url(
                &url,
                &self.links.session_headers,
                self.links.session_headers_origin.as_deref(),
            );
            let tx = self.probe_tx.clone();
            let client = self.probe_client.clone();
            self.links.in_flight.insert(id);
            self.runtime.spawn(async move {
                let result = probe_url(&client, &url, &headers)
                    .await
                    .map_err(|e| e.to_string());
                let _ = tx.send(LinkProbeMsg { id, result });
            });
        }
    }

    fn poll_link_probes(&mut self) {
        while let Ok(msg) = self.probe_rx.try_recv() {
            self.links.in_flight.remove(&msg.id);
            if let Some(cand) = self.links.candidates.iter_mut().find(|c| c.id == msg.id) {
                match msg.result {
                    Ok(info) => {
                        if let Some(name) = flit_http::sanitize_filename(&info.filename) {
                            cand.probed_name = Some(name);
                        }
                        cand.size = info.total_size;
                        cand.status = ProbeStatus::Ready(info);
                    }
                    Err(e) => cand.status = ProbeStatus::Failed(e),
                }
            }
        }
    }

    fn open_add_links_from_clipboard(&mut self, snap: &UiSnapshot) {
        let text = arboard::Clipboard::new()
            .and_then(|mut cb| cb.get_text())
            .unwrap_or_default();
        self.links.raw_text = text;
        self.links.source_note = "From clipboard".to_string();
        self.links.session_headers.clear();
        self.links.session_headers_origin = None;
        self.links.label_map.clear();
        self.links.filter_text.clear();
        self.links.ext_filter.clear();
        self.links.dest_mode = DestinationMode::Auto;
        self.links.specific_dir = snap.settings.default_save_dir.clone();
        self.links.queue_id = Self::default_queue_id(snap);
        self.links.open = true;
        self.start_link_parse(snap);
    }

    fn open_collected_links(&mut self, snap: &UiSnapshot, pc: PendingCollection) {
        self.links.raw_text = pc
            .links
            .iter()
            .map(|l| l.url.clone())
            .collect::<Vec<_>>()
            .join("\n");
        self.links.source_note = if pc.page_title.trim().is_empty() {
            format!("From page: {}", pc.page_url)
        } else {
            format!("From page: {} ({})", pc.page_title, pc.page_url)
        };
        self.links.session_headers = pc.headers.clone();
        self.links.session_headers_origin = url_origin(&pc.page_url);
        self.links.label_map = pc
            .links
            .iter()
            .filter(|l| !l.text.trim().is_empty())
            .map(|l| (l.url.clone(), l.text.clone()))
            .collect();
        self.links.filter_text.clear();
        self.links.ext_filter.clear();
        self.links.dest_mode = DestinationMode::Auto;
        self.links.specific_dir = snap.settings.default_save_dir.clone();
        self.links.queue_id = Self::default_queue_id(snap);
        self.links.open = true;
        self.start_link_parse(snap);
    }

    fn update_theme(&mut self, ctx: &egui::Context, pref: ThemePreference) {
        if self.theme_applied != Some(pref) {
            customize_theme(ctx, pref);
            self.theme_applied = Some(pref);
        }
    }

    fn handle_snapshot_side_effects(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        // Toast for new notices.
        if let Some(notice) = &snap.status_notice {
            if notice.id != self.last_notice_id {
                self.last_notice_id = notice.id;
                self.notice_text = notice.text.clone();
                self.notice_error = notice.is_error;
                self.notice_until = Some(
                    Instant::now() + Duration::from_secs(if notice.is_error { 10 } else { 6 }),
                );
            }
        }
        // Browser link collection => open the Add Links picker.
        if let Some(pc) = &snap.pending_collection {
            if pc.id != self.last_collection_id {
                self.last_collection_id = pc.id;
                self.open_collected_links(snap, pc.clone());
            }
        }
        // A second instance asked us to focus.
        if snap.focus_request_id != self.last_focus_request {
            self.last_focus_request = snap.focus_request_id;
            self.show_window(ctx);
        }
        // Scheduled countdown needs to be visible even when hidden in the tray.
        if snap.countdown.is_some() && !self.countdown_was_active {
            self.show_window(ctx);
        }
        self.countdown_was_active = snap.countdown.is_some();
        if snap.exit_requested && !self.should_exit {
            self.exit_app(ctx);
        }
        // Close button behavior: hide to tray or really exit.
        if ctx.input(|i| i.viewport().close_requested()) {
            if !self.should_exit && self.tray.is_some() && snap.settings.close_to_tray {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                self.window_hidden = true;
            } else {
                self.handle.send(Command::Shutdown);
            }
        }
        self.update_tray_tooltip(snap);
        if snap.exit_requested {
            return;
        }
        let busy = snap
            .downloads
            .iter()
            .any(|d| d.active || d.record.status.is_active() || d.seeding)
            || snap.countdown.is_some()
            || self.torrent.loading
            || !self.links.in_flight.is_empty()
            || !self.links.probe_queue.is_empty();
        let delay = if self.window_hidden {
            Duration::from_millis(250)
        } else if busy {
            Duration::from_millis(200)
        } else {
            Duration::from_millis(800)
        };
        ctx.request_repaint_after(delay);
    }

    // -----------------------------------------------------------------
    // Main window
    // -----------------------------------------------------------------

    fn show_update_banner(&mut self, ui: &mut egui::Ui) {
        let Some(info) = self.update.latest.clone() else {
            return;
        };
        if self.update.banner_dismissed.as_deref() == Some(info.version.as_str()) {
            return;
        }
        let mut update_now = false;
        let mut dismiss = false;
        egui::Panel::top("flit_update_banner")
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(30, 58, 138))
                    .inner_margin(egui::Margin::symmetric(10, 5)),
            )
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.label(
                        RichText::new(format!("Flit {} is available", info.version))
                            .size(13.0)
                            .strong()
                            .color(Color32::WHITE),
                    );
                    if ui
                        .add(primary_button("Update now"))
                        .on_hover_text("Open the update dialog")
                        .clicked()
                    {
                        update_now = true;
                    }
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Later").color(Color32::WHITE))
                                .fill(Color32::from_rgb(30, 64, 175)),
                        )
                        .clicked()
                    {
                        dismiss = true;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(RichText::new("✕").color(Color32::WHITE))
                                    .fill(Color32::from_rgb(30, 58, 138)),
                            )
                            .on_hover_text("Dismiss until next launch")
                            .clicked()
                        {
                            dismiss = true;
                        }
                    });
                });
            });
        if update_now {
            self.update.dialog_open = true;
        }
        if dismiss {
            self.update.banner_dismissed = Some(info.version);
        }
    }

    fn show_toolbar(&mut self, ui: &mut egui::Ui, snap: &UiSnapshot) {
        let ctx = ui.ctx().clone();
        egui::Panel::top("flit_toolbar")
            .resizable(false)
            .exact_size(52.0)
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.add_space(4.0);
                    ui.add(egui::Image::new(egui::load::SizedTexture::new(
                        self.logo_texture.id(),
                        Vec2::splat(28.0),
                    )));
                    ui.label(RichText::new("Flit").size(20.0).strong().color(ACCENT));
                    ui.add_space(6.0);
                    if ui
                        .add(primary_button("+ Add URL"))
                        .on_hover_text("Download a single link")
                        .clicked()
                    {
                        self.add_url.open = true;
                        self.add_url.url.clear();
                        self.add_url.filename.clear();
                        self.add_url.error = None;
                        self.add_url.dest_dir = snap.settings.default_save_dir.clone();
                        self.add_url.dest_mode = DestinationMode::Auto;
                        self.add_url.queue_id = Self::default_queue_id(snap);
                    }
                    if ui
                        .button("Add Links")
                        .on_hover_text("Paste multiple links and pick the files you want")
                        .clicked()
                    {
                        self.open_add_links_from_clipboard(snap);
                    }
                    if ui
                        .button("Add Torrent")
                        .on_hover_text("Add a magnet link, .torrent URL, or .torrent file")
                        .clicked()
                    {
                        self.open_torrent_dialog(snap);
                    }
                    ui.separator();
                    let selected = self.selected_download(snap);
                    let can_pause = selected
                        .map(|d| {
                            matches!(
                                d.record.status,
                                DownloadStatus::Downloading
                                    | DownloadStatus::Probing
                                    | DownloadStatus::Queued
                            )
                        })
                        .unwrap_or(false);
                    let can_resume = selected
                        .map(|d| {
                            matches!(
                                d.record.status,
                                DownloadStatus::Paused | DownloadStatus::Failed
                            )
                        })
                        .unwrap_or(false);
                    if ui
                        .add_enabled(can_pause, egui::Button::new("Pause"))
                        .clicked()
                    {
                        if let Some(d) = selected {
                            self.handle.send(Command::PauseDownload(d.record.id));
                        }
                    }
                    if ui
                        .add_enabled(can_resume, egui::Button::new("Resume"))
                        .clicked()
                    {
                        if let Some(d) = selected {
                            self.handle.send(Command::ResumeDownload(d.record.id));
                        }
                    }
                    if ui
                        .add_enabled(selected.is_some(), egui::Button::new("Delete"))
                        .clicked()
                    {
                        if let Some(d) = selected {
                            self.delete_confirm = Some(DeleteConfirm {
                                id: d.record.id,
                                filename: display_name(&d.record),
                                delete_file: false,
                            });
                        }
                    }
                    ui.separator();
                    if ui.button("Scheduler").clicked() {
                        self.open_scheduler(snap);
                    }
                    if ui.button("Settings").clicked() {
                        self.open_settings(snap);
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if !self.window_hidden
                            && snap.settings.close_to_tray
                            && self.tray.is_some()
                            && ui
                                .button("Hide to tray")
                                .on_hover_text("Keep Flit running in the notification area")
                                .clicked()
                        {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                            self.window_hidden = true;
                        }
                    });
                });
            });
    }

    fn selected_download<'a>(&self, snap: &'a UiSnapshot) -> Option<&'a UiDownload> {
        let id = self.selected?;
        snap.downloads.iter().find(|d| d.record.id == id)
    }

    fn pause_all(&self, snap: &UiSnapshot) {
        for d in &snap.downloads {
            if matches!(
                d.record.status,
                DownloadStatus::Downloading | DownloadStatus::Probing | DownloadStatus::Queued
            ) {
                self.handle.send(Command::PauseDownload(d.record.id));
            }
        }
    }

    fn resume_all(&self, snap: &UiSnapshot) {
        for d in &snap.downloads {
            if matches!(
                d.record.status,
                DownloadStatus::Paused | DownloadStatus::Failed
            ) {
                self.handle.send(Command::ResumeDownload(d.record.id));
            }
        }
    }

    fn show_sidebar(&mut self, ui: &mut egui::Ui, snap: &UiSnapshot) {
        egui::Panel::left("flit_sidebar")
            .resizable(false)
            .exact_size(208.0)
            .show(ui, |ui| {
                ui.add_space(8.0);
                ui.label(
                    RichText::new("DOWNLOADS")
                        .size(11.0)
                        .strong()
                        .color(ui.visuals().weak_text_color()),
                );
                ui.add_space(2.0);
                let count_all = snap.downloads.len();
                let count_unfinished = snap
                    .downloads
                    .iter()
                    .filter(|d| d.record.status != DownloadStatus::Completed)
                    .count();
                let count_finished = snap
                    .downloads
                    .iter()
                    .filter(|d| d.record.status == DownloadStatus::Completed)
                    .count();
                let count_http = snap
                    .downloads
                    .iter()
                    .filter(|d| d.record.kind == DownloadKind::Http)
                    .count();
                let count_torrent = snap
                    .downloads
                    .iter()
                    .filter(|d| d.record.kind == DownloadKind::Torrent)
                    .count();
                for (filter, label, count) in [
                    (Filter::All, "All", count_all),
                    (Filter::Unfinished, "Unfinished", count_unfinished),
                    (Filter::Finished, "Finished", count_finished),
                    (Filter::Http, "Downloads", count_http),
                    (Filter::Torrent, "Torrents", count_torrent),
                ] {
                    let selected = self.filter == filter;
                    let text = format!("{label}   {count}");
                    if ui
                        .add_sized(
                            [196.0, 28.0],
                            egui::Button::new(RichText::new(text).size(14.0)).selected(selected),
                        )
                        .clicked()
                    {
                        self.filter = filter;
                    }
                }
                ui.add_space(12.0);
                ui.label(
                    RichText::new("QUEUES")
                        .size(11.0)
                        .strong()
                        .color(ui.visuals().weak_text_color()),
                );
                ui.add_space(2.0);
                for queue in &snap.queues {
                    let running = snap.queue_running.get(&queue.id).copied().unwrap_or(false);
                    let selected = self.filter == Filter::Queue(queue.id);
                    let active = snap
                        .downloads
                        .iter()
                        .filter(|d| {
                            d.record.queue_id == queue.id
                                && (d.active
                                    || matches!(
                                        d.record.status,
                                        DownloadStatus::Downloading
                                            | DownloadStatus::Probing
                                            | DownloadStatus::Queued
                                    ))
                        })
                        .count();
                    let dot = if running { "●" } else { "○" };
                    let dot_color = if running {
                        GREEN
                    } else {
                        ui.visuals().weak_text_color()
                    };
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(dot).color(dot_color).size(11.0));
                        let text = if active > 0 {
                            format!("{}  ({active})", queue.name)
                        } else {
                            queue.name.clone()
                        };
                        if ui
                            .add_sized(
                                [ui.available_width(), 26.0],
                                egui::Button::new(RichText::new(text).size(13.5))
                                    .selected(selected),
                            )
                            .clicked()
                        {
                            self.filter = Filter::Queue(queue.id);
                        }
                    });
                }
                ui.with_layout(Layout::bottom_up(Align::LEFT), |ui| {
                    ui.add_space(6.0);
                    if snap.settings.global_download_limit_bps > 0 {
                        ui.label(
                            RichText::new(format!(
                                "Limit: {}",
                                format_speed(snap.settings.global_download_limit_bps)
                            ))
                            .size(11.5)
                            .color(ui.visuals().weak_text_color()),
                        );
                    }
                    ui.label(
                        RichText::new("Right-click a row for more actions")
                            .size(11.0)
                            .color(ui.visuals().weak_text_color()),
                    );
                });
            });
    }

    fn show_status_bar(&mut self, ui: &mut egui::Ui, snap: &UiSnapshot) {
        egui::Panel::bottom("flit_status")
            .resizable(false)
            .exact_size(30.0)
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    let active = snap
                        .downloads
                        .iter()
                        .filter(|d| d.record.status.is_active() || d.active)
                        .count();
                    ui.label(
                        RichText::new(format!(
                            "{} item{} · {} active",
                            snap.downloads.len(),
                            if snap.downloads.len() == 1 { "" } else { "s" },
                            active
                        ))
                        .size(12.0)
                        .color(ui.visuals().weak_text_color()),
                    );
                    ui.separator();
                    ui.label(
                        RichText::new(format_speed(snap.global_speed_bps))
                            .size(12.0)
                            .strong(),
                    );
                    if let Some(err) = &snap.torrent_init_error {
                        ui.separator();
                        ui.label(
                            RichText::new("Torrent engine unavailable")
                                .size(12.0)
                                .color(RED),
                        )
                        .on_hover_text(err);
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("Flit {}", env!("CARGO_PKG_VERSION")))
                                .size(11.5)
                                .color(ui.visuals().weak_text_color()),
                        );
                        if let Some(version) =
                            self.update.latest.as_ref().map(|info| info.version.clone())
                        {
                            let pill = egui::Button::new(
                                RichText::new(format!("↑ Update to {version}"))
                                    .color(Color32::WHITE)
                                    .strong(),
                            )
                            .fill(ACCENT)
                            .small();
                            if ui
                                .add(pill)
                                .on_hover_text(format!(
                                    "Flit {version} is available — click to update"
                                ))
                                .clicked()
                            {
                                self.update.dialog_open = true;
                            }
                        }
                        ui.separator();
                        let can_resume_all = snap.downloads.iter().any(|d| {
                            matches!(
                                d.record.status,
                                DownloadStatus::Paused | DownloadStatus::Failed
                            )
                        });
                        if ui
                            .add_enabled(can_resume_all, egui::Button::new("Resume all").small())
                            .on_hover_text("Resume all paused or failed downloads")
                            .clicked()
                        {
                            self.resume_all(snap);
                        }
                        let can_pause_all = snap.downloads.iter().any(|d| {
                            matches!(
                                d.record.status,
                                DownloadStatus::Downloading
                                    | DownloadStatus::Probing
                                    | DownloadStatus::Queued
                            )
                        });
                        if ui
                            .add_enabled(can_pause_all, egui::Button::new("Pause all").small())
                            .on_hover_text("Pause all active and queued downloads")
                            .clicked()
                        {
                            self.pause_all(snap);
                        }
                    });
                });
            });
    }

    fn show_table(&mut self, ui: &mut egui::Ui, snap: &UiSnapshot) {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let search = egui::TextEdit::singleline(&mut self.filter_text)
                    .hint_text("Search downloads…")
                    .desired_width(240.0);
                ui.add(search);
                if !self.filter_text.is_empty() && ui.small_button("Clear").clicked() {
                    self.filter_text.clear();
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let show_dest = match self.filter {
                        Filter::All => "All downloads".to_string(),
                        Filter::Unfinished => "Unfinished".to_string(),
                        Filter::Finished => "Finished".to_string(),
                        Filter::Http => "Downloads".to_string(),
                        Filter::Torrent => "Torrents".to_string(),
                        Filter::Queue(id) => snap
                            .queues
                            .iter()
                            .find(|q| q.id == id)
                            .map(|q| format!("Queue: {}", q.name))
                            .unwrap_or_else(|| "Queue".to_string()),
                    };
                    ui.label(
                        RichText::new(show_dest)
                            .size(12.5)
                            .color(ui.visuals().weak_text_color()),
                    );
                });
            });
            ui.add_space(6.0);

            let query = self.filter_text.trim().to_ascii_lowercase();
            let filter = self.filter;
            let rows: Vec<usize> = snap
                .downloads
                .iter()
                .enumerate()
                .filter(|(_, d)| {
                    let status_ok = match filter {
                        Filter::All => true,
                        Filter::Unfinished => d.record.status != DownloadStatus::Completed,
                        Filter::Finished => d.record.status == DownloadStatus::Completed,
                        Filter::Http => d.record.kind == DownloadKind::Http,
                        Filter::Torrent => d.record.kind == DownloadKind::Torrent,
                        Filter::Queue(id) => d.record.queue_id == id,
                    };
                    if !status_ok {
                        return false;
                    }
                    if query.is_empty() {
                        true
                    } else {
                        let hay = format!(
                            "{} {} {}",
                            display_name(&d.record),
                            d.record.url,
                            d.record.save_dir
                        )
                        .to_ascii_lowercase();
                        hay.contains(&query)
                    }
                })
                .map(|(i, _)| i)
                .collect();

            if rows.is_empty() {
                ui.add_space(70.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new(if snap.downloads.is_empty() {
                            "Nothing downloaded yet"
                        } else {
                            "No downloads match this filter"
                        })
                        .size(20.0)
                        .strong(),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(if snap.downloads.is_empty() {
                            "Paste a link, collect links from a page, or open a torrent."
                        } else {
                            "Try another filter or clear the search box."
                        })
                        .size(13.5)
                        .color(ui.visuals().weak_text_color()),
                    );
                    if snap.downloads.is_empty() {
                        ui.add_space(14.0);
                        ui.horizontal(|ui| {
                            ui.add_space(ui.available_width() / 2.0 - 130.0);
                            if ui.add(primary_button("+ Add URL")).clicked() {
                                self.add_url.open = true;
                                self.add_url.url.clear();
                                self.add_url.filename.clear();
                                self.add_url.error = None;
                                self.add_url.dest_dir = snap.settings.default_save_dir.clone();
                                self.add_url.dest_mode = DestinationMode::Auto;
                                self.add_url.queue_id = Self::default_queue_id(snap);
                            }
                            if ui.button("Add Links").clicked() {
                                self.open_add_links_from_clipboard(snap);
                            }
                            if ui.button("Add Torrent").clicked() {
                                self.open_torrent_dialog(snap);
                            }
                        });
                    }
                });
                return;
            }

            let mut new_selected = self.selected;
            let mut new_details: Option<Uuid> = None;
            let mut action = RowAction::None;
            let selected_id = self.selected;
            let queues = &snap.queues;

            let table = TableBuilder::new(ui)
                .striped(true)
                .resizable(true)
                .sense(Sense::click())
                .cell_layout(Layout::left_to_right(Align::Center))
                .column(Column::exact(26.0))
                .column(Column::remainder().at_least(110.0).clip(true))
                .column(Column::exact(26.0))
                .column(Column::exact(62.0))
                .column(Column::exact(98.0))
                .column(Column::exact(72.0))
                .column(Column::exact(62.0))
                .column(Column::exact(92.0))
                .column(Column::exact(74.0))
                .column(Column::exact(116.0));
            table
                .header(26.0, |mut header| {
                    for title in [
                        "",
                        "Name",
                        "",
                        "Size",
                        "Progress",
                        "Speed",
                        "Time left",
                        "Status",
                        "Queue",
                        "Added",
                    ] {
                        header.col(|ui| {
                            ui.label(
                                RichText::new(title)
                                    .size(12.0)
                                    .strong()
                                    .color(ui.visuals().weak_text_color()),
                            );
                        });
                    }
                })
                .body(|body| {
                    body.rows(32.0, rows.len(), |mut row| {
                        let idx = rows[row.index()];
                        let d = &snap.downloads[idx];
                        let id = d.record.id;
                        row.set_selected(selected_id == Some(id));
                        let (icon, icon_color) = status_icon(&d.record, d.seeding);
                        row.col(|ui| {
                            ui.label(RichText::new(icon).size(15.0).color(icon_color));
                        });
                        row.col(|ui| {
                            let name = display_name(&d.record);
                            let text = if d.seeding {
                                format!("{name}  (seeding)")
                            } else {
                                name
                            };
                            ui.add(egui::Label::new(RichText::new(text).size(13.5)).truncate());
                        });
                        row.col(|ui| {
                            if folder_icon_button(ui) {
                                action = RowAction::OpenFolder(id);
                            }
                        });
                        row.col(|ui| {
                            ui.label(RichText::new(format_size_opt(d.record.size)).size(12.5));
                        });
                        row.col(|ui| {
                            let frac = d.record.progress_fraction();
                            if let Some(frac) = frac {
                                let bar = egui::ProgressBar::new(frac)
                                    .desired_width(84.0)
                                    .show_percentage()
                                    .fill(if d.record.status == DownloadStatus::Failed {
                                        RED
                                    } else if d.record.status == DownloadStatus::Completed {
                                        GREEN
                                    } else {
                                        ACCENT
                                    });
                                ui.add(bar);
                            } else {
                                ui.label(
                                    RichText::new(format_size(d.record.downloaded))
                                        .size(12.0)
                                        .color(ui.visuals().weak_text_color()),
                                );
                            }
                        });
                        row.col(|ui| {
                            let speed = if d.record.status.is_active() || d.seeding {
                                format_speed(d.speed_bps)
                            } else {
                                "—".to_string()
                            };
                            ui.label(RichText::new(speed).size(12.5));
                        });
                        row.col(|ui| {
                            let eta = if d.record.status.is_active() && d.speed_bps > 0 {
                                d.record.size.map(|total| {
                                    let remaining = total.saturating_sub(d.record.downloaded);
                                    format_eta(remaining / d.speed_bps.max(1))
                                })
                            } else {
                                None
                            };
                            ui.label(
                                RichText::new(eta.unwrap_or_else(|| "—".to_string())).size(12.5),
                            );
                        });
                        row.col(|ui| {
                            let (text, color) = status_text(&d.record, d.seeding, d.manual_paused);
                            let (text, color) = if d.record.kind == DownloadKind::Torrent
                                && d.record.status != DownloadStatus::Completed
                                && d.torrent.as_ref().is_some_and(|t| {
                                    !t.files.is_empty()
                                        && t.only_files
                                            .as_ref()
                                            .is_some_and(|files| files.is_empty())
                                }) {
                                ("No files selected", AMBER)
                            } else {
                                (text, color)
                            };
                            let resp = ui.label(RichText::new(text).size(12.5).color(color));
                            if let Some(err) = &d.record.error {
                                resp.on_hover_text(err);
                            }
                        });
                        row.col(|ui| {
                            let name = queues
                                .iter()
                                .find(|q| q.id == d.record.queue_id)
                                .map(|q| q.name.clone())
                                .unwrap_or_else(|| "—".to_string());
                            ui.add(
                                egui::Label::new(
                                    RichText::new(name)
                                        .size(12.0)
                                        .color(ui.visuals().weak_text_color()),
                                )
                                .truncate(),
                            );
                        });
                        row.col(|ui| {
                            let added = format_local_timestamp(d.record.added_at, false);
                            let resp = ui.add(
                                egui::Label::new(
                                    RichText::new(added)
                                        .size(12.0)
                                        .color(ui.visuals().weak_text_color()),
                                )
                                .truncate(),
                            );
                            resp.on_hover_text(format_local_timestamp(d.record.added_at, true));
                        });

                        let resp = row.response();
                        if resp.clicked() {
                            new_selected = Some(id);
                        }
                        if resp.double_clicked() {
                            new_selected = Some(id);
                            if d.record.status == DownloadStatus::Completed {
                                action = RowAction::OpenFile(id);
                            } else {
                                new_details = Some(id);
                            }
                        }
                        resp.container_context_menu(|ui| {
                            if ui.button("Details").clicked() {
                                action = RowAction::Details(id);
                                ui.close();
                            }
                            if d.record.status == DownloadStatus::NeedsDecision
                                && ui.button("Resolve conflict…").clicked()
                            {
                                action = RowAction::ResolveConflict(id);
                                ui.close();
                            }
                            if d.record.status == DownloadStatus::Completed
                                && ui
                                    .button(if d.record.kind == DownloadKind::Torrent {
                                        "Open file / folder"
                                    } else {
                                        "Open file"
                                    })
                                    .clicked()
                            {
                                action = RowAction::OpenFile(id);
                                ui.close();
                            }
                            if ui.button("Open folder").clicked() {
                                action = RowAction::OpenFolder(id);
                                ui.close();
                            }
                            ui.separator();
                            let can_pause = matches!(
                                d.record.status,
                                DownloadStatus::Downloading
                                    | DownloadStatus::Probing
                                    | DownloadStatus::Queued
                            );
                            let can_resume = matches!(
                                d.record.status,
                                DownloadStatus::Paused | DownloadStatus::Failed
                            );
                            if ui
                                .add_enabled(can_pause, egui::Button::new("Pause"))
                                .clicked()
                            {
                                action = RowAction::Pause(id);
                                ui.close();
                            }
                            if ui
                                .add_enabled(can_resume, egui::Button::new("Resume"))
                                .clicked()
                            {
                                action = RowAction::Resume(id);
                                ui.close();
                            }
                            ui.separator();
                            if ui.button("Copy source URL").clicked() {
                                action = RowAction::CopyUrl(id);
                                ui.close();
                            }
                            if ui.button("Remove from list…").clicked() {
                                action = RowAction::Remove(id, false);
                                ui.close();
                            }
                            if ui.button("Delete with file…").clicked() {
                                action = RowAction::Remove(id, true);
                                ui.close();
                            }
                        });
                    });
                });

            self.selected = new_selected;
            if let Some(id) = new_details {
                self.detail_id = Some(id);
                self.detail_limit_for = None;
            }
            match action {
                RowAction::None => {}
                RowAction::OpenFile(id) => {
                    self.handle.send(Command::OpenFile(id));
                }
                RowAction::OpenFolder(id) => {
                    self.handle.send(Command::OpenFolder(id));
                }
                RowAction::Pause(id) => {
                    self.handle.send(Command::PauseDownload(id));
                }
                RowAction::Resume(id) => {
                    self.handle.send(Command::ResumeDownload(id));
                }
                RowAction::Details(id) => {
                    self.detail_id = Some(id);
                    self.detail_limit_for = None;
                }
                RowAction::Remove(id, delete_file) => {
                    if let Some(d) = snap.downloads.iter().find(|d| d.record.id == id) {
                        self.delete_confirm = Some(DeleteConfirm {
                            id,
                            filename: display_name(&d.record),
                            delete_file,
                        });
                    }
                }
                RowAction::CopyUrl(id) => {
                    if let Some(d) = snap.downloads.iter().find(|d| d.record.id == id) {
                        ui.ctx().copy_text(d.record.url.clone());
                    }
                }
                RowAction::ResolveConflict(id) => {
                    self.conflict_dismissed.remove(&id);
                }
            }
        });
    }

    // -----------------------------------------------------------------
    // Dialogs
    // -----------------------------------------------------------------

    fn open_torrent_dialog(&mut self, snap: &UiSnapshot) {
        self.torrent.source_text.clear();
        self.torrent.dest_dir = torrent_default_dir(&snap.settings);
        self.torrent.queue_id = Self::default_queue_id(snap);
        self.torrent.loading = false;
        self.torrent.preview = None;
        self.torrent.error = None;
        self.torrent.selected.clear();
        self.torrent.input = None;
        self.torrent.conflicts.clear();
        self.torrent.pending_submit = None;
        self.torrent.open = true;
    }

    fn submit_torrent_preview(&mut self) {
        let source = self.torrent.source_text.trim().to_string();
        if source.is_empty() {
            self.torrent.error =
                Some("Paste a magnet link, a .torrent URL, or a path to a .torrent file.".into());
            return;
        }
        let lower = source.to_ascii_lowercase();
        let input = if lower.starts_with("magnet:")
            || lower.starts_with("http://")
            || lower.starts_with("https://")
            || (source.len() == 40 && source.chars().all(|c| c.is_ascii_hexdigit()))
        {
            TorrentInput::Url(source.clone())
        } else {
            match std::fs::read(&source) {
                Ok(bytes) => TorrentInput::Bytes(bytes),
                Err(e) => {
                    self.torrent.error = Some(format!("Could not read torrent file: {e}"));
                    return;
                }
            }
        };
        let out = self.torrent.dest_dir.trim().to_string();
        if out.is_empty() {
            self.torrent.error = Some("Choose a folder for this torrent.".into());
            return;
        }
        if !Path::new(&out).is_absolute() {
            self.torrent.error =
                Some("Enter a full folder path for this torrent (use Browse…).".into());
            return;
        }
        self.torrent.input = Some(input.clone());
        self.next_token += 1;
        let token = self.next_token;
        self.torrent.token = token;
        self.torrent.loading = true;
        self.torrent.preview = None;
        self.torrent.error = None;
        self.torrent.selected.clear();
        self.torrent.conflicts.clear();
        self.torrent.pending_submit = None;
        self.handle.send(Command::PreviewTorrent {
            token,
            input,
            output_dir: out,
        });
    }

    fn open_scheduler(&mut self, snap: &UiSnapshot) {
        self.scheduler.open = true;
        self.scheduler.tab = SchedulerTab::Schedule;
        self.scheduler.new_name.clear();
        self.scheduler.error = None;
        self.scheduler.loaded_for = None;
        self.scheduler.schedule_id = None;
        let preferred = match self.filter {
            Filter::Queue(id) => Some(id),
            _ => None,
        };
        self.scheduler.selected_queue = preferred
            .filter(|id| snap.queues.iter().any(|q| q.id == *id))
            .or_else(|| snap.queues.first().map(|q| q.id));
        if let Some(qid) = self.scheduler.selected_queue {
            load_scheduler_for_queue(&mut self.scheduler, snap, qid);
        }
    }

    fn open_settings(&mut self, snap: &UiSnapshot) {
        self.settings.open = true;
        self.settings.confirm_close = false;
        self.settings.search.clear();
        self.settings.form = snap.settings.clone();
        self.settings.ext_texts = self
            .settings
            .form
            .categories
            .iter()
            .map(|c| c.extensions.join(", "))
            .collect();
        self.settings.limit_unlimited = snap.settings.global_download_limit_bps == 0;
        self.settings.global_limit_kbps = if self.settings.limit_unlimited {
            "1000".to_string()
        } else {
            format!("{}", snap.settings.global_download_limit_bps / 1024)
        };
        self.settings.error = None;
        self.settings.error_category = None;
        self.settings.last_save_ack = snap.settings_save_ack;
        self.settings.pending_save = false;
        self.settings.snapshot_saved();
    }

    fn show_add_url_dialog(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        if !self.add_url.open {
            return;
        }
        let mut open = self.add_url.open;
        let mut submit: Option<(AddUrlItem, bool)> = None;
        let mut close = false;
        let size = responsive_dialog_size(ctx, 490.0, 340.0, 470.0, 220.0);
        {
            let state = &mut self.add_url;
            egui::Window::new("Add URL")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                .default_width(size.width)
                .min_width(size.min_width)
                .max_width(size.max_width)
                .max_height(size.max_height)
                .show(ctx, |ui| {
                    ui.add_space(4.0);
                    egui::Grid::new("add_url_grid")
                        .num_columns(2)
                        .spacing([10.0, 8.0])
                        .show(ui, |ui| {
                            ui.label("URL");
                            ui.add(
                                egui::TextEdit::singleline(&mut state.url)
                                    .hint_text("https://example.com/file.zip or magnet:?xt=…")
                                    .desired_width(360.0),
                            );
                            ui.end_row();
                            ui.label("Save to");
                            ui.vertical(|ui| {
                                egui::ComboBox::from_id_salt("add_url_dest_mode")
                                    .selected_text(
                                        state.dest_mode.label(snap.settings.auto_organize),
                                    )
                                    .width(210.0)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(
                                            &mut state.dest_mode,
                                            DestinationMode::Auto,
                                            DestinationMode::Auto
                                                .label(snap.settings.auto_organize),
                                        );
                                        ui.selectable_value(
                                            &mut state.dest_mode,
                                            DestinationMode::Specific,
                                            DestinationMode::Specific
                                                .label(snap.settings.auto_organize),
                                        );
                                    });
                                if state.dest_mode == DestinationMode::Specific {
                                    ui.horizontal(|ui| {
                                        ui.add(
                                            egui::TextEdit::singleline(&mut state.dest_dir)
                                                .desired_width(286.0),
                                        );
                                        if ui.button("Browse…").clicked() {
                                            if let Some(folder) = pick_folder(&state.dest_dir) {
                                                state.dest_dir = folder;
                                            }
                                        }
                                    });
                                } else {
                                    let is_magnet = state
                                        .url
                                        .trim()
                                        .to_ascii_lowercase()
                                        .starts_with("magnet:");
                                    let preview_name = if !state.filename.trim().is_empty() {
                                        state.filename.trim().to_string()
                                    } else {
                                        guess_filename_from_url(state.url.trim())
                                            .unwrap_or_else(|| "download".to_string())
                                    };
                                    let resolved = resolve_download_folder(
                                        &snap.settings,
                                        if is_magnet {
                                            DownloadKind::Torrent
                                        } else {
                                            DownloadKind::Http
                                        },
                                        &preview_name,
                                        None,
                                    );
                                    let text = match &resolved.category_name {
                                        Some(category) => format!(
                                            "{}  ({category})",
                                            resolved.directory.display()
                                        ),
                                        None => resolved.directory.display().to_string(),
                                    };
                                    let path_resp = ui.add(
                                        egui::Label::new(
                                            RichText::new(&text)
                                                .size(12.0)
                                                .color(ui.visuals().weak_text_color()),
                                        )
                                        .truncate(),
                                    );
                                    path_resp.on_hover_text(&text);
                                }
                            });
                            ui.end_row();
                            ui.label("File name");
                            ui.add(
                                egui::TextEdit::singleline(&mut state.filename)
                                    .hint_text("Automatic (from server)")
                                    .desired_width(360.0),
                            );
                            ui.end_row();
                            ui.label("Queue");
                            queue_combo(ui, "add_url_queue", &snap.queues, &mut state.queue_id);
                            ui.end_row();
                        });
                    if let Some(err) = &state.error {
                        ui.add_space(4.0);
                        ui.label(RichText::new(err).color(RED).size(12.0));
                    }
                    ui.add_space(10.0);
                    // Mirror Add Links: in Specific folder mode the chosen folder is carried as the
                    // per-item override so magnets also honor it (torrent records only honor the
                    // per-item dest_dir, not the command-level folder).
                    let organize = state.dest_mode == DestinationMode::Auto;
                    let specific = state.dest_dir.trim().to_string();
                    let dest_error = if organize {
                        None
                    } else if specific.is_empty() {
                        Some("Choose a folder for Specific folder mode.".to_string())
                    } else if !Path::new(&specific).is_absolute() {
                        Some(
                            "Enter a full folder path for Specific folder mode (use Browse…)."
                                .to_string(),
                        )
                    } else {
                        None
                    };
                    ui.horizontal(|ui| {
                        let can_add = !state.url.trim().is_empty();
                        if ui
                            .add_enabled(can_add, primary_button("Download Now"))
                            .clicked()
                        {
                            let url = state.url.trim().to_string();
                            if !(url.starts_with("http://")
                                || url.starts_with("https://")
                                || url.starts_with("magnet:"))
                            {
                                state.error =
                                    Some("Enter an http://, https:// or magnet: link.".into());
                            } else if let Some(err) = dest_error.clone() {
                                state.error = Some(err);
                            } else {
                                let filename = state.filename.trim().to_string();
                                submit = Some((
                                    AddUrlItem {
                                        url,
                                        filename: if filename.is_empty() {
                                            None
                                        } else {
                                            Some(filename)
                                        },
                                        headers: Vec::new(),
                                        dest_dir: if organize {
                                            None
                                        } else {
                                            Some(specific.clone())
                                        },
                                    },
                                    true,
                                ));
                                close = true;
                            }
                        }
                        if ui
                            .add_enabled(can_add, egui::Button::new("Download Later"))
                            .clicked()
                        {
                            let url = state.url.trim().to_string();
                            if !(url.starts_with("http://")
                                || url.starts_with("https://")
                                || url.starts_with("magnet:"))
                            {
                                state.error =
                                    Some("Enter an http://, https:// or magnet: link.".into());
                            } else if let Some(err) = dest_error.clone() {
                                state.error = Some(err);
                            } else {
                                let filename = state.filename.trim().to_string();
                                submit = Some((
                                    AddUrlItem {
                                        url,
                                        filename: if filename.is_empty() {
                                            None
                                        } else {
                                            Some(filename)
                                        },
                                        headers: Vec::new(),
                                        dest_dir: if organize {
                                            None
                                        } else {
                                            Some(specific.clone())
                                        },
                                    },
                                    false,
                                ));
                                close = true;
                            }
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.button("Cancel").clicked() {
                                close = true;
                            }
                        });
                    });
                });
        }
        if let Some((item, start_now)) = submit {
            let organize = self.add_url.dest_mode == DestinationMode::Auto;
            let specific = self.add_url.dest_dir.trim().to_string();
            self.handle.send(Command::AddUrls {
                items: vec![item],
                dest_dir: if organize { None } else { Some(specific) },
                queue_id: Some(self.add_url.queue_id),
                start_now,
                organize,
            });
        }
        if close || !open {
            self.add_url.open = false;
        } else {
            self.add_url.open = open;
        }
    }

    fn show_add_links_dialog(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        self.pump_link_probes();
        if !self.links.open {
            return;
        }
        self.poll_link_probes();
        let mut action: Option<(Vec<AddUrlItem>, bool)> = None;
        let mut close = false;
        let mut do_parse = false;
        {
            let state = &mut self.links;
            let screen = ctx.content_rect();
            let dialog_width = (screen.width() - 48.0).clamp(380.0, 900.0);
            let body_max_height = (screen.height() - 110.0).max(220.0);
            let modal_response = egui::Modal::new(egui::Id::unique("add_links_modal")).show(
                ctx,
                |ui| {
                    ui.set_width(dialog_width);
                    ui.horizontal(|ui| {
                        ui.heading("Add Links");
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.button("✕").on_hover_text("Close").clicked() {
                                close = true;
                            }
                        });
                    });
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .id_salt("add_links_body")
                        .max_height(body_max_height)
                        .show(ui, |ui| {
                    ui.label(
                        RichText::new(
                            "Paste links below (or use “Copy all links” on a page, then open this window). Tick the files you want, then add them.",
                        )
                        .size(12.5)
                        .color(ui.visuals().weak_text_color()),
                    );
                    if !state.source_note.is_empty() {
                        ui.label(RichText::new(&state.source_note).size(12.0).color(ACCENT));
                    }
                    ui.add_space(4.0);
                    egui::ScrollArea::vertical()
                        .id_salt("add_links_text")
                        .max_height(52.0)
                        .show(ui, |ui| {
                            ui.add(
                                egui::TextEdit::multiline(&mut state.raw_text)
                                    .hint_text("https://site/episode-01.mkv\nhttps://site/episode-02.mkv")
                                    .desired_width(ui.available_width())
                                    .desired_rows(2),
                            );
                        });
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Find Links").clicked() {
                            do_parse = true;
                        }
                        if ui.button("Paste from clipboard").clicked() {
                            if let Ok(text) =
                                arboard::Clipboard::new().and_then(|mut cb| cb.get_text())
                            {
                                state.raw_text = text;
                                state.session_headers.clear();
                                state.session_headers_origin = None;
                                state.source_note = "From clipboard".to_string();
                                state.label_map.clear();
                                do_parse = true;
                            }
                        }
                        ui.label(
                            RichText::new(format!(
                                "{} link{} · {} selected",
                                state.candidates.len(),
                                if state.candidates.len() == 1 { "" } else { "s" },
                                state.candidates.iter().filter(|c| c.selected).count()
                            ))
                            .size(12.0)
                            .color(ui.visuals().weak_text_color()),
                        );
                    });
                    ui.add_space(3.0);

                    // Filter row.
                    ui.horizontal_wrapped(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut state.filter_text)
                                .hint_text("Filter by name or link")
                                .desired_width(220.0),
                        );
                        let mut extensions: Vec<String> = state
                            .candidates
                            .iter()
                            .map(candidate_ext)
                            .filter(|e| !e.is_empty())
                            .collect::<HashSet<_>>()
                            .into_iter()
                            .collect();
                        extensions.sort();
                        let selected_text = if state.ext_filter.is_empty() {
                            "All types".to_string()
                        } else {
                            format!(".{}", state.ext_filter)
                        };
                        egui::ComboBox::from_id_salt("links_ext_filter")
                            .selected_text(selected_text)
                            .width(105.0)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut state.ext_filter,
                                    String::new(),
                                    "All types",
                                );
                                for ext in extensions {
                                    ui.selectable_value(
                                        &mut state.ext_filter,
                                        ext.clone(),
                                        format!(".{ext}"),
                                    );
                                }
                            });
                        if ui.button("Select all filtered").clicked() {
                            let ext = state.ext_filter.clone();
                            let query = state.filter_text.trim().to_ascii_lowercase();
                            for c in state.candidates.iter_mut() {
                                if candidate_matches(c, &query, &ext) {
                                    c.selected = true;
                                }
                            }
                        }
                        if ui.button("Select none").clicked() {
                            for c in state.candidates.iter_mut() {
                                c.selected = false;
                            }
                        }
                    });
                    ui.add_space(3.0);

                    let query = state.filter_text.trim().to_ascii_lowercase();
                    let ext = state.ext_filter.clone();
                    let filtered: Vec<usize> = state
                        .candidates
                        .iter()
                        .enumerate()
                        .filter(|(_, c)| candidate_matches(c, &query, &ext))
                        .map(|(i, _)| i)
                        .collect();

                    let content_width = ui.available_width();
                    let row_h = 26.0;
                    let header_height = 22.0;
                    let max_height = 132.0;
                    let col_check = 24.0;
                    let show_folder = content_width >= 700.0;
                    let show_type = content_width >= 600.0;
                    let show_size = content_width >= 540.0;
                    let col_folder = if show_folder { 140.0 } else { 0.0 };
                    let col_type = if show_type { 56.0 } else { 0.0 };
                    let col_size = if show_size { 56.0 } else { 0.0 };
                    let col_status = if content_width >= 460.0 { 110.0 } else { 84.0 };
                    let col_name = (content_width
                        - col_check
                        - col_folder
                        - col_type
                        - col_size
                        - col_status
                        - 56.0)
                        .max(140.0);
                    ui.horizontal(|ui| {
                        ui.add_space(col_check + 8.0);
                        fixed_cell(ui, col_name, header_height, |ui| {
                            ui.label(RichText::new("Name").size(12.0).strong());
                        });
                        if show_folder {
                            fixed_cell(ui, col_folder, header_height, |ui| {
                                ui.label(RichText::new("Folder").size(12.0).strong());
                            });
                        }
                        if show_type {
                            fixed_cell(ui, col_type, header_height, |ui| {
                                ui.label(RichText::new("Type").size(12.0).strong());
                            });
                        }
                        if show_size {
                            fixed_cell(ui, col_size, header_height, |ui| {
                                ui.label(RichText::new("Size").size(12.0).strong());
                            });
                        }
                        fixed_cell(ui, col_status, header_height, |ui| {
                            ui.label(RichText::new("Status").size(12.0).strong());
                        });
                    });
                    ui.separator();
                    if filtered.is_empty() {
                        ui.add_space(18.0);
                        ui.vertical_centered(|ui| {
                            ui.label(
                                RichText::new(if state.raw_text.trim().is_empty() {
                                    "Paste links above and click Find Links."
                                } else if state.candidates.is_empty() {
                                    "No links found in that text."
                                } else {
                                    "No links match this filter."
                                })
                                .size(13.0)
                                .color(ui.visuals().weak_text_color()),
                            );
                        });
                        ui.add_space(18.0);
                    } else {
                        egui::ScrollArea::vertical()
                            .id_salt("add_links_rows")
                            .max_height(max_height)
                            .show_rows(ui, row_h, filtered.len(), |ui, range| {
                                for display_idx in range {
                                    let pos = filtered[display_idx];
                                    let shift = ui.input(|i| i.modifiers.shift);
                                    let (
                                        name,
                                        type_label,
                                        status_text_value,
                                        status_clone,
                                        size_opt,
                                        already_added,
                                        selected_now,
                                        hover_text,
                                        folder_label,
                                    ) = {
                                        let cand = &state.candidates[pos];
                                        let name = candidate_display_name(cand);
                                        let type_label = candidate_type_label(cand);
                                        let status_text_value = match &cand.status {
                                            ProbeStatus::Queued => "Waiting…".to_string(),
                                            ProbeStatus::Checking => "Checking…".to_string(),
                                            ProbeStatus::Ready(_) => "OK".to_string(),
                                            ProbeStatus::Failed(e) => {
                                                format!("Unavailable — {e}")
                                            }
                                            ProbeStatus::NotProbed => "Torrent".to_string(),
                                        };
                                        let folder_path = effective_link_folder(
                                            cand,
                                            &snap.settings,
                                            state.dest_mode,
                                            &state.specific_dir,
                                        );
                                        let folder_label = short_folder_label(
                                            &folder_path,
                                            &snap.settings.default_save_dir,
                                        );
                                        let mut hover_text = match &cand.label {
                                            Some(label) => {
                                                format!("{label}\n{}", cand.url)
                                            }
                                            None => cand.url.clone(),
                                        };
                                        hover_text.push_str(&format!(
                                            "\nFolder: {}",
                                            folder_path.display()
                                        ));
                                        (
                                            name,
                                            type_label,
                                            status_text_value,
                                            cand.status.clone(),
                                            cand.size,
                                            cand.already_added,
                                            cand.selected,
                                            hover_text,
                                            folder_label,
                                        )
                                    };
                                    ui.horizontal(|ui| {
                                        let mut checked = selected_now;
                                        let cb = fixed_cell(ui, col_check, row_h, |ui| {
                                            ui.add(egui::Checkbox::without_text(&mut checked))
                                        });
                                        if cb.inner.changed() {
                                            apply_link_toggle(
                                                &mut state.candidates,
                                                &mut state.last_clicked,
                                                filtered.as_slice(),
                                                pos,
                                                checked,
                                                shift,
                                            );
                                        }
                                        let name_text = if already_added {
                                            format!("{name}  (already added)")
                                        } else {
                                            name
                                        };
                                        let label_resp = fixed_cell(ui, col_name, row_h, |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(name_text).size(12.5),
                                                )
                                                .truncate()
                                                .sense(Sense::click()),
                                            )
                                        })
                                        .inner;
                                        if label_resp.clicked() {
                                            let new_val = !state.candidates[pos].selected;
                                            apply_link_toggle(
                                                &mut state.candidates,
                                                &mut state.last_clicked,
                                                filtered.as_slice(),
                                                pos,
                                                new_val,
                                                shift,
                                            );
                                        }
                                        label_resp.on_hover_text(hover_text);
                                        if show_folder {
                                            fixed_cell(ui, col_folder, row_h, |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(folder_label)
                                                            .size(11.5)
                                                            .color(ui.visuals().hyperlink_color),
                                                    )
                                                    .truncate(),
                                                );
                                            });
                                        }
                                        if show_type {
                                            fixed_cell(ui, col_type, row_h, |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(type_label).size(12.0),
                                                    )
                                                    .truncate(),
                                                );
                                            });
                                        }
                                        if show_size {
                                            fixed_cell(ui, col_size, row_h, |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(format_size_opt(size_opt))
                                                            .size(12.0),
                                                    )
                                                    .truncate(),
                                                );
                                            });
                                        }
                                        let status_color = match &status_clone {
                                            ProbeStatus::Failed(_) => RED,
                                            ProbeStatus::Ready(_) => GREEN,
                                            ProbeStatus::NotProbed => ACCENT,
                                            _ => ui.visuals().weak_text_color(),
                                        };
                                        fixed_cell(ui, col_status, row_h, |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(status_text_value)
                                                        .size(12.0)
                                                        .color(status_color),
                                                )
                                                .truncate(),
                                            );
                                        });
                                    });
                                    ui.separator();
                                }
                            });
                    }

                    ui.add_space(3.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Save to");
                        egui::ComboBox::from_id_salt("links_dest_mode")
                            .selected_text(state.dest_mode.label(snap.settings.auto_organize))
                            .width(180.0)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut state.dest_mode,
                                    DestinationMode::Auto,
                                    DestinationMode::Auto.label(snap.settings.auto_organize),
                                );
                                ui.selectable_value(
                                    &mut state.dest_mode,
                                    DestinationMode::Specific,
                                    DestinationMode::Specific.label(snap.settings.auto_organize),
                                );
                            });
                        if ui
                            .button("Select folder…")
                            .on_hover_text("Choose the destination folder for all selected links")
                            .clicked()
                        {
                            let initial = if state.specific_dir.trim().is_empty() {
                                snap.settings.default_save_dir.clone()
                            } else {
                                state.specific_dir.clone()
                            };
                            if let Some(folder) = pick_folder(&initial) {
                                state.specific_dir = folder;
                                state.dest_mode = DestinationMode::Specific;
                            }
                        }
                        if state.dest_mode == DestinationMode::Specific {
                            let selected = state.specific_dir.trim().to_string();
                            if selected.is_empty() {
                                ui.label(
                                    RichText::new("No folder selected").size(11.5).color(RED),
                                );
                            } else {
                                let resp = ui.add(
                                    egui::Label::new(
                                        RichText::new(&selected)
                                            .size(11.5)
                                            .color(ui.visuals().hyperlink_color),
                                    )
                                    .truncate(),
                                );
                                resp.on_hover_text(&selected);
                            }
                        } else {
                            let root = snap.settings.default_save_dir.trim();
                            let torrent_dir = torrent_default_dir(&snap.settings);
                            let caption = if snap.settings.auto_organize {
                                format!(
                                    "Category folders under {root} · Torrents under {torrent_dir}"
                                )
                            } else {
                                format!("Files to {root} · Torrents under {torrent_dir}")
                            };
                            let resp = ui.add(
                                egui::Label::new(
                                    RichText::new(&caption)
                                        .size(11.5)
                                        .color(ui.visuals().weak_text_color()),
                                )
                                .truncate(),
                            );
                            resp.on_hover_text(&caption);
                        }
                        ui.label("Queue");
                        queue_combo(ui, "add_links_queue", &snap.queues, &mut state.queue_id);
                    });
                    ui.add_space(3.0);
                    let selected_count = state.candidates.iter().filter(|c| c.selected).count();
                    let queued_probes = state.probe_queue.len() + state.in_flight.len();
                    let dest_error = if state.dest_mode == DestinationMode::Specific {
                        let dir = state.specific_dir.trim();
                        if dir.is_empty() {
                            Some("Choose a folder for Specific folder mode.".to_string())
                        } else if !Path::new(dir).is_absolute() {
                            Some(
                                "Enter a full folder path for Specific folder mode (use Select folder…)."
                                    .to_string(),
                            )
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some(err) = &state.error {
                        ui.label(RichText::new(err).color(RED).size(12.0));
                    }
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add_enabled(
                                selected_count > 0,
                                primary_button(&format!(
                                    "Download Selected ({selected_count})"
                                )),
                            )
                            .clicked()
                        {
                            if let Some(err) = dest_error.clone() {
                                state.error = Some(err);
                            } else {
                                action = Some((
                                    collect_selected(
                                        &state.candidates,
                                        &state.session_headers,
                                        state.session_headers_origin.as_deref(),
                                        &snap.settings,
                                        state.dest_mode,
                                        &state.specific_dir,
                                    ),
                                    true,
                                ));
                                close = true;
                            }
                        }
                        if ui
                            .add_enabled(selected_count > 0, egui::Button::new("Download Later"))
                            .clicked()
                        {
                            if let Some(err) = dest_error.clone() {
                                state.error = Some(err);
                            } else {
                                action = Some((
                                    collect_selected(
                                        &state.candidates,
                                        &state.session_headers,
                                        state.session_headers_origin.as_deref(),
                                        &snap.settings,
                                        state.dest_mode,
                                        &state.specific_dir,
                                    ),
                                    false,
                                ));
                                close = true;
                            }
                        }
                        if queued_probes > 0 {
                            ui.add(egui::Spinner::new().size(14.0));
                            ui.label(
                                RichText::new(format!(
                                    "Checking {queued_probes} link{}…",
                                    if queued_probes == 1 { "" } else { "s" }
                                ))
                                .size(12.0)
                                .color(ui.visuals().weak_text_color()),
                            );
                        }
                        if ui.button("Close").clicked() {
                            close = true;
                        }
                    });
                        });
                },
            );
            if modal_response.should_close() {
                close = true;
            }
        }
        if do_parse {
            self.start_link_parse(snap);
        }
        if let Some((items, start_now)) = action {
            let organize = self.links.dest_mode == DestinationMode::Auto;
            let specific = self.links.specific_dir.trim().to_string();
            self.handle.send(Command::AddUrls {
                items,
                dest_dir: if organize { None } else { Some(specific) },
                queue_id: Some(self.links.queue_id),
                start_now,
                organize,
            });
        }
        if close {
            self.links.open = false;
            self.links.probe_queue.clear();
            self.links.in_flight.clear();
        }
    }

    fn show_torrent_dialog(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        if !self.torrent.open {
            return;
        }
        // Pick up an asynchronous metadata preview result.
        if self.torrent.loading {
            if let Some(preview_ui) = &snap.torrent_preview {
                if preview_ui.token == self.torrent.token && !preview_ui.loading {
                    self.torrent.loading = false;
                    match preview_ui.result.clone() {
                        Some(Ok(preview)) => {
                            self.torrent.selected = preview.files.iter().map(|f| f.index).collect();
                            self.torrent.preview = Some(preview);
                            self.torrent.error = None;
                            self.torrent.conflicts.clear();
                            self.torrent.pending_submit = None;
                        }
                        Some(Err(e)) => {
                            self.torrent.error = Some(e);
                            self.torrent.preview = None;
                        }
                        None => {}
                    }
                }
            }
        }
        let mut open = self.torrent.open;
        let mut close = false;
        let mut want_load = false;
        let mut submit: Option<TorrentSubmit> = None;
        let size = responsive_dialog_size(ctx, 660.0, 520.0, 500.0, 340.0);
        {
            let state = &mut self.torrent;
            egui::Window::new("Add Torrent")
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_size([size.width, size.height])
                .min_size([size.min_width, size.min_height])
                .max_size([size.max_width, size.max_height])
                .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    let scroll_h = (ui
                        .available_height()
                        .min(size.max_height)
                        - 48.0)
                        .max(160.0);
                    egui::ScrollArea::vertical()
                        .id_salt("torrent_form_scroll")
                        .max_height(scroll_h)
                        .show(ui, |ui| {
                    ui.label(
                        RichText::new(
                            "Paste a magnet link, a .torrent URL, or a path to a local .torrent file. You can also drop a .torrent file onto the window.",
                        )
                        .size(12.5)
                        .color(ui.visuals().weak_text_color()),
                    );
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut state.source_text)
                                .hint_text("magnet:?xt=urn:btih:…  or  C:\\Downloads\\file.torrent")
                                .desired_width((ui.available_width() - 86.0).max(180.0)),
                        );
                        if ui.button("Paste").clicked() {
                            if let Ok(text) = arboard::Clipboard::new().and_then(|mut cb| cb.get_text()) {
                                state.source_text = text.trim().to_string();
                            }
                        }
                    });
                    let dest_before = state.dest_dir.clone();
                    egui::Grid::new("torrent_dest_grid")
                        .num_columns(2)
                        .spacing([10.0, 7.0])
                        .show(ui, |ui| {
                            ui.label("Save to");
                            ui.vertical(|ui| {
                                let edit_w = (ui.available_width() - 190.0).clamp(160.0, 360.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.add(
                                        egui::TextEdit::singleline(&mut state.dest_dir)
                                            .desired_width(edit_w),
                                    );
                                    if ui.button("Browse…").clicked() {
                                        if let Some(folder) = pick_folder(&state.dest_dir) {
                                            state.dest_dir = folder;
                                        }
                                    }
                                    if ui
                                        .button("Default Torrents")
                                        .on_hover_text("Use the Torrents folder under your downloads root")
                                        .clicked()
                                    {
                                        state.dest_dir = torrent_default_dir(&snap.settings);
                                    }
                                });
                                ui.label(
                                    RichText::new(format!(
                                        "Torrents default to {}",
                                        torrent_default_dir(&snap.settings)
                                    ))
                                    .size(11.5)
                                    .color(ui.visuals().weak_text_color()),
                                );
                            });
                            ui.end_row();
                            ui.label("Queue");
                            queue_combo(ui, "torrent_queue", &snap.queues, &mut state.queue_id);
                            ui.end_row();
                        });
                    if state.dest_dir != dest_before {
                        state.conflicts.clear();
                        state.pending_submit = None;
                    }
                    ui.add_space(6.0);
                    // A prominent load button avoids relying on Enter in the single-line field.
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(!state.loading, primary_button("Fetch File List"))
                            .clicked()
                        {
                            want_load = true;
                        }
                        ui.label(
                            RichText::new("Flit reads the torrent's file list without starting the download.")
                                .size(11.5)
                                .color(ui.visuals().weak_text_color()),
                        );
                    });
                    if state.loading {
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.add(egui::Spinner::new().size(16.0));
                            ui.label("Fetching torrent metadata…");
                        });
                    }
                    if let Some(err) = &state.error {
                        ui.add_space(6.0);
                        ui.label(RichText::new(err).color(RED));
                    }
                    if let Some(preview) = &state.preview {
                        ui.add_space(8.0);
                        ui.separator();
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&preview.name).size(16.0).strong());
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "{} · {} files",
                                        format_size_opt(Some(preview.total_bytes)),
                                        preview.files.len()
                                    ))
                                    .size(12.0)
                                    .color(ui.visuals().weak_text_color()),
                                );
                            });
                        });
                        ui.horizontal(|ui| {
                            if ui.button("Select all").clicked() {
                                state.selected = preview.files.iter().map(|f| f.index).collect();
                                state.conflicts.clear();
                                state.pending_submit = None;
                            }
                            if ui.button("Select none").clicked() {
                                state.selected.clear();
                                state.conflicts.clear();
                                state.pending_submit = None;
                            }
                            ui.label(
                                RichText::new(format!("{} of {} selected", state.selected.len(), preview.files.len()))
                                    .size(12.0)
                                    .color(ui.visuals().weak_text_color()),
                            );
                        });
                        ui.add_space(4.0);
                        egui::ScrollArea::vertical()
                            .id_salt("torrent_files")
                            .min_scrolled_height(140.0)
                            .max_height(180.0)
                            .show(ui, |ui| {
                                for file in &preview.files {
                                    ui.horizontal(|ui| {
                                        let mut checked = state.selected.contains(&file.index);
                                        if ui.checkbox(&mut checked, "").changed() {
                                            state.conflicts.clear();
                                            state.pending_submit = None;
                                            if checked {
                                                state.selected.insert(file.index);
                                            } else {
                                                state.selected.remove(&file.index);
                                            }
                                        }
                                        ui.add(
                                            egui::Label::new(RichText::new(&file.name).size(12.5))
                                                .truncate(),
                                        );
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            ui.label(
                                                RichText::new(format_size_opt(Some(file.length)))
                                                    .size(12.0)
                                                    .color(ui.visuals().weak_text_color()),
                                            );
                                        });
                                    });
                                }
                            });
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            let can_add = !state.selected.is_empty();
                            if ui
                                .add_enabled(can_add, primary_button(&format!("Download Selected ({})", state.selected.len())))
                                .clicked()
                            {
                                let dest = state.dest_dir.trim().to_string();
                                if dest.is_empty() || !Path::new(&dest).is_absolute() {
                                    state.error = Some(
                                        "Enter a full folder path for this torrent (use Browse…)."
                                            .into(),
                                    );
                                } else if let Some(input) = state.input.clone() {
                                    let selected_files = if state.selected.len() == preview.files.len() {
                                        None
                                    } else {
                                        let mut list: Vec<usize> = state.selected.iter().copied().collect();
                                        list.sort_unstable();
                                        Some(list)
                                    };
                                    let conflicts = existing_output_files(
                                        preview,
                                        Path::new(&dest),
                                        selected_files.as_deref(),
                                    );
                                    if conflicts.is_empty() {
                                        submit = Some(TorrentSubmit {
                                            input,
                                            selected_files,
                                            filename: Some(preview.name.clone()),
                                            start_now: true,
                                            overwrite_existing: false,
                                        });
                                        close = true;
                                    } else {
                                        state.conflicts = conflicts;
                                        state.pending_submit = Some(TorrentSubmit {
                                            input,
                                            selected_files,
                                            filename: Some(preview.name.clone()),
                                            start_now: true,
                                            overwrite_existing: true,
                                        });
                                    }
                                }
                            }
                            if ui
                                .add_enabled(can_add, egui::Button::new("Download Later"))
                                .clicked()
                            {
                                let dest = state.dest_dir.trim().to_string();
                                if dest.is_empty() || !Path::new(&dest).is_absolute() {
                                    state.error = Some(
                                        "Enter a full folder path for this torrent (use Browse…)."
                                            .into(),
                                    );
                                } else if let Some(input) = state.input.clone() {
                                    let selected_files = if state.selected.len() == preview.files.len() {
                                        None
                                    } else {
                                        let mut list: Vec<usize> = state.selected.iter().copied().collect();
                                        list.sort_unstable();
                                        Some(list)
                                    };
                                    let conflicts = existing_output_files(
                                        preview,
                                        Path::new(&dest),
                                        selected_files.as_deref(),
                                    );
                                    if conflicts.is_empty() {
                                        submit = Some(TorrentSubmit {
                                            input,
                                            selected_files,
                                            filename: Some(preview.name.clone()),
                                            start_now: false,
                                            overwrite_existing: false,
                                        });
                                        close = true;
                                    } else {
                                        state.conflicts = conflicts;
                                        state.pending_submit = Some(TorrentSubmit {
                                            input,
                                            selected_files,
                                            filename: Some(preview.name.clone()),
                                            start_now: false,
                                            overwrite_existing: true,
                                        });
                                    }
                                }
                            }
                        });
                        if !state.conflicts.is_empty() {
                            ui.add_space(8.0);
                            ui.separator();
                            ui.label(
                                RichText::new(format!(
                                    "These files already exist in {}:",
                                    state.dest_dir.trim()
                                ))
                                .color(RED)
                                .strong(),
                            );
                            for path in state.conflicts.iter().take(8) {
                                ui.label(
                                    RichText::new(format!("  {}", path.display()))
                                        .size(11.5)
                                        .color(RED),
                                );
                            }
                            if state.conflicts.len() > 8 {
                                ui.label(
                                    RichText::new(format!(
                                        "  … and {} more",
                                        state.conflicts.len() - 8
                                    ))
                                    .size(11.5)
                                    .color(RED),
                                );
                            }
                            ui.label(
                                RichText::new(
                                    "Flit won't overwrite them unless you confirm. Change the folder above, or overwrite them explicitly.",
                                )
                                .size(11.5)
                                .color(ui.visuals().weak_text_color()),
                            );
                            ui.horizontal(|ui| {
                                if ui
                                    .add(egui::Button::new("Overwrite existing files").fill(RED))
                                    .clicked()
                                {
                                    if let Some(pending) = state.pending_submit.take() {
                                        submit = Some(pending);
                                        close = true;
                                    }
                                }
                                if ui.button("Cancel").clicked() {
                                    state.conflicts.clear();
                                    state.pending_submit = None;
                                }
                            });
                        }
                    }
                        });
                    ui.add_space(6.0);
                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.button("Close").clicked() {
                                close = true;
                            }
                        });
                    });
                });
        }
        if want_load {
            self.submit_torrent_preview();
        }
        if let Some(submit) = submit {
            self.handle.send(Command::AddTorrent {
                input: submit.input,
                output_dir: Some(self.torrent.dest_dir.trim().to_string()),
                queue_id: Some(self.torrent.queue_id),
                selected_files: submit.selected_files,
                filename: submit.filename,
                start_now: submit.start_now,
                overwrite_existing: submit.overwrite_existing,
            });
        }
        if close || !open {
            self.torrent.open = false;
        } else {
            self.torrent.open = open;
        }
    }

    fn show_delete_confirm(&mut self, ctx: &egui::Context) {
        let Some(confirm) = &mut self.delete_confirm else {
            return;
        };
        let mut do_delete = false;
        let mut cancel = false;
        let size = responsive_dialog_size(ctx, 440.0, 180.0, 380.0, 140.0);
        egui::Window::new("Remove download")
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .default_width(size.width)
            .min_width(size.min_width)
            .max_width(size.max_width)
            .max_height(size.max_height)
            .show(ctx, |ui| {
                ui.add(
                    egui::Label::new(format!("Remove “{}” from the list?", confirm.filename))
                        .wrap(),
                );
                ui.add_space(6.0);
                ui.checkbox(
                    &mut confirm.delete_file,
                    "Also delete the downloaded file(s) from disk",
                );
                ui.add_space(10.0);
                ui.horizontal_wrapped(|ui| {
                    if ui.add(egui::Button::new("Remove").fill(RED)).clicked() {
                        do_delete = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        if do_delete {
            let confirm = self.delete_confirm.take().unwrap();
            self.handle.send(Command::RemoveDownload {
                id: confirm.id,
                delete_file: confirm.delete_file,
            });
            if self.selected == Some(confirm.id) {
                self.selected = None;
            }
            if self.detail_id == Some(confirm.id) {
                self.detail_id = None;
            }
        } else if cancel {
            self.delete_confirm = None;
        }
    }

    fn show_conflict_window(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        let still_pending: HashSet<Uuid> = snap
            .downloads
            .iter()
            .filter(|d| d.record.status == DownloadStatus::NeedsDecision)
            .map(|d| d.record.id)
            .collect();
        self.conflict_dismissed
            .retain(|id| still_pending.contains(id));
        let Some(d) = snap.downloads.iter().find(|d| {
            d.record.status == DownloadStatus::NeedsDecision
                && !self.conflict_dismissed.contains(&d.record.id)
        }) else {
            return;
        };
        let id = d.record.id;
        let rec = d.record.clone();
        let mut open = true;
        let mut dismiss = false;
        let mut command: Option<Command> = None;
        let size = responsive_dialog_size(ctx, 500.0, 320.0, 400.0, 220.0);
        egui::Window::new("File already exists")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .default_width(size.width)
            .min_width(size.min_width)
            .max_width(size.max_width)
            .max_height(size.max_height)
            .show(ctx, |ui| {
                let scroll_h = (ui.available_height().min(size.max_height) - 16.0).max(140.0);
                egui::ScrollArea::vertical()
                    .id_salt("conflict_body")
                    .max_height(scroll_h)
                    .show(ui, |ui| {
                ui.add(egui::Label::new(RichText::new(display_name(&rec)).size(15.5).strong()).wrap());
                ui.add_space(2.0);
                if rec.kind == DownloadKind::Torrent {
                    ui.add(egui::Label::new(
                        RichText::new(format!(
                            "Some files in this torrent already exist in {}:",
                            rec.save_dir
                        ))
                        .size(12.0),
                    ).wrap());
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add(egui::Button::new("Overwrite existing files").fill(RED))
                            .clicked()
                        {
                            command = Some(Command::ResolveConflict {
                                id,
                                resolution: ConflictResolution::Overwrite,
                            });
                        }
                        if ui
                            .button("Change folder…")
                            .on_hover_text("Choose a different destination folder for this torrent")
                            .clicked()
                        {
                            if let Some(folder) = pick_folder(&rec.save_dir) {
                                command = Some(Command::ChangeDownloadFolder { id, folder });
                            }
                        }
                        if ui.button("Decide later").clicked() {
                            dismiss = true;
                        }
                    });
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(
                            "Flit will not overwrite existing files unless you confirm.",
                        )
                        .size(11.5)
                        .color(ui.visuals().weak_text_color()),
                    );
                    if let Some(err) = &rec.error {
                        egui::ScrollArea::vertical()
                            .id_salt("torrent_conflict_files")
                            .max_height(120.0)
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(err)
                                        .size(11.0)
                                        .color(ui.visuals().weak_text_color()),
                                );
                            });
                    }
                } else {
                    let dir = Path::new(&rec.save_dir);
                    let keep_both = next_available_filename(dir, &rec.filename);
                    let existing = dir.join(&rec.filename);
                    let text = if rec.conflict_complete {
                        format!(
                            "“{}” finished downloading, but a file with that name already exists.",
                            rec.filename
                        )
                    } else {
                        format!("A file named “{}” already exists.", rec.filename)
                    };
                    ui.label(RichText::new(text).size(12.0));
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add(egui::Button::new("Overwrite existing").fill(RED))
                            .clicked()
                        {
                            command = Some(Command::ResolveConflict {
                                id,
                                resolution: ConflictResolution::Overwrite,
                            });
                        }
                        if ui
                            .add(primary_button("Keep both"))
                            .on_hover_text("Save alongside the existing file with a numbered name")
                            .clicked()
                        {
                            command = Some(Command::ResolveConflict {
                                id,
                                resolution: ConflictResolution::KeepBoth,
                            });
                        }
                        if ui.button("Decide later").clicked() {
                            dismiss = true;
                        }
                    });
                    ui.add_space(6.0);
                    ui.add(egui::Label::new(
                        RichText::new(format!("Existing file: {}", existing.display()))
                            .size(11.0)
                            .color(ui.visuals().weak_text_color()),
                    ).wrap());
                    ui.add(egui::Label::new(
                        RichText::new(format!(
                            "Keep both saves as: {}",
                            dir.join(&keep_both).display()
                        ))
                        .size(11.0)
                        .color(ui.visuals().weak_text_color()),
                    ).wrap());
                    ui.add(egui::Label::new(
                        RichText::new(
                            "Overwrite replaces the existing file only after your download is complete.",
                        )
                        .size(11.0)
                        .color(ui.visuals().weak_text_color()),
                    ).wrap());
                }
                    });
            });
        if let Some(command) = command {
            self.conflict_dismissed.remove(&id);
            self.handle.send(command);
        }
        if dismiss || !open {
            self.conflict_dismissed.insert(id);
        }
    }

    fn show_details_window(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        let Some(id) = self.detail_id else {
            return;
        };
        let Some(d) = snap.downloads.iter().find(|d| d.record.id == id) else {
            self.detail_id = None;
            return;
        };
        if self.detail_limit_for != Some(id) {
            self.detail_limit_kbps = "0".to_string();
            self.detail_limit_for = Some(id);
        }
        let mut open = true;
        let mut close = false;
        let desired = if d.record.kind == DownloadKind::Torrent {
            (640.0, 560.0)
        } else {
            (560.0, 480.0)
        };
        let size = responsive_dialog_size(ctx, desired.0, desired.1, 440.0, 320.0);
        egui::Window::new("Download details")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size([size.width, size.height])
            .min_size([size.min_width, size.min_height])
            .max_size([size.max_width, size.max_height])
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                let avail_h = ui.available_height();
                let inner_h = if avail_h.is_finite() && avail_h > 0.0 {
                    avail_h.min(size.max_height)
                } else {
                    (size.height - 40.0).max(160.0)
                };
                let body_h = (inner_h - 50.0).max(150.0);
                egui::ScrollArea::vertical()
                    .id_salt("details_body")
                    .max_height(body_h)
                    .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(display_name(&d.record)).size(17.0).strong());
                    let (text, color) = status_text(&d.record, d.seeding, d.manual_paused);
                    let (text, color) = if d.record.kind == DownloadKind::Torrent
                        && d.record.status != DownloadStatus::Completed
                        && d.torrent.as_ref().is_some_and(|t| {
                            !t.files.is_empty()
                                && t.only_files
                                    .as_ref()
                                    .is_some_and(|files| files.is_empty())
                        })
                    {
                        ("No files selected", AMBER)
                    } else {
                        (text, color)
                    };
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new(text).color(color).strong());
                    });
                });
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(&d.record.url)
                            .size(12.0)
                            .color(ui.visuals().weak_text_color()),
                    );
                    if ui.small_button("Copy").clicked() {
                        ui.ctx().copy_text(d.record.url.clone());
                    }
                });
                ui.add_space(8.0);
                let frac = d.record.progress_fraction();
                if let Some(frac) = frac {
                    ui.add(
                        egui::ProgressBar::new(frac)
                            .desired_width(ui.available_width())
                            .show_percentage(),
                    );
                    ui.add_space(6.0);
                }
                egui::Grid::new("details_grid")
                    .num_columns(2)
                    .spacing([14.0, 5.0])
                    .show(ui, |ui| {
                        ui.label(RichText::new("Downloaded").color(ui.visuals().weak_text_color()));
                        ui.label(format!(
                            "{} of {}",
                            format_size(d.record.downloaded),
                            format_size_opt(d.record.size)
                        ));
                        ui.end_row();
                        ui.label(RichText::new("Speed").color(ui.visuals().weak_text_color()));
                        ui.label(format_speed(d.speed_bps));
                        ui.end_row();
                        ui.label(RichText::new("Saved to").color(ui.visuals().weak_text_color()));
                        ui.label(d.record.final_path.clone().unwrap_or_else(|| {
                            format!("{}\\{}", d.record.save_dir, d.record.filename)
                        }));
                        ui.end_row();
                        ui.label(RichText::new("Added").color(ui.visuals().weak_text_color()));
                        ui.label(format_local_timestamp(d.record.added_at, true));
                        ui.end_row();
                        ui.label(RichText::new("Started").color(ui.visuals().weak_text_color()));
                        ui.label(
                            d.record
                                .started_at
                                .map(|ts| format_local_timestamp(ts, true))
                                .unwrap_or_else(|| "—".to_string()),
                        );
                        ui.end_row();
                        ui.label(RichText::new("Finished").color(ui.visuals().weak_text_color()));
                        ui.label(
                            d.record
                                .finished_at
                                .map(|ts| format_local_timestamp(ts, true))
                                .unwrap_or_else(|| "—".to_string()),
                        );
                        ui.end_row();
                        ui.label(RichText::new("Queue").color(ui.visuals().weak_text_color()));
                        ui.label(
                            snap.queues
                                .iter()
                                .find(|q| q.id == d.record.queue_id)
                                .map(|q| q.name.clone())
                                .unwrap_or_default(),
                        );
                        ui.end_row();
                        if d.record.kind == DownloadKind::Torrent {
                            if let Some(t) = &d.torrent {
                                ui.label(
                                    RichText::new("Torrent").color(ui.visuals().weak_text_color()),
                                );
                                ui.label(format!(
                                    "{} · ratio {:.2} · uploaded {}",
                                    t.state,
                                    t.ratio(),
                                    format_size(t.uploaded_bytes)
                                ));
                                ui.end_row();
                            }
                        } else {
                            ui.label(
                                RichText::new("Connections").color(ui.visuals().weak_text_color()),
                            );
                            ui.label(format!(
                                "{}",
                                d.record
                                    .connections
                                    .unwrap_or(snap.settings.default_connections)
                            ));
                            ui.end_row();
                            ui.label(
                                RichText::new("Resumable").color(ui.visuals().weak_text_color()),
                            );
                            let resumable = d
                                .record
                                .resume
                                .as_ref()
                                .map(|r| r.probe.resumable)
                                .unwrap_or(false);
                            ui.label(if resumable {
                                "Yes"
                            } else {
                                "No / not yet known"
                            });
                            ui.end_row();
                        }
                        if let Some(err) = &d.record.error {
                            ui.label(RichText::new("Error").color(ui.visuals().weak_text_color()));
                            ui.label(RichText::new(err).color(RED));
                            ui.end_row();
                        }
                    });
                if d.record.kind == DownloadKind::Http && !d.segments.is_empty() {
                    ui.add_space(8.0);
                    ui.label(RichText::new("Connections").size(13.0).strong());
                    let total = d.record.size.unwrap_or(0).max(1) as f32;
                    let desired = Vec2::new(ui.available_width().min(520.0), 20.0);
                    let (rect, _) = ui.allocate_exact_size(desired, Sense::hover());
                    let painter = ui.painter();
                    painter.rect_filled(rect, 4.0, ui.visuals().extreme_bg_color);
                    for seg in &d.segments {
                        let x0 = rect.left() + rect.width() * (seg.start as f32 / total);
                        let x1 = rect.left() + rect.width() * (seg.end as f32 / total);
                        let done_frac = if seg.end > seg.start {
                            (seg.position.saturating_sub(seg.start) as f32)
                                / ((seg.end - seg.start) as f32)
                        } else {
                            0.0
                        };
                        let done_x = x0 + (x1 - x0) * done_frac.clamp(0.0, 1.0);
                        painter.rect_filled(
                            egui::Rect::from_min_max(
                                egui::pos2(x0, rect.top()),
                                egui::pos2(done_x, rect.bottom()),
                            ),
                            0.0,
                            ACCENT,
                        );
                        painter.rect_stroke(
                            egui::Rect::from_min_max(
                                egui::pos2(x0, rect.top()),
                                egui::pos2(x1, rect.bottom()),
                            ),
                            0.0,
                            Stroke::new(1.0, ui.visuals().weak_text_color()),
                            egui::StrokeKind::Inside,
                        );
                    }
                    ui.add_space(4.0);
                    egui::Grid::new("segments_grid")
                        .num_columns(3)
                        .spacing([12.0, 2.0])
                        .show(ui, |ui| {
                            ui.label(RichText::new("#").size(11.5).strong());
                            ui.label(RichText::new("Range").size(11.5).strong());
                            ui.label(RichText::new("Done").size(11.5).strong());
                            ui.end_row();
                            for (i, seg) in d.segments.iter().enumerate().take(32) {
                                ui.label(RichText::new(format!("{}", i + 1)).size(11.5));
                                ui.label(
                                    RichText::new(format!(
                                        "{} – {}",
                                        format_size(seg.start),
                                        format_size(seg.end)
                                    ))
                                    .size(11.5),
                                );
                                let done = if seg.end > seg.start {
                                    (seg.position.saturating_sub(seg.start) as f32)
                                        / ((seg.end - seg.start) as f32)
                                } else {
                                    0.0
                                };
                                ui.label(RichText::new(format!("{:.0}%", done * 100.0)).size(11.5));
                                ui.end_row();
                            }
                        });
                }
                if d.record.kind == DownloadKind::Torrent {
                    if let Some(t) = &d.torrent {
                        ui.add_space(8.0);
                        ui.label(RichText::new("Torrent files").size(13.0).strong());
                        if t.files.is_empty() {
                            ui.horizontal(|ui| {
                                ui.add(egui::Spinner::new().size(14.0));
                                ui.label(
                                    RichText::new("Waiting for torrent metadata…")
                                        .size(12.0)
                                        .color(ui.visuals().weak_text_color()),
                                );
                            });
                        } else {
                            let file_count = t.files.len();
                            let selected: HashSet<usize> = match &t.only_files {
                                None => (0..file_count).collect(),
                                Some(list) => list.iter().copied().collect(),
                            };
                            let completed = t
                                .files
                                .iter()
                                .enumerate()
                                .filter(|(index, file)| {
                                    let done = t.file_progress.get(*index).copied().unwrap_or(0);
                                    done >= file.length
                                })
                                .count();
                            ui.label(
                                RichText::new(format!(
                                    "{} of {} files selected · {} complete",
                                    selected.len(),
                                    file_count,
                                    completed
                                ))
                                .size(11.5)
                                .color(ui.visuals().weak_text_color()),
                            );
                            ui.add_space(4.0);
                            let min_list_h =
                                ((t.files.len() as f32 * 30.0) + 30.0).clamp(64.0, 180.0);
                            egui::ScrollArea::both()
                                .id_salt("details_torrent_files")
                                .min_scrolled_height(min_list_h)
                                .max_height(230.0)
                                .show(ui, |ui| {
                                    egui::Grid::new("details_torrent_files_grid")
                                        .num_columns(5)
                                        .spacing([10.0, 5.0])
                                        .striped(true)
                                        .show(ui, |ui| {
                                            ui.label(RichText::new("Download").size(11.0).strong());
                                            ui.label(RichText::new("Name").size(11.0).strong());
                                            ui.label(RichText::new("Size").size(11.0).strong());
                                            ui.label(RichText::new("Progress").size(11.0).strong());
                                            ui.label(RichText::new("Status").size(11.0).strong());
                                            ui.end_row();
                                            for (index, file) in t.files.iter().enumerate() {
                                                let done = t.file_progress.get(index).copied().unwrap_or(0);
                                                let is_complete = done >= file.length;
                                                let is_selected = selected.contains(&index);
                                                let mut checked = is_selected;
                                                let can_toggle = !d.torrent_files_updating
                                                    && t.state != "initializing"
                                                    && t.state != "error";
                                                if ui
                                                    .add_enabled(
                                                        can_toggle,
                                                        egui::Checkbox::without_text(&mut checked),
                                                    )
                                                    .on_hover_text(if !can_toggle {
                                                        "Waiting for the torrent engine before changing files"
                                                    } else if checked {
                                                        "Download this file (uncheck to skip it)"
                                                    } else {
                                                        "Check to download this file"
                                                    })
                                                    .changed()
                                                {
                                                    self.handle.send(Command::SetTorrentFileEnabled {
                                                        id: d.record.id,
                                                        file_index: index,
                                                        enabled: checked,
                                                    });
                                                }
                                                let name_resp = ui.add(
                                                    egui::Label::new(
                                                        RichText::new(&file.name).size(12.0),
                                                    )
                                                    .truncate(),
                                                );
                                                name_resp.on_hover_text(&file.name);
                                                ui.label(format_size(file.length));
                                                let fraction = if file.length == 0 {
                                                    1.0
                                                } else {
                                                    (done as f32 / file.length as f32)
                                                        .clamp(0.0, 1.0)
                                                };
                                                ui.add(
                                                    egui::ProgressBar::new(fraction)
                                                        .desired_width(110.0)
                                                        .show_percentage(),
                                                );
                                                let (status, color) = if !is_selected {
                                                    ("Skipped", AMBER)
                                                } else if is_complete {
                                                    ("Completed", GREEN)
                                                } else if t.state == "initializing" {
                                                    ("Checking", ui.visuals().weak_text_color())
                                                } else if t.paused {
                                                    ("Paused", AMBER)
                                                } else {
                                                    ("Downloading", ACCENT)
                                                };
                                                ui.label(
                                                    RichText::new(status)
                                                        .size(11.5)
                                                        .color(color),
                                                );
                                                ui.end_row();
                                            }
                                        });
                                });
                        }
                    }
                }
                ui.add_space(10.0);
                ui.horizontal_wrapped(|ui| {
                    let can_pause = matches!(
                        d.record.status,
                        DownloadStatus::Downloading
                            | DownloadStatus::Probing
                            | DownloadStatus::Queued
                    );
                    let can_resume = matches!(
                        d.record.status,
                        DownloadStatus::Paused | DownloadStatus::Failed
                    );
                    if ui
                        .add_enabled(can_pause, egui::Button::new("Pause"))
                        .clicked()
                    {
                        self.handle.send(Command::PauseDownload(id));
                    }
                    if ui
                        .add_enabled(can_resume, egui::Button::new("Resume"))
                        .clicked()
                    {
                        self.handle.send(Command::ResumeDownload(id));
                    }
                    let open_file_label = if d.record.kind == DownloadKind::Torrent {
                        "Open file / folder"
                    } else {
                        "Open file"
                    };
                    let can_open_file = d.record.status == DownloadStatus::Completed;
                    if ui
                        .add_enabled(can_open_file, egui::Button::new(open_file_label))
                        .on_disabled_hover_text("Available after the download completes")
                        .clicked()
                    {
                        self.handle.send(Command::OpenFile(id));
                    }
                    if ui.button("Open folder").clicked() {
                        self.handle.send(Command::OpenFolder(id));
                    }
                    let can_change = matches!(
                        d.record.status,
                        DownloadStatus::Queued
                            | DownloadStatus::Paused
                            | DownloadStatus::Failed
                    ) && !d.active
                        && !d.moving
                        && !(d.record.kind == DownloadKind::Torrent
                            && d.record.torrent_info_hash.is_some());
                    let change_label = if d.moving {
                        "Moving…"
                    } else {
                        "Change folder…"
                    };
                    if ui
                        .add_enabled(can_change, egui::Button::new(change_label))
                        .on_disabled_hover_text(
                            "Pause the download before changing its folder. Completed files and torrents that already started can't be moved here yet.",
                        )
                        .clicked()
                    {
                        let start_dir = d.record.save_dir.clone();
                        if let Some(folder) = pick_folder(&start_dir) {
                            self.handle.send(Command::ChangeDownloadFolder {
                                id,
                                folder,
                            });
                        }
                    }
                    if d.moving {
                        ui.label(
                            RichText::new("Moving partial file to the new folder…")
                                .size(11.5)
                                .color(AMBER),
                        );
                    }
                    ui.separator();
                    ui.label("Speed limit (KB/s)");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.detail_limit_kbps).desired_width(64.0),
                    );
                    if ui.button("Set").clicked() {
                        let rate = self
                            .detail_limit_kbps
                            .trim()
                            .parse::<u64>()
                            .unwrap_or(0)
                            .saturating_mul(1024);
                        self.handle.send(Command::SetDownloadLimit {
                            id,
                            bytes_per_sec: rate,
                        });
                    }
                });
                        });
                ui.add_space(6.0);
                ui.separator();
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Close").clicked() {
                            close = true;
                        }
                    });
                });
            });
        if close || !open {
            self.detail_id = None;
        }
    }

    fn show_scheduler_window(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        if !self.scheduler.open {
            return;
        }
        // Ensure the selected queue still exists and editor state matches it.
        let queue_valid = self
            .scheduler
            .selected_queue
            .map(|id| snap.queues.iter().any(|q| q.id == id))
            .unwrap_or(false);
        if !queue_valid {
            self.scheduler.selected_queue = snap.queues.first().map(|q| q.id);
            self.scheduler.loaded_for = None;
        }
        if let Some(qid) = self.scheduler.selected_queue {
            if self.scheduler.pending_new && self.scheduler.schedule_id.is_none() {
                if let Some(schedule) = snap.schedules.iter().find(|s| s.queue_id == qid) {
                    self.scheduler.schedule_id = Some(schedule.id);
                    self.scheduler.pending_new = false;
                }
            }
            if self.scheduler.loaded_for != Some(qid) {
                load_scheduler_for_queue(&mut self.scheduler, snap, qid);
            }
        }
        let mut open = self.scheduler.open;
        let mut commands: Vec<Command> = Vec::new();
        let handle = self.handle.clone();
        let size = responsive_dialog_size(ctx, 820.0, 540.0, 560.0, 360.0);
        {
            let state = &mut self.scheduler;
            egui::Window::new("Scheduler & Queues")
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_size([size.width, size.height])
                .min_size([size.min_width, size.min_height])
                .max_size([size.max_width, size.max_height])
                .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    let body_h = (ui.available_height().min(size.max_height) - 16.0).max(160.0);
                    egui::ScrollArea::vertical()
                        .id_salt("scheduler_body")
                        .max_height(body_h)
                        .show(ui, |ui| {
                    ui.label(
                        RichText::new("Schedules run while Flit is open in the tray. Flit does not need to be visible, but it must be running; v1 does not wake a sleeping PC.")
                            .size(12.0)
                            .color(ui.visuals().weak_text_color()),
                    );
                    ui.add_space(6.0);
                    ui.horizontal_top(|ui| {
                        // Left: queues list and management.
                        ui.vertical(|ui| {
                            ui.set_width(190.0);
                            ui.label(RichText::new("QUEUES").size(11.0).strong().color(ui.visuals().weak_text_color()));
                            egui::ScrollArea::vertical()
                                .id_salt("scheduler_queues")
                                .max_height(250.0)
                                .show(ui, |ui| {
                                    for q in &snap.queues {
                                        let running = snap.queue_running.get(&q.id).copied().unwrap_or(false);
                                        let dot = if running { "●" } else { "○" };
                                        let text = format!("{dot}  {}", q.name);
                                        if ui
                                            .add_sized(
                                                [176.0, 28.0],
                                                egui::Button::new(text)
                                                    .selected(state.selected_queue == Some(q.id)),
                                            )
                                            .clicked()
                                        {
                                            state.selected_queue = Some(q.id);
                                            state.loaded_for = None;
                                        }
                                    }
                                });
                            ui.add_space(6.0);
                            if let Some(qid) = state.selected_queue {
                                let running = snap.queue_running.get(&qid).copied().unwrap_or(false);
                                let queue = snap.queues.iter().find(|q| q.id == qid);
                                if let Some(queue) = queue {
                                    ui.horizontal(|ui| {
                                        if ui
                                            .add_enabled(!running, egui::Button::new("Start now"))
                                            .clicked()
                                        {
                                            commands.push(Command::StartQueue(qid));
                                        }
                                        if ui
                                            .add_enabled(running, egui::Button::new("Stop"))
                                            .clicked()
                                        {
                                            commands.push(Command::StopQueue(qid));
                                        }
                                    });
                                    ui.horizontal(|ui| {
                                        ui.label("Max active");
                                        ui.add(egui::DragValue::new(&mut state.edit_max).range(1..=64));
                                        if state.edit_max != queue.max_concurrent && ui.button("Save").clicked() {
                                            let mut updated = queue.clone();
                                            updated.max_concurrent = state.edit_max;
                                            commands.push(Command::UpdateQueue(updated));
                                        }
                                    });
                                    let is_default = queue.is_default;
                                    if ui
                                        .add_enabled(!is_default, egui::Button::new("Delete queue"))
                                        .on_hover_text("Its downloads move to the default queue; its schedule is removed")
                                        .clicked()
                                    {
                                        commands.push(Command::DeleteQueue(qid));
                                        state.loaded_for = None;
                                    }
                                }
                            }
                            ui.add_space(10.0);
                            ui.separator();
                            ui.label(RichText::new("NEW QUEUE").size(11.0).strong().color(ui.visuals().weak_text_color()));
                            ui.add(
                                egui::TextEdit::singleline(&mut state.new_name)
                                    .hint_text("Queue name")
                                    .desired_width(170.0),
                            );
                            ui.horizontal(|ui| {
                                ui.label("Max active");
                                ui.add(egui::DragValue::new(&mut state.new_max).range(1..=64));
                                if ui
                                    .add_enabled(!state.new_name.trim().is_empty(), egui::Button::new("Create"))
                                    .clicked()
                                {
                                    commands.push(Command::AddQueue {
                                        name: state.new_name.trim().to_string(),
                                        max_concurrent: state.new_max,
                                    });
                                    state.new_name.clear();
                                }
                            });
                        });
                        ui.separator();
                        // Right: tabs.
                        ui.vertical(|ui| {
                            let Some(qid) = state.selected_queue else {
                                ui.label("Create a queue to begin.");
                                return;
                            };
                            let Some(queue) = snap.queues.iter().find(|q| q.id == qid) else {
                                return;
                            };
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(&queue.name).size(16.0).strong());
                                let running = snap.queue_running.get(&qid).copied().unwrap_or(false);
                                ui.label(
                                    RichText::new(if running { "● running" } else { "○ stopped" })
                                        .size(12.0)
                                        .color(if running { GREEN } else { ui.visuals().weak_text_color() }),
                                );
                            });
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                if ui
                                    .selectable_label(state.tab == SchedulerTab::Schedule, "Schedule")
                                    .clicked()
                                {
                                    state.tab = SchedulerTab::Schedule;
                                }
                                if ui
                                    .selectable_label(state.tab == SchedulerTab::Files, "Files in queue")
                                    .clicked()
                                {
                                    state.tab = SchedulerTab::Files;
                                }
                            });
                            ui.separator();
                            match state.tab {
                                SchedulerTab::Schedule => {
                                    let has_schedule = state.schedule_id.is_some();
                                    ui.add_space(4.0);
                                    ui.checkbox(&mut state.enabled, "Schedule enabled");
                                    ui.add_space(4.0);
                                    ui.horizontal(|ui| {
                                        ui.radio_value(&mut state.weekly, false, "Once");
                                        ui.radio_value(&mut state.weekly, true, "Weekly");
                                    });
                                    egui::Grid::new("scheduler_grid")
                                        .num_columns(2)
                                        .spacing([12.0, 8.0])
                                        .show(ui, |ui| {
                                            if state.weekly {
                                                ui.label("Days");
                                                ui.horizontal_wrapped(|ui| {
                                                    let labels = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
                                                    for (i, label) in labels.iter().enumerate() {
                                                        ui.checkbox(&mut state.weekdays[i], *label);
                                                    }
                                                });
                                                ui.end_row();
                                            } else {
                                                ui.label("Date");
                                                ui.add(
                                                    egui::TextEdit::singleline(&mut state.once_date)
                                                        .hint_text("YYYY-MM-DD")
                                                        .desired_width(130.0),
                                                );
                                                ui.end_row();
                                            }
                                            ui.label("Start time");
                                            ui.add(
                                                egui::TextEdit::singleline(&mut state.start_time)
                                                    .hint_text("HH:MM (24-hour)")
                                                    .desired_width(130.0),
                                            );
                                            ui.end_row();
                                            ui.label("Stop time");
                                            ui.horizontal(|ui| {
                                                ui.checkbox(&mut state.stop_enabled, "Stop at");
                                                ui.add_enabled(
                                                    state.stop_enabled,
                                                    egui::TextEdit::singleline(&mut state.stop_time)
                                                        .hint_text("HH:MM (next day if earlier)")
                                                        .desired_width(190.0),
                                                );
                                            });
                                            ui.end_row();
                                            ui.label("Retries per file");
                                            ui.add(
                                                egui::TextEdit::singleline(&mut state.retries_text)
                                                    .hint_text("3")
                                                    .desired_width(70.0),
                                            );
                                            ui.end_row();
                                            ui.label("When finished");
                                            egui::ComboBox::from_id_salt("after_finish_combo")
                                                .selected_text(state.after_finish.label())
                                                .width(180.0)
                                                .show_ui(ui, |ui| {
                                                    for action in [
                                                        AfterFinish::None,
                                                        AfterFinish::ExitApp,
                                                        AfterFinish::Sleep,
                                                        AfterFinish::Shutdown,
                                                    ] {
                                                        ui.selectable_value(
                                                            &mut state.after_finish,
                                                            action,
                                                            action.label(),
                                                        );
                                                    }
                                                });
                                            ui.end_row();
                                        });
                                    ui.add_space(4.0);
                                    ui.label(
                                        RichText::new("If any download fails, the sleep/shutdown/exit action is skipped to keep the PC on. Seeding (when enabled) is not waited for.")
                                            .size(11.5)
                                            .color(ui.visuals().weak_text_color()),
                                    );
                                    let missed = snap.missed_schedules.iter().any(|id| {
                                        Some(*id) == state.schedule_id
                                            || snap
                                                .schedules
                                                .iter()
                                                .any(|s| s.id == *id && s.queue_id == qid)
                                    });
                                    if missed {
                                        ui.add_space(4.0);
                                        ui.label(
                                            RichText::new("A one-time schedule for this queue was missed while Flit was not running.")
                                                .size(12.0)
                                                .color(AMBER),
                                        );
                                    }
                                    if let Some(err) = &state.error {
                                        ui.add_space(4.0);
                                        ui.label(RichText::new(err).color(RED).size(12.0));
                                    }
                                    ui.add_space(6.0);
                                    ui.horizontal(|ui| {
                                        if ui.add(primary_button("Apply schedule")).clicked() {
                                            match schedule_draft_from_state(state, qid) {
                                                Ok(draft) => {
                                                    commands.push(Command::SaveSchedule {
                                                        id: state.schedule_id,
                                                        draft,
                                                    });
                                                    state.error = None;
                                                    if state.schedule_id.is_none() {
                                                        state.pending_new = true;
                                                    }
                                                }
                                                Err(e) => state.error = Some(e),
                                            }
                                        }
                                        if has_schedule && ui.button("Clear schedule").clicked() {
                                            if let Some(id) = state.schedule_id {
                                                commands.push(Command::DeleteSchedule(id));
                                            }
                                            state.schedule_id = None;
                                            state.pending_new = false;
                                            state.loaded_for = None;
                                        }
                                    });
                                }
                                SchedulerTab::Files => {
                                    let mut items: Vec<&UiDownload> = snap
                                        .downloads
                                        .iter()
                                        .filter(|d| d.record.queue_id == qid)
                                        .collect();
                                    items.sort_by_key(|d| (d.record.position, d.record.added_at));
                                    if items.is_empty() {
                                        ui.add_space(16.0);
                                        ui.label(
                                            RichText::new("No downloads are assigned to this queue.")
                                                .color(ui.visuals().weak_text_color()),
                                        );
                                    } else {
                                        ui.add_space(4.0);
                                        egui::ScrollArea::vertical()
                                            .id_salt("scheduler_files")
                                            .max_height(310.0)
                                            .show(ui, |ui| {
                                                for (i, d) in items.iter().enumerate() {
                                                    ui.horizontal_wrapped(|ui| {
                                                        ui.label(RichText::new(format!("{}", i + 1)).size(12.0).color(ui.visuals().weak_text_color()));
                                                        ui.add_sized(
                                                            [150.0, 24.0],
                                                            egui::Label::new(RichText::new(display_name(&d.record)).size(13.0)).truncate(),
                                                        );
                                                        ui.add_sized(
                                                            [60.0, 24.0],
                                                            egui::Label::new(RichText::new(d.record.status.to_string()).size(12.0)),
                                                        );
                                                        if ui.small_button("Up").clicked() {
                                                            commands.push(Command::MoveQueueItem { id: d.record.id, direction: -1 });
                                                        }
                                                        if ui.small_button("Down").clicked() {
                                                            commands.push(Command::MoveQueueItem { id: d.record.id, direction: 1 });
                                                        }
                                                    });
                                                }
                                            });
                                    }
                                }
                            }
                        });
                    });
                        });
                });
        }
        for command in commands {
            handle.send(command);
        }
        if !open {
            self.scheduler.open = false;
        } else {
            self.scheduler.open = open;
        }
    }

    fn show_settings_window(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        fn settings_card<F: FnOnce(&mut egui::Ui)>(
            ui: &mut egui::Ui,
            title: &str,
            subtitle: &str,
            contents: F,
        ) {
            egui::Frame::new()
                .fill(ui.visuals().extreme_bg_color)
                .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
                .corner_radius(8)
                .inner_margin(egui::Margin::same(14))
                .show(ui, |ui| {
                    ui.label(RichText::new(title).size(14.0).strong());
                    if !subtitle.is_empty() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(subtitle)
                                    .size(11.5)
                                    .color(ui.visuals().weak_text_color()),
                            )
                            .wrap(),
                        );
                    }
                    ui.add_space(8.0);
                    contents(ui);
                });
        }

        fn settings_row<F: FnOnce(&mut egui::Ui)>(
            ui: &mut egui::Ui,
            label: &str,
            help: &str,
            contents: F,
        ) {
            ui.horizontal_top(|ui| {
                let label_w = (ui.available_width() * 0.36).clamp(130.0, 220.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(label_w, 0.0),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_min_width(label_w);
                        ui.label(RichText::new(label).size(13.0));
                        if !help.is_empty() {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(help)
                                        .size(11.0)
                                        .color(ui.visuals().weak_text_color()),
                                )
                                .wrap(),
                            );
                        }
                    },
                );
                contents(ui);
            });
            ui.add_space(4.0);
            ui.separator();
            ui.add_space(4.0);
        }

        fn settings_switch(ui: &mut egui::Ui, value: &mut bool) -> bool {
            let (rect, response) = ui.allocate_exact_size(Vec2::new(38.0, 22.0), Sense::click());
            let hovered = response.hovered();
            let clicked = response.clicked();
            if clicked {
                *value = !*value;
            }
            let track = if *value {
                ACCENT
            } else if hovered {
                ui.visuals().widgets.hovered.bg_fill
            } else {
                ui.visuals().widgets.inactive.bg_fill
            };
            ui.painter().rect_filled(rect, 11.0, track);
            let knob_r = 8.0;
            let knob_x = if *value {
                rect.right() - knob_r - 3.0
            } else {
                rect.left() + knob_r + 3.0
            };
            ui.painter()
                .circle_filled(egui::pos2(knob_x, rect.center().y), knob_r, Color32::WHITE);
            clicked
        }

        if self.settings.pending_save && snap.settings_save_ack != self.settings.last_save_ack {
            self.settings.last_save_ack = snap.settings_save_ack;
            self.settings.mark_saved_from(&snap.settings);
        }
        if !self.settings.open {
            return;
        }
        let mut open = self.settings.open;
        let mut save = false;
        let mut register = false;
        let mut close = false;
        let mut check_updates = false;
        let mut show_update = false;
        let mut discard_close = false;
        let update_status = self.update.status_line();
        let update_checking = self.update.checking;
        let update_version = self.update.latest.as_ref().map(|info| info.version.clone());
        let has_update = update_version.is_some();
        let update_error = self.update.error.is_some();
        let screen = ctx.content_rect();
        let max_w = (screen.width() - 32.0).max(360.0);
        let max_h = (screen.height() - 32.0).max(300.0);
        let min_w = 560.0_f32.min(max_w);
        let min_h = 380.0_f32.min(max_h);
        let default_w = (screen.width() - 64.0)
            .clamp(640.0, 880.0)
            .min(max_w)
            .max(min_w);
        let default_h = (screen.height() - 80.0)
            .clamp(420.0, 660.0)
            .min(max_h)
            .max(min_h);
        let dirty = self.settings.is_dirty();
        let has_error = self.settings.error.is_some();
        {
            let state = &mut self.settings;
            egui::Window::new("Settings")
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_size([default_w, default_h])
                .min_size([min_w, min_h])
                .max_size([max_w, max_h])
                .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    let avail_h = ui.available_height();
                    let inner_h = if avail_h.is_finite() && avail_h > 0.0 {
                        avail_h.min(max_h)
                    } else {
                        (default_h - 40.0).max(160.0)
                    };
                    let footer_reserve = if has_error { 96.0 } else { 64.0 };
                    let body_height = (inner_h - footer_reserve).max(140.0);
                    let right_width = (ui.available_width() - 196.0).max(260.0);
                    ui.horizontal_top(|ui| {
                        ui.allocate_ui_with_layout(
                            Vec2::new(178.0, body_height),
                            Layout::top_down(Align::LEFT),
                            |ui| {
                                ui.set_min_height(body_height);
                                ui.set_max_height(body_height);
                                ui.add(
                                    egui::TextEdit::singleline(&mut state.search)
                                        .hint_text("Search settings")
                                        .desired_width(164.0),
                                );
                                if !state.search.is_empty() {
                                    if let Some(tab) = SettingsTab::search_match(&state.search) {
                                        state.tab = tab;
                                    }
                                }
                                ui.add_space(8.0);
                                for tab in SettingsTab::ALL {
                                    if !tab.matches_search(&state.search) {
                                        continue;
                                    }
                                    let selected = state.tab == tab;
                                    let label = if tab == SettingsTab::Updates && has_update {
                                        format!("{}  ●", tab.label())
                                    } else {
                                        tab.label().to_string()
                                    };
                                    let text_color = if tab == SettingsTab::Updates
                                        && has_update
                                        && !selected
                                    {
                                        ACCENT
                                    } else {
                                        ui.visuals().text_color()
                                    };
                                    let button = egui::Button::new(
                                        RichText::new(label)
                                            .size(13.0)
                                            .color(text_color),
                                    )
                                    .selected(selected);
                                    if ui.add_sized([164.0, 34.0], button).clicked() {
                                        state.tab = tab;
                                    }
                                }
                                if state.search.trim().is_empty() {
                                    ui.label(
                                        RichText::new("Search jumps to the matching section.")
                                            .size(11.0)
                                            .color(ui.visuals().weak_text_color()),
                                    );
                                }
                            },
                        );
                        ui.separator();
                        ui.allocate_ui_with_layout(
                            Vec2::new(right_width, body_height),
                            Layout::top_down(Align::LEFT),
                            |ui| {
                                ui.set_min_height(body_height);
                                ui.set_max_height(body_height);
                                ui.horizontal(|ui| {
                                    ui.heading(state.tab.label());
                                    if state.tab == SettingsTab::Updates {
                                        if let Some(version) = &update_version {
                                            ui.with_layout(
                                                Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    ui.label(
                                                        RichText::new(format!(
                                                            "Update {version} available"
                                                        ))
                                                        .size(12.0)
                                                        .strong()
                                                        .color(ACCENT),
                                                    );
                                                },
                                            );
                                        }
                                    }
                                });
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(state.tab.description())
                                            .size(12.0)
                                            .color(ui.visuals().weak_text_color()),
                                    )
                                    .wrap(),
                                );
                                ui.add_space(8.0);
                                egui::ScrollArea::vertical()
                                    .id_salt("settings_content")
                                    .max_height((body_height - 64.0).max(120.0))
                                    .show(ui, |ui| {
                                        // Gutter prevents the scrollbar covering fields/text.
                                        let content_w =
                                            (ui.available_width() - 16.0).max(200.0);
                                        ui.set_width(content_w);
                                        match state.tab {
                                            SettingsTab::Downloads => {
                                                settings_card(
                                                    ui,
                                                    "Destination",
                                                    "Where new downloads are saved before category sorting.",
                                                    |ui| {
                                                        settings_row(
                                                            ui,
                                                            "Normal downloads folder",
                                                            "New HTTP downloads start here. Torrents use their own default folder.",
                                                            |ui| {
                                                                let edit_w = (ui.available_width() - 150.0).clamp(170.0, 420.0);
                                                                ui.add(egui::TextEdit::singleline(
                                                                    &mut state.form.default_save_dir,
                                                                ).desired_width(edit_w));
                                                                if ui.button("Browse…").clicked() {
                                                                    if let Some(folder) = pick_folder(&state.form.default_save_dir) {
                                                                        state.form.default_save_dir = folder;
                                                                    }
                                                                }
                                                                if ui.button("Open").on_hover_text("Open downloads root in Explorer").clicked() {
                                                                    let root = PathBuf::from(state.form.default_save_dir.trim());
                                                                    match std::fs::create_dir_all(&root) {
                                                                        Ok(()) => {
                                                                            if let Err(e) = open::that(&root) {
                                                                                state.error = Some(format!("Could not open downloads folder: {e}"));
                                                                                state.error_category = None;
                                                                            }
                                                                        }
                                                                        Err(e) => {
                                                                            state.error = Some(format!("Could not create downloads root folder: {e}"));
                                                                            state.error_category = None;
                                                                        }
                                                                    }
                                                                }
                                                                if state.error_category.is_none() {
                                                                    if let Some(err) = &state.error {
                                                                        ui.label(RichText::new(err).color(RED).size(11.5));
                                                                    }
                                                                }
                                                            },
                                                        );
                                                        settings_row(
                                                            ui,
                                                            "Organize by category",
                                                            "Sort normal downloads into the folders below.",
                                                            |ui| {
                                                                settings_switch(ui, &mut state.form.auto_organize);
                                                            },
                                                        );
                                                        settings_row(
                                                            ui,
                                                            "Torrent default folder",
                                                            "Torrents are not category-sorted.",
                                                            |ui| {
                                                                let path = if state.form.default_torrent_dir.trim().is_empty() {
                                                                    format!("{}\\Torrents", state.form.default_save_dir.trim().trim_end_matches(['\\', '/']))
                                                                } else {
                                                                    state.form.default_torrent_dir.trim().to_string()
                                                                };
                                                                let resp = ui.add(egui::Label::new(RichText::new(&path).monospace().size(12.0)).truncate());
                                                                resp.on_hover_text(&path);
                                                                if ui.small_button("Change…").clicked() {
                                                                    state.tab = SettingsTab::Torrents;
                                                                }
                                                            },
                                                        );
                                                    },
                                                );
                                                ui.add_space(10.0);
                                                settings_card(
                                                    ui,
                                                    "Category folders",
                                                    "Extensions determine where a new normal download is saved. Torrents are not sorted by category.",
                                                    |ui| {
                                                        ui.horizontal_wrapped(|ui| {
                                                            if ui.button("Reset categories").clicked() {
                                                                state.form.categories = default_categories();
                                                                state.ext_texts = state.form.categories.iter().map(|c| c.extensions.join(", ")).collect();
                                                            }
                                                            if ui.button("Add category").clicked() {
                                                                let mut n = state.form.categories.len() + 1;
                                                                let id = loop {
                                                                    let candidate = format!("custom-{n}");
                                                                    if !state.form.categories.iter().any(|c| c.id == candidate) { break candidate; }
                                                                    n += 1;
                                                                };
                                                                state.form.categories.push(CategoryRule {
                                                                    id,
                                                                    name: "Custom".to_string(),
                                                                    folder: "Custom".to_string(),
                                                                    extensions: Vec::new(),
                                                                    enabled: true,
                                                                    builtin: false,
                                                                });
                                                                state.ext_texts.push(String::new());
                                                            }
                                                            ui.label(RichText::new(format!("{} categories", state.form.categories.len())).size(11.5).color(ui.visuals().weak_text_color()));
                                                        });
                                                        ui.add_space(8.0);
                                                        let mut remove_category: Option<usize> = None;
                                                        if state.ext_texts.len() < state.form.categories.len() {
                                                            state.ext_texts.resize(state.form.categories.len(), String::new());
                                                        }
                                                        let table_w = ui.available_width();
                                                        if table_w >= 560.0 {
                                                            if state.error_category.is_some() {
                                                                if let Some(err) = &state.error {
                                                                    ui.label(RichText::new(err).color(RED).size(11.5));
                                                                    ui.add_space(6.0);
                                                                }
                                                            }
                                                            let switch_w = 46.0;
                                                            let action_w = 78.0;
                                                            let gaps_w = 32.0;
                                                            let remaining = (table_w - switch_w - action_w - gaps_w).max(280.0);
                                                            let name_w = (remaining * 0.24).clamp(120.0, 170.0);
                                                            let folder_w = (remaining * 0.24).clamp(120.0, 170.0);
                                                            let ext_w = (remaining - name_w - folder_w).max(160.0);
                                                            let header = |ui: &mut egui::Ui| {
                                                                ui.allocate_ui_with_layout(
                                                                    Vec2::new(switch_w, 20.0),
                                                                    Layout::left_to_right(Align::Center),
                                                                    |ui| { ui.label(RichText::new("On").size(11.0).strong()); },
                                                                );
                                                                ui.allocate_ui_with_layout(
                                                                    Vec2::new(name_w, 20.0),
                                                                    Layout::left_to_right(Align::Center),
                                                                    |ui| { ui.label(RichText::new("Category").size(11.0).strong()); },
                                                                );
                                                                ui.allocate_ui_with_layout(
                                                                    Vec2::new(folder_w, 20.0),
                                                                    Layout::left_to_right(Align::Center),
                                                                    |ui| { ui.label(RichText::new("Folder").size(11.0).strong()); },
                                                                );
                                                                ui.allocate_ui_with_layout(
                                                                    Vec2::new(ext_w, 20.0),
                                                                    Layout::left_to_right(Align::Center),
                                                                    |ui| { ui.label(RichText::new("Extensions").size(11.0).strong()); },
                                                                );
                                                                ui.allocate_ui_with_layout(
                                                                    Vec2::new(action_w, 20.0),
                                                                    Layout::left_to_right(Align::Center),
                                                                    |ui| { ui.label(RichText::new("").size(11.0).strong()); },
                                                                );
                                                            };
                                                            ui.horizontal(|ui| header(ui));
                                                            ui.separator();
                                                            for (i, cat) in state.form.categories.iter_mut().enumerate() {
                                                                ui.horizontal(|ui| {
                                                                    ui.allocate_ui_with_layout(
                                                                        Vec2::new(switch_w, 28.0),
                                                                        Layout::left_to_right(Align::Center),
                                                                        |ui| {
                                                                            ui.set_min_width(switch_w);
                                                                            settings_switch(ui, &mut cat.enabled);
                                                                        },
                                                                    );
                                                                    ui.allocate_ui_with_layout(
                                                                        Vec2::new(name_w, 28.0),
                                                                        Layout::left_to_right(Align::Center),
                                                                        |ui| {
                                                                            ui.set_min_width(name_w);
                                                                            ui.add(egui::TextEdit::singleline(&mut cat.name).desired_width(name_w));
                                                                        },
                                                                    );
                                                                    ui.allocate_ui_with_layout(
                                                                        Vec2::new(folder_w, 28.0),
                                                                        Layout::left_to_right(Align::Center),
                                                                        |ui| {
                                                                            ui.set_min_width(folder_w);
                                                                            ui.add(egui::TextEdit::singleline(&mut cat.folder).desired_width(folder_w));
                                                                        },
                                                                    );
                                                                    ui.allocate_ui_with_layout(
                                                                        Vec2::new(ext_w, 28.0),
                                                                        Layout::left_to_right(Align::Center),
                                                                        |ui| {
                                                                            ui.set_min_width(ext_w);
                                                                            if cat.id == "other" {
                                                                                ui.label(RichText::new("Catch-all").size(11.5).color(ui.visuals().weak_text_color()));
                                                                            } else {
                                                                                let ext_resp = ui.add(egui::TextEdit::singleline(&mut state.ext_texts[i]).hint_text("mkv, mp4, ...").desired_width(ext_w));
                                                                                ext_resp.on_hover_text(state.ext_texts[i].clone());
                                                                            }
                                                                        },
                                                                    );
                                                                    ui.allocate_ui_with_layout(
                                                                        Vec2::new(action_w, 28.0),
                                                                        Layout::left_to_right(Align::Center),
                                                                        |ui| {
                                                                            ui.set_min_width(action_w);
                                                                            if cat.builtin {
                                                                                ui.label(RichText::new("Built-in").size(11.0).color(ui.visuals().weak_text_color()));
                                                                            } else if ui.small_button("Remove").clicked() {
                                                                                remove_category = Some(i);
                                                                            }
                                                                        },
                                                                    );
                                                                });
                                                                ui.separator();
                                                            }
                                                        } else {
                                                            for (i, cat) in state.form.categories.iter_mut().enumerate() {
                                                                egui::Frame::new()
                                                                    .fill(ui.visuals().faint_bg_color)
                                                                    .corner_radius(6)
                                                                    .inner_margin(egui::Margin::same(8))
                                                                    .show(ui, |ui| {
                                                                        let name_w = (ui.available_width() * 0.36).clamp(90.0, 150.0);
                                                                        ui.horizontal_wrapped(|ui| {
                                                                            settings_switch(ui, &mut cat.enabled);
                                                                            ui.add(egui::TextEdit::singleline(&mut cat.name).desired_width(name_w));
                                                                            ui.add(egui::TextEdit::singleline(&mut cat.folder).desired_width(name_w));
                                                                            if cat.builtin {
                                                                                ui.label(RichText::new("Built-in").size(11.0).color(ui.visuals().weak_text_color()));
                                                                            } else if ui.small_button("Remove").clicked() {
                                                                                remove_category = Some(i);
                                                                            }
                                                                        });
                                                                        ui.horizontal_wrapped(|ui| {
                                                                            ui.label("Extensions");
                                                                            if cat.id == "other" {
                                                                                ui.label(RichText::new("Catch-all for unmatched files").size(11.5).color(ui.visuals().weak_text_color()));
                                                                            } else {
                                                                                let ext_w = (ui.available_width() - 8.0).clamp(150.0, 420.0);
                                                                                ui.add(egui::TextEdit::singleline(&mut state.ext_texts[i]).hint_text("mkv, mp4, ...").desired_width(ext_w));
                                                                            }
                                                                        });
                                                                        if state.error_category == Some(i) {
                                                                            if let Some(err) = &state.error {
                                                                                ui.label(RichText::new(err).color(RED).size(11.0));
                                                                            }
                                                                        }
                                                                    });
                                                                ui.add_space(4.0);
                                                            }
                                                        }
                                                        if let Some(index) = remove_category {
                                                            if index < state.form.categories.len() { state.form.categories.remove(index); }
                                                            if index < state.ext_texts.len() { state.ext_texts.remove(index); }
                                                        }
                                                        ui.label(RichText::new("Disabled categories are skipped. Extensions must be unique across enabled categories.").size(11.0).color(ui.visuals().weak_text_color()));
                                                    },
                                                );
                                                ui.add_space(10.0);
                                                settings_card(
                                                    ui,
                                                    "Connections & speed",
                                                    "Defaults used by new downloads. Existing downloads keep their current settings.",
                                                    |ui| {
                                                        settings_row(
                                                            ui,
                                                            "Connections per download",
                                                            "More connections can help resumable HTTP downloads.",
                                                            |ui| {
                                                                ui.add(egui::Slider::new(&mut state.form.default_connections, 1..=32).text(""));
                                                                ui.label(format!("{} connections", state.form.default_connections));
                                                            },
                                                        );
                                                        settings_row(
                                                            ui,
                                                            "Global download limit",
                                                            "Leave unlimited unless you want all downloads slowed down.",
                                                            |ui| {
                                                                if ui.selectable_label(state.limit_unlimited, "Unlimited").clicked() {
                                                                    state.limit_unlimited = true;
                                                                }
                                                                if ui.selectable_label(!state.limit_unlimited, "Custom").clicked() {
                                                                    state.limit_unlimited = false;
                                                                    if state.global_limit_kbps.trim() == "0" { state.global_limit_kbps = "1000".to_string(); }
                                                                }
                                                                if !state.limit_unlimited {
                                                                    ui.label("KB/s");
                                                                    ui.add(egui::TextEdit::singleline(&mut state.global_limit_kbps).desired_width(90.0));
                                                                }
                                                            },
                                                        );
                                                    },
                                                );
                                            }
                                            SettingsTab::Torrents => {
                                                settings_card(
                                                    ui,
                                                    "Torrent downloads",
                                                    "Torrents default to the Torrents folder and are not sorted by category.",
                                                    |ui| {
                                                        let derived_path = format!("{}\\Torrents", state.form.default_save_dir.trim().trim_end_matches(['\\', '/']));
                                                        let mut separate_folder = !state.form.default_torrent_dir.trim().is_empty();
                                                        settings_row(
                                                            ui,
                                                            "Separate torrent folder",
                                                            "When off, torrents follow the downloads root.",
                                                            |ui| {
                                                                if settings_switch(ui, &mut separate_folder) {
                                                                    state.form.default_torrent_dir = if separate_folder {
                                                                        derived_path.clone()
                                                                    } else {
                                                                        String::new()
                                                                    };
                                                                }
                                                            },
                                                        );
                                                        if separate_folder {
                                                            settings_row(
                                                                ui,
                                                                "Default torrent folder",
                                                                "Used for new torrents. The Add Torrent dialog can still override it per torrent.",
                                                                |ui| {
                                                                    let edit_w = (ui.available_width() - 190.0).clamp(170.0, 360.0);
                                                                    ui.add(egui::TextEdit::singleline(&mut state.form.default_torrent_dir).desired_width(edit_w));
                                                                    if ui.button("Browse…").clicked() {
                                                                        let initial = if state.form.default_torrent_dir.trim().is_empty() { derived_path.clone() } else { state.form.default_torrent_dir.clone() };
                                                                        if let Some(folder) = pick_folder(&initial) {
                                                                            state.form.default_torrent_dir = folder;
                                                                        }
                                                                    }
                                                                    if ui.button("Open").on_hover_text("Open default torrent folder in Explorer").clicked() {
                                                                        let folder = PathBuf::from(state.form.default_torrent_dir.trim());
                                                                        match std::fs::create_dir_all(&folder) {
                                                                            Ok(()) => {
                                                                                if let Err(e) = open::that(&folder) {
                                                                                    state.error = Some(format!("Could not open torrent folder: {e}"));
                                                                                    state.error_category = None;
                                                                                }
                                                                            }
                                                                            Err(e) => {
                                                                                state.error = Some(format!("Could not create torrent folder: {e}"));
                                                                                state.error_category = None;
                                                                            }
                                                                        }
                                                                    }
                                                                },
                                                            );
                                                        } else {
                                                            settings_row(
                                                                ui,
                                                                "Default folder",
                                                                "Follows your downloads root.",
                                                                |ui| {
                                                                    let resp = ui.add(egui::Label::new(RichText::new(&derived_path).monospace().size(12.0)).truncate());
                                                                    resp.on_hover_text(&derived_path);
                                                                },
                                                            );
                                                        }
                                                    },
                                                );
                                                ui.add_space(10.0);
                                                settings_card(
                                                    ui,
                                                    "Seeding",
                                                    "Continue uploading after a torrent finishes downloading.",
                                                    |ui| {
                                                        settings_row(
                                                            ui,
                                                            "Keep seeding",
                                                            "Off by default. Flit pauses completed torrents unless this is on.",
                                                            |ui| { settings_switch(ui, &mut state.form.seed_after_complete); },
                                                        );
                                                        ui.add_enabled_ui(state.form.seed_after_complete, |ui| {
                                                            settings_row(ui, "Stop at share ratio", "0 means no ratio limit.", |ui| {
                                                                ui.add(egui::DragValue::new(&mut state.form.seed_ratio_limit).range(0.0..=100.0).speed(0.05).max_decimals(2));
                                                                ui.label("ratio");
                                                            });
                                                            settings_row(ui, "Stop after", "0 means no time limit. Applies to seeding only.", |ui| {
                                                                ui.add(egui::DragValue::new(&mut state.form.seed_time_limit_minutes).range(0..=100000));
                                                                ui.label("minutes");
                                                            });
                                                        });
                                                    },
                                                );
                                                ui.add_space(10.0);
                                                settings_card(
                                                    ui,
                                                    "Network",
                                                    "Peer discovery used when the torrent engine starts.",
                                                    |ui| {
                                                        settings_row(
                                                            ui,
                                                            "Enable DHT",
                                                            "Applies next time Flit starts.",
                                                            |ui| { settings_switch(ui, &mut state.form.torrent_dht); },
                                                        );
                                                    },
                                                );
                                            }
                                            SettingsTab::General => {
                                                settings_card(
                                                    ui,
                                                    "Appearance",
                                                    "Theme used by the Flit window.",
                                                    |ui| {
                                                        settings_row(ui, "Theme", "", |ui| {
                                                            for theme in [ThemePreference::System, ThemePreference::Light, ThemePreference::Dark] {
                                                                if ui.selectable_label(state.form.theme == theme, theme.label()).clicked() {
                                                                    state.form.theme = theme;
                                                                }
                                                            }
                                                        });
                                                    },
                                                );
                                                ui.add_space(10.0);
                                                settings_card(
                                                    ui,
                                                    "Window & tray",
                                                    "What happens when you close the main window.",
                                                    |ui| {
                                                        settings_row(ui, "Close to tray", "Closing the window hides Flit instead of exiting.", |ui| { settings_switch(ui, &mut state.form.close_to_tray); });
                                                        settings_row(ui, "Start minimized", "When launched from Windows, start hidden in the tray.", |ui| { settings_switch(ui, &mut state.form.start_minimized_to_tray); });
                                                    },
                                                );
                                                ui.add_space(10.0);
                                                settings_card(
                                                    ui,
                                                    "Startup",
                                                    "Launch Flit automatically when you sign in.",
                                                    |ui| {
                                                        settings_row(ui, "Start with Windows", "Starts Flit minimized to the tray.", |ui| { settings_switch(ui, &mut state.form.start_with_windows); });
                                                    },
                                                );
                                            }
                                            SettingsTab::Browser => {
                                                settings_card(
                                                    ui,
                                                    "Browser extension",
                                                    "Chrome, Brave, Chromium, and Edge share the same native host registration.",
                                                    |ui| {
                                                        settings_row(ui, "Extension ID", "Flit uses a pinned unpacked ID. Load the extension folder once in your browser.", |ui| {
                                                            let path = flit_core::paths::app_data_dir().join("native-host");
                                                            let resp = ui.add(egui::Label::new(RichText::new(path.display().to_string()).monospace().size(12.0)).truncate());
                                                            resp.on_hover_text(path.display().to_string());
                                                        });
                                                        ui.horizontal_wrapped(|ui| {
                                                            if ui.add(primary_button("Register browser host")).clicked() { register = true; }
                                                            ui.label(RichText::new("Auto-capture can be paused in the extension popup. Flit must be running in the tray.").size(11.5).color(ui.visuals().weak_text_color()));
                                                        });
                                                    },
                                                );
                                                ui.add_space(10.0);
                                                settings_card(
                                                    ui,
                                                    "Advanced",
                                                    "Only needed for a store-published or extra extension ID.",
                                                    |ui| {
                                                        settings_row(ui, "Extra extension ID", "Leave empty to use the pinned unpacked ID.", |ui| {
                                                            let w = (ui.available_width() - 8.0).clamp(180.0, 360.0);
                                                            ui.add(egui::TextEdit::singleline(&mut state.form.browser_extension_id).hint_text("Pinned unpacked ID is used automatically").desired_width(w));
                                                        });
                                                    },
                                                );
                                            }
                                            SettingsTab::Updates => {
                                                settings_card(
                                                    ui,
                                                    "Updates",
                                                    "Check GitHub Releases for a newer Flit version.",
                                                    |ui| {
                                                        settings_row(ui, "Check automatically", "At most once a day on startup.", |ui| { settings_switch(ui, &mut state.form.check_for_updates); });
                                                        ui.horizontal_wrapped(|ui| {
                                                            if ui.add_enabled(!update_checking, egui::Button::new("Check for updates")).clicked() { check_updates = true; }
                                                            if !update_status.is_empty() {
                                                                ui.label(RichText::new(&update_status).size(11.5).color(if update_error { RED } else { ui.visuals().weak_text_color() }));
                                                            }
                                                        });
                                                        if let Some(version) = &update_version {
                                                            ui.add_space(8.0);
                                                            egui::Frame::new()
                                                                .fill(Color32::from_rgba_unmultiplied(37, 99, 235, 35))
                                                                .stroke(Stroke::new(1.0, ACCENT))
                                                                .corner_radius(8)
                                                                .inner_margin(egui::Margin::same(12))
                                                                .show(ui, |ui| {
                                                                    ui.label(RichText::new(format!("Flit {version} is available")).size(14.0).strong().color(ACCENT));
                                                                    ui.label(RichText::new("Open the update dialog to read the release notes and install the update.").size(11.5).color(ui.visuals().weak_text_color()));
                                                                    ui.add_space(8.0);
                                                                    if ui.add(primary_button("Show update")).clicked() { show_update = true; }
                                                                });
                                                        }
                                                    },
                                                );
                                                ui.add_space(10.0);
                                                settings_card(
                                                    ui,
                                                    "Storage & data",
                                                    "Where Flit keeps its settings, database, and logs.",
                                                    |ui| {
                                                        let rows = [
                                                            ("Config", flit_core::paths::config_path()),
                                                            ("Database", flit_core::paths::db_path()),
                                                            ("Logs", flit_core::paths::log_dir()),
                                                        ];
                                                        for (label, path) in rows {
                                                            let path_text = path.display().to_string();
                                                            settings_row(ui, label, "", |ui| {
                                                                let resp = ui.add(egui::Label::new(RichText::new(&path_text).monospace().size(12.0)).truncate());
                                                                resp.on_hover_text(&path_text);
                                                                if ui.small_button("Copy").clicked() { ui.ctx().copy_text(path_text.clone()); }
                                                                if ui.small_button("Open").clicked() {
                                                                    let folder = if path.is_dir() { path.clone() } else { path.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| path.clone()) };
                                                                    let _ = std::fs::create_dir_all(&folder);
                                                                    let _ = open::that(folder);
                                                                }
                                                            });
                                                        }
                                                    },
                                                );
                                            }
                                        }
                                    });
                            });
                        });
                    ui.add_space(6.0);
                    ui.separator();
                    if let Some(err) = &state.error {
                        ui.add(egui::Label::new(RichText::new(err).color(RED).size(12.0)).wrap());
                    }
                    ui.horizontal_wrapped(|ui| {
                        if ui.add_enabled(dirty, primary_button("Save settings")).clicked() {
                            if state.limit_unlimited {
                                state.form.global_download_limit_bps = 0;
                                match validate_settings_form(state) {
                                    Ok(()) => { state.error = None; save = true; }
                                    Err(e) => state.error = Some(e),
                                }
                            } else {
                                match state.global_limit_kbps.trim().parse::<u64>() {
                                    Ok(kbps) if kbps > 0 => match validate_settings_form(state) {
                                        Ok(()) => {
                                            state.form.global_download_limit_bps = kbps.saturating_mul(1024);
                                            state.error = None;
                                            save = true;
                                        }
                                        Err(e) => state.error = Some(e),
                                    },
                                    _ => {
                                        state.error = Some("Enter a global speed limit greater than 0 KB/s, or choose Unlimited.".into());
                                        state.error_category = None;
                                    }
                                }
                            }
                        }
                        if ui.add_enabled(dirty, egui::Button::new("Cancel")).clicked() {
                            state.revert_to_saved();
                        }
                        if ui.button("Close").clicked() {
                            if dirty { state.confirm_close = true; } else { close = true; }
                        }
                        if dirty {
                            ui.label(RichText::new("Unsaved changes").size(11.5).color(AMBER));
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(RichText::new(format!("Flit {}", env!("CARGO_PKG_VERSION"))).size(11.0).color(ui.visuals().weak_text_color()));
                        });
                    });
                });
        }
        if save {
            self.settings.pending_save = true;
            self.handle
                .send(Command::SaveSettings(self.settings.form.clone()));
        }
        if register {
            self.handle.send(Command::RegisterNativeHost {
                extension_id: self.settings.form.browser_extension_id.clone(),
            });
        }
        if check_updates {
            self.update
                .start_check(&self.runtime, &self.probe_client, true);
        }
        if show_update {
            self.update.dialog_open = true;
        }
        if self.settings.confirm_close {
            let size = responsive_dialog_size(ctx, 420.0, 180.0, 360.0, 150.0);
            egui::Window::new("Discard changes?")
                .resizable(false)
                .collapsible(false)
                .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                .default_width(size.width)
                .min_width(size.min_width)
                .max_width(size.max_width)
                .max_height(size.max_height)
                .show(ctx, |ui| {
                    ui.add(egui::Label::new("You have unsaved Settings changes.").wrap());
                    ui.add_space(10.0);
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add(egui::Button::new("Discard changes").fill(RED))
                            .clicked()
                        {
                            discard_close = true;
                        }
                        if ui.button("Keep editing").clicked() {
                            self.settings.confirm_close = false;
                        }
                    });
                });
        }
        if discard_close {
            self.settings.confirm_close = false;
            self.settings.open = false;
        } else if close || !open {
            if self.settings.is_dirty() && !self.settings.confirm_close {
                self.settings.confirm_close = true;
            } else if !self.settings.confirm_close {
                self.settings.open = false;
            }
        }
    }

    fn show_countdown_window(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        let Some(countdown) = &snap.countdown else {
            return;
        };
        let queue_name = snap
            .queues
            .iter()
            .find(|q| q.id == countdown.queue_id)
            .map(|q| q.name.clone())
            .unwrap_or_else(|| "Queue".to_string());
        let action_text = match countdown.action {
            AfterFinish::Sleep => "put this PC to sleep",
            AfterFinish::Shutdown => "shut down this PC",
            AfterFinish::ExitApp => "exit Flit",
            AfterFinish::None => "",
        };
        let mut cancel = false;
        let size = responsive_dialog_size(ctx, 450.0, 230.0, 360.0, 180.0);
        egui::Window::new("Scheduled action")
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .default_width(size.width)
            .min_width(size.min_width)
            .max_width(size.max_width)
            .max_height(size.max_height)
            .show(ctx, |ui| {
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("Queue “{queue_name}” finished."))
                            .size(16.0)
                            .strong(),
                    )
                    .wrap(),
                );
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(format!(
                        "Flit will {action_text} in {} second{}.",
                        countdown.remaining_secs,
                        if countdown.remaining_secs == 1 {
                            ""
                        } else {
                            "s"
                        }
                    ))
                    .wrap(),
                );
                if countdown.action != AfterFinish::ExitApp {
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "Save your work in other programs. Seeding (if enabled) will stop.",
                            )
                            .size(12.0)
                            .color(ui.visuals().weak_text_color()),
                        )
                        .wrap(),
                    );
                }
                ui.add_space(10.0);
                if ui.add(primary_button("Cancel")).clicked() {
                    cancel = true;
                }
            });
        if cancel {
            self.handle.send(Command::CancelCountdown);
        }
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if dropped.is_empty() {
            return;
        }
        for path in dropped {
            let is_torrent = path
                .extension()
                .map(|e| e.eq_ignore_ascii_case("torrent"))
                .unwrap_or(false);
            if is_torrent {
                self.open_torrent_dialog(snap);
                self.torrent.source_text = path.to_string_lossy().to_string();
                self.submit_torrent_preview();
                break;
            } else if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                self.set_local_notice(format!(
                    "Drop a URL, magnet link, or .torrent file — {name} is not supported."
                ));
            }
        }
    }

    fn set_local_notice(&mut self, text: String) {
        self.notice_text = text;
        self.notice_error = true;
        self.notice_until = Some(Instant::now() + Duration::from_secs(6));
    }

    fn show_open_error_dialog(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        let Some(dialog) = snap.open_error_dialog.clone() else {
            return;
        };
        if self.dismissed_open_error_dialog == Some(dialog.id) {
            return;
        }
        let screen = ctx.content_rect();
        let width = (screen.width() - 48.0).clamp(340.0, 540.0);
        let mut acknowledged = false;
        let modal = egui::Modal::new(egui::Id::unique("flit_open_error_modal")).show(ctx, |ui| {
            ui.set_width(width);
            ui.horizontal(|ui| {
                ui.heading(if dialog.is_folder {
                    "Folder no longer exists"
                } else {
                    "File no longer exists"
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("✕").on_hover_text("Close").clicked() {
                        acknowledged = true;
                    }
                });
            });
            ui.add_space(4.0);
            if dialog.is_folder {
                ui.label(RichText::new("The download folder is no longer available:").size(13.0));
            } else {
                ui.label(
                    RichText::new(format!(
                        "“{}” could not be opened because it is no longer at its saved location:",
                        dialog.name
                    ))
                    .size(13.0),
                );
            }
            ui.add_space(6.0);
            egui::Frame::new()
                .fill(ui.visuals().extreme_bg_color)
                .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
                .corner_radius(6)
                .inner_margin(egui::Margin::same(10))
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(RichText::new(&dialog.path).monospace().size(12.0)).wrap(),
                    );
                });
            ui.add_space(8.0);
            ui.label(
                RichText::new("It may have been moved, renamed, or deleted outside Flit.")
                    .size(12.0)
                    .color(ui.visuals().weak_text_color()),
            );
            ui.add_space(10.0);
            ui.separator();
            ui.horizontal(|ui| {
                if ui.add(primary_button("OK")).clicked() {
                    acknowledged = true;
                }
            });
        });
        if acknowledged || modal.should_close() {
            self.dismissed_open_error_dialog = Some(dialog.id);
        }
    }

    fn show_update_dialog(&mut self, ctx: &egui::Context) {
        if !self.update.dialog_open {
            return;
        }
        let Some(info) = self.update.latest.clone() else {
            self.update.dialog_open = false;
            return;
        };
        let downloading = self.update.downloading;
        let downloaded = self.update.downloaded;
        let total = self.update.total;
        let downloaded_installer = self.update.downloaded_installer.clone();
        let install_error = self.update.install_error.clone();
        let scope = self.update.scope;
        let can_install = self.update.can_auto_install();
        let has_checksum = info
            .installer
            .as_ref()
            .and_then(|asset| asset.sha256.as_ref())
            .is_some();
        let screen = ctx.content_rect();
        let width = (screen.width() - 48.0).clamp(380.0, 660.0);
        let notes_max_height = (screen.height() * 0.32).clamp(90.0, 260.0);
        let mut close = false;
        let mut view = false;
        let mut download_now = false;
        let mut cancel = false;
        let mut install = false;
        let modal = egui::Modal::new(egui::Id::unique("flit_update_modal")).show(ctx, |ui| {
            ui.set_width(width);
            ui.horizontal(|ui| {
                ui.heading(format!("Update available — Flit {}", info.version));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("✕").on_hover_text("Close").clicked() {
                        close = true;
                    }
                });
            });
            ui.label(
                RichText::new(format!(
                    "Installed: {} · Latest: {}",
                    env!("CARGO_PKG_VERSION"),
                    info.version
                ))
                .size(11.5)
                .color(ui.visuals().weak_text_color()),
            );
            ui.add_space(4.0);
            if downloaded_installer.is_none() && !downloading {
                ui.label(RichText::new("Release notes").size(12.0).strong());
                egui::ScrollArea::vertical()
                    .id_salt("update_notes")
                    .max_height(notes_max_height)
                    .show(ui, |ui| {
                        let notes = info.notes.trim();
                        ui.label(
                            RichText::new(if notes.is_empty() {
                                "No release notes were provided for this version."
                            } else {
                                notes
                            })
                            .size(12.0),
                        );
                    });
            }
            if downloading {
                ui.add_space(8.0);
                let fraction = total
                    .filter(|total| *total > 0)
                    .map(|total| (downloaded as f32 / total as f32).clamp(0.0, 1.0));
                if let Some(frac) = fraction {
                    ui.add(
                        egui::ProgressBar::new(frac)
                            .desired_width(ui.available_width())
                            .show_percentage(),
                    );
                    ui.label(
                        RichText::new(format!(
                            "Downloading Flit {} installer… {} / {}",
                            info.version,
                            format_size(downloaded),
                            format_size(total.unwrap_or(0))
                        ))
                        .size(11.5)
                        .color(ui.visuals().weak_text_color()),
                    );
                } else {
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new());
                        ui.label(format!(
                            "Downloading Flit {} installer… {}",
                            info.version,
                            format_size(downloaded)
                        ));
                    });
                }
            } else if downloaded_installer.is_some() {
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "The installer has been downloaded and its SHA-256 checksum verified.",
                    )
                    .size(12.0),
                );
                ui.label(
                    RichText::new(
                        "Installing will close Flit, pause active downloads with checkpoints, update, and restart.",
                    )
                    .size(11.5)
                    .color(ui.visuals().weak_text_color()),
                );
            } else if !can_install {
                ui.add_space(6.0);
                let message = if scope == flit_platform::InstallScope::Portable {
                    "This is a portable copy of Flit. Automatic installation is only available for installer-managed copies; use View release to download the portable zip."
                } else if info.installer.is_none() {
                    "This release does not include an installer asset."
                } else if !has_checksum {
                    "This release does not publish a SHA-256 checksum for the installer, so automatic installation is disabled."
                } else {
                    "Automatic installation is not available for this release."
                };
                ui.label(RichText::new(message).size(12.0).color(AMBER));
            }
            if let Some(err) = &install_error {
                ui.add_space(4.0);
                ui.label(RichText::new(err).color(RED).size(12.0));
            }
            ui.add_space(8.0);
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                if let Some(path) = &downloaded_installer {
                    if ui.add(primary_button("Install and restart")).clicked() {
                        install = true;
                    }
                    if ui.button("Open updates folder").clicked() {
                        if let Some(folder) = path.parent() {
                            let _ = open::that(folder);
                        }
                    }
                } else if downloading {
                    if ui.button("Cancel download").clicked() {
                        cancel = true;
                    }
                } else if can_install && ui.add(primary_button("Update now")).clicked() {
                    download_now = true;
                }
                if !info.html_url.is_empty() && ui.button("View release").clicked() {
                    view = true;
                }
                if ui.button("Later").clicked() {
                    close = true;
                }
            });
        });
        if modal.should_close() {
            close = true;
        }
        if close {
            self.update.dialog_open = false;
        }
        if view {
            let _ = open::that(&info.html_url);
        }
        if download_now {
            self.update
                .start_download(&self.runtime, &self.probe_client, info.clone());
        }
        if cancel {
            self.update.cancel_download();
        }
        if install {
            match self.update.begin_install() {
                Ok(()) => {
                    self.update.dialog_open = false;
                    self.exit_app(ctx);
                }
                Err(e) => self.update.install_error = Some(e),
            }
        }
    }
}

impl eframe::App for FlitApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let snap = self.handle.snapshot();
        self.poll_link_probes();
        self.poll_tray(ctx);
        self.update.poll();
        let runtime = self.runtime.clone();
        let client = self.probe_client.clone();
        self.update
            .start_auto_check_if_due(snap.settings.check_for_updates, &runtime, &client);
        self.update_theme(ctx, snap.settings.theme);
        self.handle_snapshot_side_effects(ctx, &snap);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let snap = self.handle.snapshot();
        self.handle_dropped_files(&ctx, &snap);

        self.show_toolbar(ui, &snap);
        self.show_update_banner(ui);
        self.show_sidebar(ui, &snap);
        self.show_status_bar(ui, &snap);
        self.show_table(ui, &snap);

        self.show_add_url_dialog(&ctx, &snap);
        self.show_add_links_dialog(&ctx, &snap);
        self.show_torrent_dialog(&ctx, &snap);
        self.show_scheduler_window(&ctx, &snap);
        self.show_settings_window(&ctx, &snap);
        self.show_update_dialog(&ctx);
        self.show_open_error_dialog(&ctx, &snap);
        self.show_details_window(&ctx, &snap);
        self.show_delete_confirm(&ctx);
        self.show_conflict_window(&ctx, &snap);
        self.show_countdown_window(&ctx, &snap);

        // Toast notification.
        if let Some(until) = self.notice_until {
            if Instant::now() < until && !self.notice_text.is_empty() {
                egui::Area::new(egui::Id::unique("flit_toast"))
                    .anchor(Align2::RIGHT_BOTTOM, Vec2::new(-16.0, -42.0))
                    .order(egui::Order::Tooltip)
                    .show(&ctx, |ui| {
                        let bg = if self.notice_error {
                            Color32::from_rgb(127, 29, 29)
                        } else {
                            Color32::from_rgb(30, 58, 138)
                        };
                        egui::Frame::new()
                            .fill(bg)
                            .corner_radius(8)
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                ui.set_max_width(440.0);
                                ui.label(
                                    RichText::new(&self.notice_text)
                                        .color(Color32::WHITE)
                                        .size(13.0),
                                );
                            });
                    });
            } else {
                self.notice_until = None;
            }
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.handle.send(Command::Shutdown);
    }
}

// -------------------------------------------------------------------------
// Theme, fonts, tray, and formatting helpers
// -------------------------------------------------------------------------

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let candidates = [
        ("segoe", r"C:\Windows\Fonts\segoeui.ttf", true),
        ("segoe-semibold", r"C:\Windows\Fonts\seguisb.ttf", false),
        ("segoe-bold", r"C:\Windows\Fonts\segoeuib.ttf", false),
        ("segoe-symbol", r"C:\Windows\Fonts\seguisym.ttf", false),
    ];
    for (name, path, primary) in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert(name.to_string(), egui::FontData::from_owned(bytes).into());
            let families = fonts.families.entry(FontFamily::Proportional).or_default();
            if primary {
                families.insert(0, name.to_string());
            } else {
                families.push(name.to_string());
            }
            if primary {
                fonts
                    .families
                    .entry(FontFamily::Monospace)
                    .or_default()
                    .push(name.to_string());
            }
        }
    }
    ctx.set_fonts(fonts);
}

fn customize_theme(ctx: &egui::Context, pref: ThemePreference) {
    ctx.set_theme(match pref {
        ThemePreference::System => egui::ThemePreference::System,
        ThemePreference::Light => egui::ThemePreference::Light,
        ThemePreference::Dark => egui::ThemePreference::Dark,
    });
    let light = make_visuals(false);
    let dark = make_visuals(true);
    ctx.set_visuals_of(egui::Theme::Light, light);
    ctx.set_visuals_of(egui::Theme::Dark, dark);
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = Vec2::new(8.0, 6.0);
        style.spacing.button_padding = Vec2::new(10.0, 5.0);
        style.spacing.interact_size = Vec2::new(36.0, 28.0);
        style.spacing.scroll.bar_width = 10.0;
        // Labels in this desktop UI are not editable text: keeping them non-interactive avoids
        // I-beam cursors and stops child widgets from breaking table row hover highlights.
        style.interaction.selectable_labels = false;
        style.text_styles.insert(
            egui::TextStyle::Body,
            FontId::new(14.0, FontFamily::Proportional),
        );
        style.text_styles.insert(
            egui::TextStyle::Button,
            FontId::new(13.5, FontFamily::Proportional),
        );
        style.text_styles.insert(
            egui::TextStyle::Small,
            FontId::new(11.5, FontFamily::Proportional),
        );
    });
}

fn make_visuals(dark: bool) -> egui::Visuals {
    let mut v = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    if dark {
        v.panel_fill = Color32::from_rgb(17, 21, 29);
        v.window_fill = Color32::from_rgb(23, 28, 38);
        v.faint_bg_color = Color32::from_rgb(27, 33, 45);
        v.extreme_bg_color = Color32::from_rgb(12, 15, 21);
        v.widgets.noninteractive.bg_fill = Color32::from_rgb(23, 28, 38);
        v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, Color32::from_rgb(203, 213, 225));
        v.widgets.inactive.bg_fill = Color32::from_rgb(37, 45, 60);
        v.widgets.inactive.weak_bg_fill = Color32::from_rgb(32, 39, 53);
        v.widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(55, 65, 84));
        v.widgets.inactive.fg_stroke = Stroke::new(1.0, Color32::from_rgb(226, 232, 240));
        v.widgets.hovered.bg_fill = Color32::from_rgb(49, 60, 80);
        v.widgets.hovered.weak_bg_fill = Color32::from_rgb(44, 55, 75);
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(82, 100, 130));
        v.widgets.hovered.fg_stroke = Stroke::new(1.0, Color32::from_rgb(248, 250, 252));
        v.widgets.active.bg_fill = Color32::from_rgb(37, 99, 235);
        v.widgets.active.weak_bg_fill = Color32::from_rgb(37, 99, 235);
        v.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
        v.selection.bg_fill = Color32::from_rgb(37, 99, 235);
        v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
        v.hyperlink_color = Color32::from_rgb(125, 170, 255);
        v.table.stripe_fill = Some(Color32::from_rgb(20, 25, 35));
    } else {
        v.panel_fill = Color32::from_rgb(247, 249, 252);
        v.window_fill = Color32::from_rgb(255, 255, 255);
        v.faint_bg_color = Color32::from_rgb(241, 244, 249);
        v.extreme_bg_color = Color32::from_rgb(255, 255, 255);
        v.widgets.noninteractive.bg_fill = Color32::from_rgb(247, 249, 252);
        v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, Color32::from_rgb(30, 41, 59));
        v.widgets.inactive.bg_fill = Color32::from_rgb(232, 237, 245);
        v.widgets.inactive.weak_bg_fill = Color32::from_rgb(238, 242, 248);
        v.widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(203, 213, 225));
        v.widgets.inactive.fg_stroke = Stroke::new(1.0, Color32::from_rgb(30, 41, 59));
        v.widgets.hovered.bg_fill = Color32::from_rgb(219, 229, 244);
        v.widgets.hovered.weak_bg_fill = Color32::from_rgb(226, 234, 247);
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(148, 163, 184));
        v.widgets.hovered.fg_stroke = Stroke::new(1.0, Color32::from_rgb(15, 23, 42));
        v.widgets.active.bg_fill = Color32::from_rgb(37, 99, 235);
        v.widgets.active.weak_bg_fill = Color32::from_rgb(37, 99, 235);
        v.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
        v.selection.bg_fill = Color32::from_rgb(37, 99, 235);
        v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
        v.hyperlink_color = Color32::from_rgb(37, 99, 235);
        v.table.stripe_fill = Some(Color32::from_rgb(248, 250, 252));
    }
    for w in [
        &mut v.widgets.noninteractive,
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        w.corner_radius = 6.into();
    }
    v.window_corner_radius = 10.into();
    v.menu_corner_radius = 8.into();
    v.window_stroke = Stroke::new(
        1.0,
        if dark {
            Color32::from_rgb(45, 55, 72)
        } else {
            Color32::from_rgb(203, 213, 225)
        },
    );
    v
}

struct ResponsiveDialogSize {
    width: f32,
    height: f32,
    min_width: f32,
    min_height: f32,
    max_width: f32,
    max_height: f32,
}

fn responsive_dialog_size(
    ctx: &egui::Context,
    desired_w: f32,
    desired_h: f32,
    min_w: f32,
    min_h: f32,
) -> ResponsiveDialogSize {
    let screen = ctx.content_rect();
    let max_width = (screen.width() - 32.0).max(280.0);
    let max_height = (screen.height() - 32.0).max(240.0);
    let min_width = min_w.min(max_width);
    let min_height = min_h.min(max_height);
    let width = desired_w.clamp(min_width, max_width);
    let height = desired_h.clamp(min_height, max_height);
    ResponsiveDialogSize {
        width,
        height,
        min_width,
        min_height,
        max_width,
        max_height,
    }
}

fn primary_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(
        RichText::new(text.to_string())
            .color(Color32::WHITE)
            .strong(),
    )
    .fill(ACCENT)
}

/// A fixed-width table cell whose contents are aligned to the start (left) edge.
fn fixed_cell<R>(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    ui.allocate_ui_with_layout(
        Vec2::new(width, height),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_min_width(width);
            ui.set_max_width(width);
            add(ui)
        },
    )
}

fn create_tray() -> Result<TrayState, String> {
    use tray_icon::menu::{Menu, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, TrayIconBuilder};

    let menu = Menu::new();
    let open_item = MenuItem::new("Open Flit", true, None);
    let pause_item = MenuItem::new("Pause all", true, None);
    let resume_item = MenuItem::new("Resume all", true, None);
    let exit_item = MenuItem::new("Exit", true, None);
    menu.append(&open_item).map_err(|e| e.to_string())?;
    menu.append(&pause_item).map_err(|e| e.to_string())?;
    menu.append(&resume_item).map_err(|e| e.to_string())?;
    menu.append(&PredefinedMenuItem::separator())
        .map_err(|e| e.to_string())?;
    menu.append(&exit_item).map_err(|e| e.to_string())?;

    let (rgba, w, h) = load_logo_png(include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../assets/logo/icon-64.png"
    )));
    let icon = Icon::from_rgba(rgba, w, h).map_err(|e| e.to_string())?;
    let tray_icon = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("Flit — downloads & torrents")
        .with_icon(icon)
        .build()
        .map_err(|e| e.to_string())?;
    Ok(TrayState {
        icon: tray_icon,
        open_id: open_item.id().clone(),
        pause_id: pause_item.id().clone(),
        resume_id: resume_item.id().clone(),
        exit_id: exit_item.id().clone(),
        _open_item: open_item,
        _pause_item: pause_item,
        _resume_item: resume_item,
        _exit_item: exit_item,
        last_tooltip: "Flit — downloads & torrents".to_string(),
    })
}

/// Decode one of the embedded Flit logo PNGs into raw RGBA bytes.
fn load_logo_png(bytes: &[u8]) -> (Vec<u8>, u32, u32) {
    let image = image::load_from_memory(bytes)
        .expect("embedded Flit icon must be a valid PNG")
        .to_rgba8();
    let (width, height) = image.dimensions();
    (image.into_raw(), width, height)
}

/// Window/taskbar icon shown by Windows for the Flit main window.
pub fn window_icon() -> egui::IconData {
    let (rgba, width, height) = load_logo_png(include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../assets/logo/icon-256.png"
    )));
    egui::IconData {
        rgba,
        width,
        height,
    }
}

fn queue_combo(ui: &mut egui::Ui, id: &str, queues: &[QueueRecord], selected: &mut i64) -> bool {
    let mut changed = false;
    let selected_text = queues
        .iter()
        .find(|q| q.id == *selected)
        .map(|q| q.name.clone())
        .unwrap_or_else(|| "Main Downloads".to_string());
    egui::ComboBox::from_id_salt(id)
        .selected_text(selected_text)
        .width(180.0)
        .show_ui(ui, |ui| {
            for q in queues {
                if ui
                    .selectable_value(selected, q.id, q.name.as_str())
                    .changed()
                {
                    changed = true;
                }
            }
        });
    changed
}

/// Painted folder glyph that deliberately uses a hover-only sense and detects clicks manually.
/// Making it a real interactive widget would cover the table row response and break its hover
/// highlight when the pointer crosses the icon.
fn folder_icon_button(ui: &mut egui::Ui) -> bool {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(20.0), Sense::hover());
    let hovered = response.hovered() || ui.rect_contains_pointer(rect);
    let clicked = hovered && ui.input(|i| i.pointer.primary_clicked());
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        ui.painter()
            .rect_filled(rect, 3.0, ui.visuals().widgets.hovered.bg_fill);
    }
    let color = if hovered {
        ui.visuals().strong_text_color()
    } else {
        ui.visuals().weak_text_color()
    };
    let r = rect.shrink(3.0);
    let tab = egui::Rect::from_min_max(
        egui::pos2(r.left() + 1.0, r.top() + 0.5),
        egui::pos2(r.left() + 6.5, r.top() + 3.5),
    );
    let body = egui::Rect::from_min_max(
        egui::pos2(r.left() + 0.5, r.top() + 2.5),
        egui::pos2(r.right() - 0.5, r.bottom() - 1.0),
    );
    ui.painter().rect_filled(tab, 1.0, color);
    ui.painter().rect_filled(body, 1.5, color);
    response.on_hover_text("Open download folder");
    clicked
}

fn format_local_timestamp(ts: i64, include_seconds: bool) -> String {
    match chrono::DateTime::from_timestamp(ts, 0) {
        Some(dt) => dt
            .with_timezone(&Local)
            .format(if include_seconds {
                "%Y-%m-%d %H:%M:%S"
            } else {
                "%Y-%m-%d %H:%M"
            })
            .to_string(),
        None => "—".to_string(),
    }
}

fn status_icon(rec: &DownloadRecord, seeding: bool) -> (&'static str, Color32) {
    if seeding {
        return ("↑", ACCENT);
    }
    match rec.status {
        DownloadStatus::Completed => ("✓", GREEN),
        DownloadStatus::Downloading | DownloadStatus::Probing => ("↓", ACCENT),
        DownloadStatus::Paused => ("Ⅱ", AMBER),
        DownloadStatus::NeedsDecision => ("?", AMBER),
        DownloadStatus::Queued => ("…", Color32::from_rgb(100, 116, 139)),
        DownloadStatus::Failed => ("!", RED),
    }
}

fn status_text(
    rec: &DownloadRecord,
    seeding: bool,
    _manual_paused: bool,
) -> (&'static str, Color32) {
    if seeding {
        return ("Seeding", ACCENT);
    }
    match rec.status {
        DownloadStatus::Queued => {
            if rec.error.is_some() {
                ("Retrying…", AMBER)
            } else {
                ("Queued", Color32::from_rgb(100, 116, 139))
            }
        }
        DownloadStatus::Probing => ("Connecting", ACCENT),
        DownloadStatus::Downloading => ("Downloading", ACCENT),
        DownloadStatus::Paused => ("Paused", AMBER),
        DownloadStatus::NeedsDecision => ("Needs decision", AMBER),
        DownloadStatus::Completed => ("Complete", GREEN),
        DownloadStatus::Failed => ("Error", RED),
    }
}

fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn format_size_opt(bytes: Option<u64>) -> String {
    bytes.map(format_size).unwrap_or_else(|| "—".to_string())
}

fn format_speed(bytes_per_sec: u64) -> String {
    format!("{}/s", format_size(bytes_per_sec))
}

fn format_eta(seconds: u64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else if seconds < 86_400 {
        format!("{}h {}m", seconds / 3600, (seconds % 3600) / 60)
    } else {
        format!("{}d {}h", seconds / 86_400, (seconds % 86_400) / 3600)
    }
}

fn extract_links(text: &str) -> Vec<ExtractedLink> {
    let lower = text.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut cursor = 0usize;
    while cursor < lower.len() {
        let next = ["http://", "https://", "magnet:"]
            .iter()
            .filter_map(|p| lower[cursor..].find(p).map(|i| cursor + i))
            .min();
        let Some(start) = next else {
            break;
        };
        let is_magnet = lower[start..].starts_with("magnet:");
        let bytes = text.as_bytes();
        let mut end = start;
        while end < bytes.len() {
            let b = bytes[end];
            if b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b'<' | b'>' | b'`') {
                break;
            }
            end += 1;
        }
        let mut raw = &text[start..end];
        while raw.ends_with(['.', ',', ';', ':', '!', '?', ')', ']', '}']) {
            raw = &raw[..raw.len() - 1];
        }
        cursor = end.max(start + 1);
        if raw.is_empty() {
            continue;
        }
        let url = if is_magnet {
            if !raw.to_ascii_lowercase().contains("xt=") {
                continue;
            }
            raw.to_string()
        } else {
            let unescaped = raw.replace("&amp;", "&");
            match url::Url::parse(&unescaped) {
                Ok(parsed) if matches!(parsed.scheme(), "http" | "https") => parsed.to_string(),
                _ => continue,
            }
        };
        if !seen.insert(url.clone()) {
            continue;
        }
        let filename_hint = if is_magnet {
            None
        } else {
            guess_filename_from_url(&url)
        };
        out.push(ExtractedLink {
            url,
            label: None,
            filename_hint,
        });
    }
    out
}

struct ExtractedLink {
    url: String,
    label: Option<String>,
    filename_hint: Option<String>,
}

fn guess_filename_from_url(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw).ok()?;
    let segments: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    segments
        .last()
        .and_then(|last| flit_http::sanitize_filename(last))
        .filter(|s| !s.is_empty())
}

fn candidate_display_name(c: &LinkCandidate) -> String {
    if let Some(name) = &c.probed_name {
        return name.clone();
    }
    if let Some(hint) = &c.filename_hint {
        if !hint.is_empty() {
            return hint.clone();
        }
    }
    if let Some(label) = &c.label {
        let short: String = label.chars().take(70).collect();
        if !short.trim().is_empty() {
            return short;
        }
    }
    if c.is_torrent {
        return "Magnet torrent".to_string();
    }
    c.url.clone()
}

fn candidate_ext(c: &LinkCandidate) -> String {
    if c.is_torrent {
        return "magnet".to_string();
    }
    let name = candidate_display_name(c);
    let name = name.split(['?', '#']).next().unwrap_or(&name);
    match name.rsplit_once('.') {
        Some((_, ext))
            if !ext.is_empty()
                && ext.len() <= 6
                && ext.chars().all(|ch| ch.is_ascii_alphanumeric()) =>
        {
            ext.to_ascii_lowercase()
        }
        _ => String::new(),
    }
}

fn candidate_type_label(c: &LinkCandidate) -> String {
    let ext = candidate_ext(c);
    match ext.as_str() {
        "magnet" => "Torrent".to_string(),
        "mkv" | "mp4" | "avi" | "mov" | "webm" | "m4v" | "wmv" | "flv" | "ts" => {
            "Video".to_string()
        }
        "mp3" | "flac" | "wav" | "m4a" | "ogg" | "aac" => "Audio".to_string(),
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "svg" => "Image".to_string(),
        "zip" | "rar" | "7z" | "tar" | "gz" | "xz" => "Archive".to_string(),
        "pdf" | "doc" | "docx" | "txt" | "epub" | "mobi" => "Document".to_string(),
        "exe" | "msi" => "Program".to_string(),
        "" => "File".to_string(),
        other => other.to_ascii_uppercase(),
    }
}

fn candidate_matches(c: &LinkCandidate, query: &str, ext_filter: &str) -> bool {
    if !ext_filter.is_empty() && candidate_ext(c) != ext_filter {
        return false;
    }
    if query.is_empty() {
        return true;
    }
    let hay = format!(
        "{} {} {}",
        candidate_display_name(c),
        c.url,
        c.label.clone().unwrap_or_default()
    )
    .to_ascii_lowercase();
    hay.contains(query)
}

fn apply_link_toggle(
    candidates: &mut [LinkCandidate],
    last_clicked: &mut Option<usize>,
    filtered: &[usize],
    pos: usize,
    value: bool,
    shift: bool,
) {
    if shift {
        if let Some(anchor) = *last_clicked {
            if let (Some(a), Some(b)) = (
                filtered.iter().position(|p| *p == anchor),
                filtered.iter().position(|p| *p == pos),
            ) {
                let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                for idx in lo..=hi {
                    if let Some(target) = filtered.get(idx) {
                        candidates[*target].selected = value;
                    }
                }
            } else {
                candidates[pos].selected = value;
            }
        } else {
            candidates[pos].selected = value;
        }
    } else {
        candidates[pos].selected = value;
    }
    *last_clicked = Some(pos);
}

/// Open the native Windows folder picker, starting at `initial` (or its nearest existing parent).
fn pick_folder(initial: &str) -> Option<String> {
    let mut dialog = rfd::FileDialog::new().set_title("Choose folder");
    let trimmed = initial.trim();
    if !trimmed.is_empty() {
        let path = Path::new(trimmed);
        if path.is_dir() {
            dialog = dialog.set_directory(path);
        } else if let Some(parent) = path.parent().filter(|p| p.is_dir()) {
            dialog = dialog.set_directory(parent);
        }
    }
    dialog
        .pick_folder()
        .map(|p| p.to_string_lossy().to_string())
}

fn torrent_default_dir(settings: &Settings) -> String {
    settings
        .resolved_torrent_dir()
        .to_string_lossy()
        .to_string()
}

/// Resolve the folder shown for one Add Links row: the dialog-wide specific folder when selected,
/// otherwise the resolved torrent default or the automatic category rule.
fn effective_link_folder(
    cand: &LinkCandidate,
    settings: &Settings,
    mode: DestinationMode,
    specific_dir: &str,
) -> PathBuf {
    if mode == DestinationMode::Specific {
        let dir = specific_dir.trim();
        return if dir.is_empty() {
            PathBuf::from(settings.default_save_dir.trim())
        } else {
            PathBuf::from(dir)
        };
    }
    let name = candidate_display_name(cand);
    if cand.is_torrent {
        return resolve_download_folder(settings, DownloadKind::Torrent, &name, None).directory;
    }
    resolve_download_folder(settings, DownloadKind::Http, &name, None).directory
}

fn short_folder_label(folder: &Path, root: &str) -> String {
    let root_path = Path::new(root.trim());
    if let Ok(relative) = folder.strip_prefix(root_path) {
        let text = relative.to_string_lossy().to_string();
        if text.is_empty() {
            return ".".to_string();
        }
        return text;
    }
    folder
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| folder.to_string_lossy().to_string())
}

fn url_origin(raw: &str) -> Option<String> {
    url::Url::parse(raw)
        .ok()
        .map(|parsed| parsed.origin().ascii_serialization())
}

fn session_headers_for_url(
    candidate_url: &str,
    headers: &[(String, String)],
    allowed_origin: Option<&str>,
) -> Vec<(String, String)> {
    match (url_origin(candidate_url), allowed_origin) {
        (Some(origin), Some(allowed)) if origin == allowed => headers.to_vec(),
        _ => Vec::new(),
    }
}

fn collect_selected(
    candidates: &[LinkCandidate],
    headers: &[(String, String)],
    headers_origin: Option<&str>,
    settings: &Settings,
    mode: DestinationMode,
    specific_dir: &str,
) -> Vec<AddUrlItem> {
    candidates
        .iter()
        .filter(|c| c.selected)
        .map(|c| {
            let effective = effective_link_folder(c, settings, mode, specific_dir);
            let explicit = if mode == DestinationMode::Specific {
                Some(effective.to_string_lossy().to_string())
            } else {
                None
            };
            AddUrlItem {
                url: c.url.clone(),
                filename: c.probed_name.clone().or_else(|| c.filename_hint.clone()),
                headers: if c.is_torrent {
                    Vec::new()
                } else {
                    session_headers_for_url(&c.url, headers, headers_origin)
                },
                dest_dir: explicit,
            }
        })
        .collect()
}

fn validate_settings_form(state: &mut SettingsState) -> Result<(), String> {
    state.error_category = None;
    validate_settings_form_inner(state).map_err(|(category, message)| {
        state.error_category = category;
        message
    })
}

fn validate_settings_form_inner(state: &mut SettingsState) -> Result<(), (Option<usize>, String)> {
    let root = state.form.default_save_dir.trim().to_string();
    if root.is_empty() {
        return Err((None, "Downloads root folder cannot be empty.".into()));
    }
    if !Path::new(&root).is_absolute() {
        return Err((
            None,
            "Downloads root folder must be an absolute path (use Browse…).".into(),
        ));
    }
    state.form.default_save_dir = root;
    let torrent_dir = state.form.default_torrent_dir.trim().to_string();
    if !torrent_dir.is_empty() && !Path::new(&torrent_dir).is_absolute() {
        return Err((
            None,
            "Default torrent folder must be a full folder path (use Browse…) or empty to follow the downloads root."
                .into(),
        ));
    }
    state.form.default_torrent_dir = torrent_dir;
    let mut categories = Vec::with_capacity(state.form.categories.len());
    let mut seen: HashMap<String, String> = HashMap::new();
    let mut seen_folders: HashMap<String, String> = HashMap::new();
    for (index, raw) in state.form.categories.iter().enumerate() {
        let mut category = raw.clone();
        category.id = category.id.trim().to_string();
        if category.id.is_empty() {
            category.id = format!("category-{}", index + 1);
        }
        category.name = category.name.trim().to_string();
        if category.name.is_empty() {
            return Err((Some(index), "Every category needs a name.".into()));
        }
        category.folder = sanitize_folder_name(&category.folder).ok_or_else(|| {
            (
                Some(index),
                format!(
                    "Category “{}” has an invalid folder name. Use a simple folder name without slashes, dots, or reserved names.",
                    category.name
                ),
            )
        })?;
        // Windows paths are case-insensitive, so “Video” and “video” would quietly merge.
        if category.enabled {
            let key = category.folder.to_lowercase();
            if let Some(previous) = seen_folders.insert(key, category.name.clone()) {
                return Err((
                    Some(index),
                    format!(
                        "Folder “{}” is used by both “{previous}” and “{}”. Give each enabled category its own folder.",
                        category.folder, category.name
                    ),
                ));
            }
        }
        if category.id == "other" {
            // “Other” is the catch-all for unmatched files; extensions typed there would be dead.
            category.extensions = Vec::new();
            categories.push(category);
            continue;
        }
        let raw_ext = state.ext_texts.get(index).cloned().unwrap_or_default();
        for token in raw_ext
            .split([',', ';', ' '])
            .map(str::trim)
            .filter(|token| !token.is_empty())
        {
            if normalize_extension(token).is_none() {
                return Err((
                    Some(index),
                    format!(
                        "“{token}” in category “{}” is not a valid extension.",
                        category.name
                    ),
                ));
            }
        }
        category.extensions = parse_extension_list(&raw_ext);
        if category.enabled {
            for ext in &category.extensions {
                if let Some(previous) = seen.insert(ext.clone(), category.name.clone()) {
                    return Err((
                        Some(index),
                        format!(
                            "Extension “.{ext}” is listed in both “{previous}” and “{}”. Keep each extension in one enabled category.",
                            category.name
                        ),
                    ));
                }
            }
        }
        categories.push(category);
    }
    state.form.categories = categories;
    Ok(())
}

fn parse_time_text(text: &str) -> Option<NaiveTime> {
    let t = text.trim();
    NaiveTime::parse_from_str(t, "%H:%M")
        .or_else(|_| NaiveTime::parse_from_str(t, "%H:%M:%S"))
        .ok()
}

fn parse_date_text(text: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(text.trim(), "%Y-%m-%d").ok()
}

fn load_scheduler_for_queue(state: &mut SchedulerState, snap: &UiSnapshot, qid: i64) {
    state.loaded_for = Some(qid);
    state.schedule_id = None;
    state.pending_new = false;
    state.error = None;
    if let Some(queue) = snap.queues.iter().find(|q| q.id == qid) {
        state.edit_max = queue.max_concurrent;
    }
    let tomorrow = Local::now().date_naive() + ChronoDuration::days(1);
    state.enabled = true;
    state.weekly = true;
    state.once_date = tomorrow.format("%Y-%m-%d").to_string();
    state.weekdays = [true, true, true, true, true, false, false];
    state.start_time = "02:00".to_string();
    state.stop_enabled = false;
    state.stop_time = "06:00".to_string();
    state.retries_text = "3".to_string();
    state.after_finish = AfterFinish::None;
    if let Some(schedule) = snap.schedules.iter().find(|s| s.queue_id == qid) {
        state.schedule_id = Some(schedule.id);
        state.enabled = schedule.enabled;
        match &schedule.start {
            ScheduleStart::Once { date, time } => {
                state.weekly = false;
                state.once_date = date.format("%Y-%m-%d").to_string();
                state.start_time = time.format("%H:%M").to_string();
            }
            ScheduleStart::Weekly { days, time } => {
                state.weekly = true;
                state.weekdays = *days;
                state.start_time = time.format("%H:%M").to_string();
            }
        }
        state.stop_enabled = schedule.stop_time.is_some();
        if let Some(stop) = schedule.stop_time {
            state.stop_time = stop.format("%H:%M").to_string();
        }
        state.retries_text = schedule
            .retries
            .map(|r| r.to_string())
            .unwrap_or_else(|| "3".to_string());
        state.after_finish = schedule.after_finish;
    }
}

fn schedule_draft_from_state(
    state: &SchedulerState,
    queue_id: i64,
) -> Result<ScheduleDraft, String> {
    let start_time = parse_time_text(&state.start_time)
        .ok_or_else(|| "Start time must be HH:MM (24-hour), for example 02:30.".to_string())?;
    let start = if state.weekly {
        ScheduleStart::Weekly {
            days: state.weekdays,
            time: start_time,
        }
    } else {
        let date = parse_date_text(&state.once_date)
            .ok_or_else(|| "Date must be YYYY-MM-DD, for example 2026-12-17.".to_string())?;
        ScheduleStart::Once {
            date,
            time: start_time,
        }
    };
    let stop_time =
        if state.stop_enabled {
            Some(parse_time_text(&state.stop_time).ok_or_else(|| {
                "Stop time must be HH:MM (24-hour), for example 06:00.".to_string()
            })?)
        } else {
            None
        };
    let retries_trim = state.retries_text.trim();
    let retries = if retries_trim.is_empty() {
        None
    } else {
        Some(
            retries_trim
                .parse::<u32>()
                .map_err(|_| "Retries must be a whole number.".to_string())?,
        )
    };
    Ok(ScheduleDraft {
        queue_id,
        enabled: state.enabled,
        start,
        stop_time,
        retries,
        after_finish: state.after_finish,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings_state() -> SettingsState {
        let mut state = SettingsState::new();
        state.form = Settings::default();
        state.ext_texts = state
            .form
            .categories
            .iter()
            .map(|c| c.extensions.join(", "))
            .collect();
        state
    }

    #[test]
    fn duplicate_enabled_folder_names_are_rejected_case_insensitively() {
        let mut state = settings_state();
        let video_enabled = state
            .form
            .categories
            .iter()
            .find(|c| c.id == "video")
            .map(|c| c.enabled)
            .unwrap();
        assert!(video_enabled);
        let other = state
            .form
            .categories
            .iter_mut()
            .find(|c| c.id == "other")
            .unwrap();
        assert!(other.enabled);
        other.folder = "video".to_string();
        let err = validate_settings_form(&mut state).unwrap_err();
        assert!(err.contains("Video") && err.contains("Other"), "{err}");
    }

    #[test]
    fn relative_custom_torrent_folder_is_rejected() {
        let mut state = settings_state();
        state.form.default_torrent_dir = "relative\\Torrents".to_string();
        let err = validate_settings_form(&mut state).unwrap_err();
        assert!(err.contains("Default torrent folder"), "{err}");
        assert_eq!(state.error_category, None);
    }

    #[test]
    fn other_extensions_are_stripped() {
        let mut state = settings_state();
        let index = state
            .form
            .categories
            .iter()
            .position(|c| c.id == "other")
            .unwrap();
        state.ext_texts[index] = "mp4, bin".to_string();
        validate_settings_form(&mut state).unwrap();
        let other = state
            .form
            .categories
            .iter()
            .find(|c| c.id == "other")
            .unwrap();
        assert!(other.extensions.is_empty());
    }
}
