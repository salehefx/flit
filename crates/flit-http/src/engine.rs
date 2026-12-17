use std::fmt;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use flit_core::{
    numbered_filename, rename_no_replace, rename_replace, CheckpointData, ConflictResolution,
    HttpResume, ProbeInfo, SegmentState,
};
use reqwest::header::{CONTENT_LENGTH, CONTENT_RANGE, ETAG, IF_RANGE, LAST_MODIFIED, RANGE};
use reqwest::Client;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::error::{is_disk_full, is_transient_status, HttpError};
use crate::limiter::RateLimiter;
use crate::probe::{
    get_request, header_string, parse_content_range, probe_url, resolve_filename, sleep_or_cancel,
    READ_TIMEOUT, REQUEST_TIMEOUT,
};

pub const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);
pub const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(1);
const MAX_SEGMENT_FAILURES: u32 = 6;
const MIN_SEGMENT_BYTES: u64 = 256 * 1024;

pub fn build_client() -> reqwest::Result<Client> {
    Client::builder()
        .http1_only()
        .connect_timeout(Duration::from_secs(15))
        .pool_max_idle_per_host(16)
        .pool_idle_timeout(Duration::from_secs(30))
        .build()
}

/// Resolves the destination directory from the final filename. Used by the app to sort new
/// normal downloads into category folders without teaching the HTTP engine about categories.
#[derive(Clone)]
pub struct FolderResolver(Arc<dyn Fn(&str) -> PathBuf + Send + Sync>);

impl FolderResolver {
    pub fn new(resolve: impl Fn(&str) -> PathBuf + Send + Sync + 'static) -> Self {
        Self(Arc::new(resolve))
    }

    pub fn resolve(&self, filename: &str) -> PathBuf {
        (self.0)(filename)
    }
}

impl fmt::Debug for FolderResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FolderResolver(..)")
    }
}

#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub download_id: uuid::Uuid,
    pub url: String,
    /// Destination folder, or the root placeholder when `folder_resolver` is used for fresh
    /// downloads.
    pub dest_dir: PathBuf,
    pub filename_override: Option<String>,
    pub connections: u32,
    pub headers: Vec<(String, String)>,
    pub conflict_resolution: ConflictResolution,
    pub resume: Option<HttpResume>,
    /// Only consulted for fresh downloads; resume uses the already stored `dest_dir`.
    pub folder_resolver: Option<FolderResolver>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentProgress {
    pub start: u64,
    pub end: u64,
    pub position: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressSnapshot {
    pub segments: Vec<SegmentProgress>,
    pub downloaded: u64,
    pub total: Option<u64>,
    pub resumable: bool,
    pub single_stream: bool,
}

#[derive(Debug, Clone)]
pub enum DownloadEvent {
    /// Final destination directory chosen for a fresh download (after applying a folder resolver).
    Destination {
        dest_dir: PathBuf,
        filename: String,
    },
    Probe(ProbeInfo),
    Progress(ProgressSnapshot),
    Checkpoint(CheckpointData),
}

#[derive(Debug)]
pub enum HttpOutcome {
    Completed {
        path: PathBuf,
        size: u64,
        probe: ProbeInfo,
    },
    Paused {
        checkpoint: CheckpointData,
        probe: Option<ProbeInfo>,
    },
    /// An existing destination file needs a user decision between overwrite and keep-both.
    /// When `complete` is false, no work has been started for a fresh download (no part file
    /// exists) or the existing part was left untouched for a resume. When `complete` is true,
    /// all bytes are in `part_path` and the service can move it directly after the decision.
    NeedsDecision {
        final_path: PathBuf,
        part_path: PathBuf,
        complete: bool,
        probe: ProbeInfo,
        checkpoint: CheckpointData,
    },
    Failed {
        error: HttpError,
        checkpoint: CheckpointData,
        probe: Option<ProbeInfo>,
    },
}

fn emit(events: &Option<mpsc::UnboundedSender<DownloadEvent>>, event: DownloadEvent) {
    if let Some(tx) = events {
        let _ = tx.send(event);
    }
}

fn initial_segments(total: u64, connections: u32) -> Vec<SegmentState> {
    if total == 0 {
        return Vec::new();
    }
    let requested = connections.clamp(1, 32) as u64;
    let by_size = (total / MIN_SEGMENT_BYTES).max(1);
    let count = requested.min(by_size).min(total).max(1);
    let base = total / count;
    let rem = total % count;
    let mut out = Vec::with_capacity(count as usize);
    let mut start = 0u64;
    for i in 0..count {
        let len = base + u64::from(i < rem);
        let end = start + len;
        out.push(SegmentState::new(start, end));
        start = end;
    }
    out
}

struct GateState {
    parking: bool,
    writers: usize,
}

/// Lets workers write chunks without ever conflicting with a checkpoint's fsync + snapshot.
struct WriteGate {
    state: Mutex<GateState>,
}

struct WriteGuard<'a> {
    gate: &'a WriteGate,
}

impl WriteGate {
    fn new() -> Self {
        Self {
            state: Mutex::new(GateState {
                parking: false,
                writers: 0,
            }),
        }
    }

    async fn begin_write(&self, cancel: &CancellationToken) -> Option<WriteGuard<'_>> {
        loop {
            if cancel.is_cancelled() {
                return None;
            }
            {
                let mut state = self.state.lock().unwrap();
                if !state.parking {
                    state.writers += 1;
                    return Some(WriteGuard { gate: self });
                }
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    fn end_write(&self) {
        let mut state = self.state.lock().unwrap();
        state.writers = state.writers.saturating_sub(1);
    }

    async fn start_checkpoint(&self) {
        loop {
            {
                let mut state = self.state.lock().unwrap();
                state.parking = true;
                if state.writers == 0 {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    fn end_checkpoint(&self) {
        let mut state = self.state.lock().unwrap();
        state.parking = false;
    }
}

impl Drop for WriteGuard<'_> {
    fn drop(&mut self) {
        self.gate.end_write();
    }
}

#[cfg(windows)]
fn write_all_at(file: &File, data: &[u8], offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut written = 0usize;
    while written < data.len() {
        let n = file.seek_write(&data[written..], offset + written as u64)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write file chunk",
            ));
        }
        written += n;
    }
    Ok(())
}

#[cfg(unix)]
fn write_all_at(file: &File, data: &[u8], offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    let mut written = 0usize;
    while written < data.len() {
        let n = file.write_at(&data[written..], offset + written as u64)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write file chunk",
            ));
        }
        written += n;
    }
    Ok(())
}

async fn spawn_write(file: Arc<File>, data: Bytes, offset: u64) -> Result<(), HttpError> {
    tokio::task::spawn_blocking(move || write_all_at(&file, &data, offset))
        .await
        .map_err(|e| HttpError::Io(e.to_string()))?
        .map_err(|e| {
            if is_disk_full(&e) {
                HttpError::DiskFull
            } else {
                HttpError::Io(e.to_string())
            }
        })
}

async fn sync_file(file: Arc<File>) -> Result<(), HttpError> {
    tokio::task::spawn_blocking(move || file.sync_data())
        .await
        .map_err(|e| HttpError::Io(e.to_string()))?
        .map_err(|e| HttpError::Io(e.to_string()))
}

#[derive(Clone)]
struct WorkerCtx {
    client: Client,
    url: String,
    headers: Vec<(String, String)>,
    file: Arc<File>,
    gate: Arc<WriteGate>,
    local_limiter: Arc<RateLimiter>,
    global_limiter: Option<Arc<RateLimiter>>,
    /// Strong ETag used for If-Range and exact validator comparison.
    strong_etag: Option<String>,
    last_modified: Option<String>,
    expected_total: Option<u64>,
}

fn retry_backoff(failures: u32) -> Duration {
    let exp = failures.saturating_sub(1).min(4);
    Duration::from_millis(200u64.saturating_mul(1u64 << exp))
}

fn snapshot_progress(
    positions: &[Arc<AtomicU64>],
    segments: &[SegmentState],
    total: Option<u64>,
    resumable: bool,
) -> ProgressSnapshot {
    let mut downloaded = 0u64;
    let mut segs = Vec::with_capacity(segments.len());
    for (i, seg) in segments.iter().enumerate() {
        let pos = positions
            .get(i)
            .map(|p| p.load(Ordering::SeqCst))
            .unwrap_or(seg.start)
            .clamp(seg.start, seg.end);
        downloaded = downloaded.saturating_add(pos.saturating_sub(seg.start));
        segs.push(SegmentProgress {
            start: seg.start,
            end: seg.end,
            position: pos,
        });
    }
    ProgressSnapshot {
        segments: segs,
        downloaded,
        total,
        resumable,
        single_stream: false,
    }
}

fn checkpoint_from_positions(
    positions: &[Arc<AtomicU64>],
    segments: &[SegmentState],
    total: Option<u64>,
    resumable: bool,
) -> CheckpointData {
    let mut out = Vec::with_capacity(segments.len());
    for (i, seg) in segments.iter().enumerate() {
        let durable = positions
            .get(i)
            .map(|p| p.load(Ordering::SeqCst))
            .unwrap_or(seg.start)
            .clamp(seg.start, seg.end);
        out.push(SegmentState {
            start: seg.start,
            end: seg.end,
            durable,
        });
    }
    CheckpointData::from_segments(out, total, resumable)
}

async fn flush_checkpoint(
    gate: &WriteGate,
    file: &Arc<File>,
    positions: &[Arc<AtomicU64>],
    segments: &[SegmentState],
    total: Option<u64>,
    resumable: bool,
) -> Result<CheckpointData, HttpError> {
    gate.start_checkpoint().await;
    let sync_result = sync_file(file.clone()).await;
    let cp = checkpoint_from_positions(positions, segments, total, resumable);
    gate.end_checkpoint();
    sync_result?;
    Ok(cp)
}

async fn run_range_worker(
    ctx: WorkerCtx,
    start: u64,
    end: u64,
    position: Arc<AtomicU64>,
    cancel: CancellationToken,
) -> Result<(), HttpError> {
    let mut pos = position.load(Ordering::SeqCst).clamp(start, end);
    if pos >= end {
        return Ok(());
    }
    let mut failures = 0u32;

    'attempt: loop {
        if pos >= end {
            return Ok(());
        }
        if cancel.is_cancelled() {
            return Ok(());
        }
        let pos_before = pos;

        let mut rb = get_request(&ctx.client, &ctx.url, &ctx.headers)
            .header(RANGE, format!("bytes={}-{}", pos, end - 1));
        if let Some(etag) = &ctx.strong_etag {
            rb = rb.header(IF_RANGE, etag.clone());
        } else if let Some(lm) = &ctx.last_modified {
            rb = rb.header(IF_RANGE, lm.clone());
        }

        let send_result = tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            r = tokio::time::timeout(REQUEST_TIMEOUT, rb.send()) => r,
        };
        let mut resp = match send_result {
            Err(_) => {
                failures += 1;
                if failures >= MAX_SEGMENT_FAILURES {
                    return Err(HttpError::Network(
                        "request timed out repeatedly".to_string(),
                    ));
                }
                if !sleep_or_cancel(retry_backoff(failures), &cancel).await {
                    return Ok(());
                }
                continue 'attempt;
            }
            Ok(Err(e)) => {
                let err = if e.is_builder() {
                    HttpError::InvalidUrl(e.to_string())
                } else {
                    HttpError::Network(e.to_string())
                };
                if !err.is_transient() {
                    return Err(err);
                }
                failures += 1;
                if failures >= MAX_SEGMENT_FAILURES {
                    return Err(err);
                }
                if !sleep_or_cancel(retry_backoff(failures), &cancel).await {
                    return Ok(());
                }
                continue 'attempt;
            }
            Ok(Ok(resp)) => resp,
        };

        let status = resp.status().as_u16();
        if status != 206 {
            match status {
                200 => {
                    // If-Range mismatch returns 200: the remote file changed.
                    if ctx.strong_etag.is_some() || ctx.last_modified.is_some() {
                        return Err(HttpError::FileChanged);
                    }
                    return Err(HttpError::RangeUnsupported);
                }
                416 => return Err(HttpError::FileChanged),
                code if is_transient_status(code) => {
                    failures += 1;
                    if failures >= MAX_SEGMENT_FAILURES {
                        return Err(HttpError::HttpStatus(code));
                    }
                    if !sleep_or_cancel(retry_backoff(failures), &cancel).await {
                        return Ok(());
                    }
                    continue 'attempt;
                }
                code => return Err(HttpError::HttpStatus(code)),
            }
        }

        let cr = match header_string(resp.headers(), CONTENT_RANGE) {
            Some(value) => parse_content_range(&value)?,
            None => {
                return Err(HttpError::InvalidContentRange(
                    "missing Content-Range on 206 response".into(),
                ))
            }
        };
        if cr.start != pos {
            return Err(HttpError::FileChanged);
        }
        if let Some(expected) = ctx.expected_total {
            if cr.total != Some(expected) {
                return Err(HttpError::FileChanged);
            }
        }
        if let Some(saved) = &ctx.strong_etag {
            if let Some(got) = header_string(resp.headers(), ETAG) {
                if got != *saved {
                    return Err(HttpError::FileChanged);
                }
            }
        }
        if let Some(saved) = &ctx.last_modified {
            if let Some(got) = header_string(resp.headers(), LAST_MODIFIED) {
                if got != *saved {
                    return Err(HttpError::FileChanged);
                }
            }
        }

        'read: loop {
            if pos >= end {
                return Ok(());
            }
            if cancel.is_cancelled() {
                return Ok(());
            }
            let chunk_result = tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                r = tokio::time::timeout(READ_TIMEOUT, resp.chunk()) => r,
            };
            match chunk_result {
                Ok(Ok(Some(bytes))) => {
                    if bytes.is_empty() {
                        continue;
                    }
                    let remaining = end - pos;
                    let take = (bytes.len() as u64).min(remaining) as usize;
                    if !ctx.local_limiter.acquire(take as u64, &cancel).await {
                        return Ok(());
                    }
                    if let Some(global) = &ctx.global_limiter {
                        if !global.acquire(take as u64, &cancel).await {
                            return Ok(());
                        }
                    }
                    let data = bytes.slice(..take);
                    let guard = match ctx.gate.begin_write(&cancel).await {
                        Some(guard) => guard,
                        None => return Ok(()),
                    };
                    let write_result = spawn_write(ctx.file.clone(), data, pos).await;
                    drop(guard);
                    write_result?;
                    pos += take as u64;
                    position.store(pos, Ordering::SeqCst);
                    failures = 0;
                    if pos >= end {
                        return Ok(());
                    }
                }
                Ok(Ok(None)) => {
                    // Clean EOF before our range ended: reconnect from `pos`.
                    break 'read;
                }
                Ok(Err(_)) => {
                    // Network read error: reconnect from `pos`.
                    break 'read;
                }
                Err(_) => {
                    // Read stalled: reconnect from `pos`.
                    break 'read;
                }
            }
        }

        // The response ended before this segment was complete.
        if pos == pos_before {
            failures += 1;
            if failures >= MAX_SEGMENT_FAILURES {
                return Err(HttpError::Network(format!(
                    "connection closed repeatedly before bytes {pos}..{end} arrived"
                )));
            }
        } else {
            // Made progress, so the next retry starts with a fresh budget.
            failures = 0;
        }
        if !sleep_or_cancel(retry_backoff(failures.max(1)), &cancel).await {
            return Ok(());
        }
    }
}

struct Prepared {
    probe: ProbeInfo,
    new_download: bool,
    segments: Vec<SegmentState>,
    dest_dir: PathBuf,
    final_path: PathBuf,
    part_path: PathBuf,
    /// Unnumbered desired filename, kept for further `KeepBoth` retries at finalization.
    base_filename: String,
    /// Atomically reserved part-file handle for fresh downloads.
    reserved_file: Option<File>,
    /// `Some(checkpoint)` when an existing final file requires an `Ask` decision before work.
    pending_conflict: Option<CheckpointData>,
}

async fn reserve_part_file(
    part_path: PathBuf,
    resumable: bool,
    total: u64,
) -> Result<File, std::io::Error> {
    tokio::task::spawn_blocking(move || -> std::io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&part_path)?;
        if resumable && total > 0 {
            if let Err(e) = file.set_len(total) {
                drop(file);
                let _ = std::fs::remove_file(&part_path);
                return Err(e);
            }
        }
        Ok(file)
    })
    .await
    .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())))
}

#[allow(clippy::result_large_err)]
async fn prepare_download(
    req: &HttpRequest,
    client: &Client,
) -> Result<Prepared, (HttpError, Option<ProbeInfo>)> {
    let resume = req
        .resume
        .clone()
        .filter(|r| r.probe.resumable && !r.segments.is_empty());

    if let Some(resume) = resume {
        if resume.probe.total_size.is_none() {
            return Err((
                HttpError::InvalidResume("resumable state has no total size".into()),
                Some(resume.probe),
            ));
        }
        let mut probe = resume.probe;
        let final_name = resolve_filename(req.filename_override.as_deref(), &probe.filename);
        probe.filename = final_name.clone();
        let dest_dir = req.dest_dir.clone();
        let final_path = dest_dir.join(&final_name);
        let part_path = dest_dir.join(format!("{final_name}.flit.part"));
        let segments = resume.segments;
        let checkpoint = CheckpointData::from_segments(
            segments.clone(),
            probe.total_size,
            probe.resumable && !segments.is_empty(),
        );
        let pending_conflict =
            if final_path.exists() && req.conflict_resolution == ConflictResolution::Ask {
                Some(checkpoint)
            } else {
                None
            };
        return Ok(Prepared {
            probe,
            new_download: false,
            segments,
            dest_dir,
            final_path,
            part_path,
            base_filename: final_name,
            reserved_file: None,
            pending_conflict,
        });
    }

    let mut probe = match probe_url(client, &req.url, &req.headers).await {
        Ok(probe) => probe,
        Err(err) => return Err((err, None)),
    };

    let candidate = resolve_filename(req.filename_override.as_deref(), &probe.filename);
    let dest_dir = match &req.folder_resolver {
        Some(resolver) => resolver.resolve(&candidate),
        None => req.dest_dir.clone(),
    };
    std::fs::create_dir_all(&dest_dir).map_err(|e| (HttpError::Io(e.to_string()), None))?;
    let segments = if probe.resumable {
        match probe.total_size {
            Some(total) if total > 0 => initial_segments(total, req.connections),
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };
    let total = probe.total_size.unwrap_or(0);
    let resumable = probe.resumable;

    for n in 0..10_000u32 {
        let name = if n == 0 {
            candidate.clone()
        } else {
            numbered_filename(&candidate, n)
        };
        let final_path = dest_dir.join(&name);
        let part_path = dest_dir.join(format!("{name}.flit.part"));

        if final_path.exists() {
            match req.conflict_resolution {
                ConflictResolution::Ask => {
                    probe.filename = name;
                    return Ok(Prepared {
                        probe,
                        new_download: true,
                        segments,
                        dest_dir,
                        final_path,
                        part_path,
                        base_filename: candidate,
                        reserved_file: None,
                        pending_conflict: Some(CheckpointData::empty()),
                    });
                }
                ConflictResolution::Overwrite => {
                    match reserve_part_file(part_path.clone(), resumable, total).await {
                        Ok(file) => {
                            probe.filename = name;
                            return Ok(Prepared {
                                probe,
                                new_download: true,
                                segments,
                                dest_dir,
                                final_path,
                                part_path,
                                base_filename: candidate,
                                reserved_file: Some(file),
                                pending_conflict: None,
                            });
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                            return Err((
                                HttpError::Io(format!(
                                    "another download is already writing {}",
                                    part_path.display()
                                )),
                                Some(probe),
                            ));
                        }
                        Err(e) => {
                            let err = if is_disk_full(&e) {
                                HttpError::DiskFull
                            } else {
                                HttpError::Io(e.to_string())
                            };
                            return Err((err, Some(probe)));
                        }
                    }
                }
                ConflictResolution::KeepBoth => continue,
            }
        } else {
            match reserve_part_file(part_path.clone(), resumable, total).await {
                Ok(file) => {
                    probe.filename = name;
                    return Ok(Prepared {
                        probe,
                        new_download: true,
                        segments,
                        dest_dir,
                        final_path,
                        part_path,
                        base_filename: candidate,
                        reserved_file: Some(file),
                        pending_conflict: None,
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    let err = if is_disk_full(&e) {
                        HttpError::DiskFull
                    } else {
                        HttpError::Io(e.to_string())
                    };
                    return Err((err, Some(probe)));
                }
            }
        }
    }

    Err((
        HttpError::Io(format!(
            "could not find an available filename for {candidate}"
        )),
        Some(probe),
    ))
}

enum FinalizeOutcome {
    Completed {
        path: PathBuf,
        filename: Option<String>,
    },
    NeedsDecision,
    Failed(HttpError),
}

fn finalize_blocking(
    conflict_resolution: ConflictResolution,
    base_filename: &str,
    final_path: &Path,
    part_path: &Path,
    desired_filename: &str,
) -> FinalizeOutcome {
    match conflict_resolution {
        ConflictResolution::Ask => {
            if final_path.exists() {
                return FinalizeOutcome::NeedsDecision;
            }
            match rename_no_replace(part_path, final_path) {
                Ok(()) => FinalizeOutcome::Completed {
                    path: final_path.to_path_buf(),
                    filename: None,
                },
                Err(e) => {
                    if final_path.exists() {
                        FinalizeOutcome::NeedsDecision
                    } else {
                        FinalizeOutcome::Failed(HttpError::Io(e.to_string()))
                    }
                }
            }
        }
        ConflictResolution::Overwrite => match rename_replace(part_path, final_path) {
            Ok(()) => FinalizeOutcome::Completed {
                path: final_path.to_path_buf(),
                filename: None,
            },
            Err(e) => FinalizeOutcome::Failed(HttpError::Io(e.to_string())),
        },
        ConflictResolution::KeepBoth => {
            if !final_path.exists() {
                match rename_no_replace(part_path, final_path) {
                    Ok(()) => {
                        return FinalizeOutcome::Completed {
                            path: final_path.to_path_buf(),
                            filename: Some(desired_filename.to_string()),
                        };
                    }
                    Err(e) => {
                        let exists_or_race =
                            final_path.exists() || e.kind() == std::io::ErrorKind::AlreadyExists;
                        if !exists_or_race {
                            return FinalizeOutcome::Failed(HttpError::Io(e.to_string()));
                        }
                    }
                }
            }
            let parent = final_path.parent().unwrap_or_else(|| Path::new(""));
            let mut last_error: Option<std::io::Error> = None;
            for n in 1..10_000u32 {
                let name = numbered_filename(base_filename, n);
                let candidate = parent.join(&name);
                if candidate.exists() {
                    continue;
                }
                match rename_no_replace(part_path, &candidate) {
                    Ok(()) => {
                        return FinalizeOutcome::Completed {
                            path: candidate,
                            filename: Some(name),
                        };
                    }
                    Err(e) => {
                        if candidate.exists() || e.kind() == std::io::ErrorKind::AlreadyExists {
                            last_error = Some(e);
                            continue;
                        }
                        return FinalizeOutcome::Failed(HttpError::Io(e.to_string()));
                    }
                }
            }
            FinalizeOutcome::Failed(HttpError::Io(match last_error {
                Some(e) => format!("could not move part file to a free name: {e}"),
                None => "could not find an available filename".to_string(),
            }))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn finalize_part(
    conflict_resolution: ConflictResolution,
    base_filename: String,
    final_path: PathBuf,
    part_path: PathBuf,
    probe: ProbeInfo,
    size: u64,
    checkpoint: CheckpointData,
) -> HttpOutcome {
    let desired_filename = probe.filename.clone();
    let blocking_final = final_path.clone();
    let blocking_part = part_path.clone();
    let joined = tokio::task::spawn_blocking(move || {
        finalize_blocking(
            conflict_resolution,
            &base_filename,
            &blocking_final,
            &blocking_part,
            &desired_filename,
        )
    })
    .await;

    match joined {
        Ok(FinalizeOutcome::Completed { path, filename }) => {
            let mut completed_probe = probe;
            if let Some(name) = filename {
                completed_probe.filename = name;
            }
            HttpOutcome::Completed {
                path,
                size,
                probe: completed_probe,
            }
        }
        Ok(FinalizeOutcome::NeedsDecision) => HttpOutcome::NeedsDecision {
            final_path,
            part_path,
            complete: true,
            probe,
            checkpoint,
        },
        Ok(FinalizeOutcome::Failed(error)) => HttpOutcome::Failed {
            error,
            checkpoint,
            probe: Some(probe),
        },
        Err(join_err) => HttpOutcome::Failed {
            error: HttpError::Io(format!("finalize task failed: {join_err}")),
            checkpoint,
            probe: Some(probe),
        },
    }
}

pub async fn run_download(
    req: HttpRequest,
    client: &Client,
    external_cancel: CancellationToken,
    local_limiter: Arc<RateLimiter>,
    global_limiter: Option<Arc<RateLimiter>>,
    events: Option<mpsc::UnboundedSender<DownloadEvent>>,
) -> HttpOutcome {
    if external_cancel.is_cancelled() {
        if let Some(resume) = &req.resume {
            return HttpOutcome::Paused {
                checkpoint: CheckpointData::from_segments(
                    resume.segments.clone(),
                    resume.probe.total_size,
                    resume.probe.resumable && !resume.segments.is_empty(),
                ),
                probe: Some(resume.probe.clone()),
            };
        }
        return HttpOutcome::Paused {
            checkpoint: CheckpointData::empty(),
            probe: None,
        };
    }

    let prepared = match prepare_download(&req, client).await {
        Ok(prepared) => prepared,
        Err((error, probe)) => {
            return HttpOutcome::Failed {
                checkpoint: CheckpointData::empty(),
                probe,
                error,
            }
        }
    };
    emit(
        &events,
        DownloadEvent::Destination {
            dest_dir: prepared.dest_dir.clone(),
            filename: prepared.probe.filename.clone(),
        },
    );
    emit(&events, DownloadEvent::Probe(prepared.probe.clone()));

    let Prepared {
        probe,
        new_download,
        segments,
        dest_dir: _,
        final_path,
        part_path,
        base_filename,
        reserved_file,
        pending_conflict,
    } = prepared;

    if let Some(checkpoint) = pending_conflict {
        return HttpOutcome::NeedsDecision {
            final_path,
            part_path,
            complete: false,
            probe,
            checkpoint,
        };
    }

    let conflict_resolution = req.conflict_resolution;
    let probe_for_outcome = Some(probe.clone());

    // Fresh downloads use the atomically reserved part handle; resumes open the existing part.
    let file = if new_download {
        match reserved_file {
            Some(file) => Arc::new(file),
            None => {
                return HttpOutcome::Failed {
                    checkpoint: CheckpointData::empty(),
                    probe: probe_for_outcome,
                    error: HttpError::Io("part file was not reserved".into()),
                };
            }
        }
    } else {
        let part_path = part_path.clone();
        let total = probe.total_size.unwrap_or(0);
        let opened = tokio::task::spawn_blocking(move || -> Result<File, std::io::Error> {
            let file = OpenOptions::new().read(true).write(true).open(&part_path)?;
            let len = file.metadata()?.len();
            if len != total {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("part file length {len} does not match expected {total}"),
                ));
            }
            Ok(file)
        })
        .await;
        match opened {
            Ok(Ok(file)) => Arc::new(file),
            Ok(Err(e)) => {
                return HttpOutcome::Failed {
                    checkpoint: CheckpointData::empty(),
                    probe: probe_for_outcome,
                    error: HttpError::InvalidResume(e.to_string()),
                };
            }
            Err(e) => {
                return HttpOutcome::Failed {
                    checkpoint: CheckpointData::empty(),
                    probe: probe_for_outcome,
                    error: HttpError::Io(e.to_string()),
                };
            }
        }
    };

    if !probe.resumable {
        return run_single_stream(
            req,
            client,
            &probe,
            file,
            part_path,
            final_path,
            base_filename,
            conflict_resolution,
            external_cancel,
            local_limiter,
            global_limiter,
            events,
        )
        .await;
    }

    // Resumable range download.
    let Some(total) = probe.total_size else {
        return HttpOutcome::Failed {
            checkpoint: CheckpointData::empty(),
            probe: probe_for_outcome,
            error: HttpError::InvalidResume("resumable probe missing size".into()),
        };
    };

    let mut plan_segments = if segments.is_empty() {
        initial_segments(total, req.connections)
    } else {
        segments
    };
    for seg in &mut plan_segments {
        seg.end = seg.end.min(total);
        seg.start = seg.start.min(seg.end);
        seg.durable = seg.durable.clamp(seg.start, seg.end);
    }
    plan_segments.retain(|s| s.start < s.end);
    plan_segments.sort_by_key(|s| s.start);

    let positions: Vec<Arc<AtomicU64>> = plan_segments
        .iter()
        .map(|seg| Arc::new(AtomicU64::new(seg.durable)))
        .collect();

    if total == 0 {
        let _ = sync_file(file.clone()).await;
        drop(file);
        let checkpoint = CheckpointData::from_segments(Vec::new(), Some(0), true);
        return finalize_part(
            conflict_resolution,
            base_filename,
            final_path,
            part_path,
            probe,
            0,
            checkpoint,
        )
        .await;
    }

    let gate = Arc::new(WriteGate::new());
    let internal_cancel = CancellationToken::new();
    let strong_etag = probe
        .etag
        .clone()
        .filter(|e| !e.trim_start().starts_with("W/"));
    let ctx = WorkerCtx {
        client: client.clone(),
        url: probe.final_url.clone(),
        headers: req.headers.clone(),
        file: file.clone(),
        gate: gate.clone(),
        local_limiter: local_limiter.clone(),
        global_limiter: global_limiter.clone(),
        strong_etag,
        last_modified: probe.last_modified.clone(),
        expected_total: Some(total),
    };

    let mut join_set = JoinSet::new();
    for (i, seg) in plan_segments.iter().enumerate() {
        let start = seg.start;
        let end = seg.end;
        let pos = positions[i].clone();
        let wctx = ctx.clone();
        let wcancel = internal_cancel.child_token();
        join_set.spawn(async move { run_range_worker(wctx, start, end, pos, wcancel).await });
    }
    let mut remaining = plan_segments.len();

    let mut progress_tick = tokio::time::interval(PROGRESS_INTERVAL);
    progress_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    progress_tick.tick().await;
    let mut checkpoint_tick = tokio::time::interval(CHECKPOINT_INTERVAL);
    checkpoint_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    checkpoint_tick.tick().await;

    let mut failure: Option<HttpError> = None;
    let mut paused = false;

    loop {
        if remaining == 0 {
            break;
        }
        tokio::select! {
            biased;
            _ = external_cancel.cancelled() => {
                paused = true;
                internal_cancel.cancel();
                while join_set.join_next().await.is_some() {}
                break;
            }
            joined = join_set.join_next() => {
                match joined {
                    Some(Ok(Ok(()))) => {
                        remaining = remaining.saturating_sub(1);
                    }
                    Some(Ok(Err(err))) => {
                        failure = Some(err);
                        internal_cancel.cancel();
                        while join_set.join_next().await.is_some() {}
                        break;
                    }
                    Some(Err(join_err)) => {
                        failure = Some(HttpError::Io(format!("download worker task failed: {join_err}")));
                        internal_cancel.cancel();
                        while join_set.join_next().await.is_some() {}
                        break;
                    }
                    None => {
                        remaining = 0;
                    }
                }
            }
            _ = progress_tick.tick() => {
                let snap = snapshot_progress(&positions, &plan_segments, Some(total), true);
                emit(&events, DownloadEvent::Progress(snap));
            }
            _ = checkpoint_tick.tick() => {
                match flush_checkpoint(&gate, &file, &positions, &plan_segments, Some(total), true).await {
                    Ok(cp) => emit(&events, DownloadEvent::Checkpoint(cp)),
                    Err(err) => {
                        failure = Some(err);
                        internal_cancel.cancel();
                        while join_set.join_next().await.is_some() {}
                        break;
                    }
                }
            }
        }
    }

    // Make sure all workers are done before the final checkpoint/rename.
    if !join_set.is_empty() {
        internal_cancel.cancel();
        while let Some(joined) = join_set.join_next().await {
            if let Ok(Err(err)) = joined {
                if failure.is_none() {
                    failure = Some(err);
                }
            }
        }
    }

    let final_checkpoint =
        match flush_checkpoint(&gate, &file, &positions, &plan_segments, Some(total), true).await {
            Ok(cp) => cp,
            Err(err) => {
                return HttpOutcome::Failed {
                    checkpoint: checkpoint_from_positions(
                        &positions,
                        &plan_segments,
                        Some(total),
                        true,
                    ),
                    probe: probe_for_outcome,
                    error: err,
                };
            }
        };

    if let Some(err) = failure {
        return HttpOutcome::Failed {
            checkpoint: final_checkpoint,
            probe: probe_for_outcome,
            error: err,
        };
    }
    if paused {
        return HttpOutcome::Paused {
            checkpoint: final_checkpoint,
            probe: probe_for_outcome,
        };
    }

    // All workers finished successfully. Drop our file handle, then move the part file into place.
    drop(ctx);
    drop(file);
    finalize_part(
        conflict_resolution,
        base_filename,
        final_path,
        part_path,
        probe,
        total,
        final_checkpoint,
    )
    .await
}

async fn single_failed(
    file: Arc<File>,
    part_path: PathBuf,
    probe: Option<ProbeInfo>,
    error: HttpError,
) -> HttpOutcome {
    drop(file);
    let _ = tokio::fs::remove_file(&part_path).await;
    HttpOutcome::Failed {
        checkpoint: CheckpointData::empty(),
        probe,
        error,
    }
}

async fn single_paused(
    file: Arc<File>,
    part_path: PathBuf,
    probe: Option<ProbeInfo>,
) -> HttpOutcome {
    drop(file);
    let _ = tokio::fs::remove_file(&part_path).await;
    HttpOutcome::Paused {
        checkpoint: CheckpointData::empty(),
        probe,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_single_stream(
    req: HttpRequest,
    client: &Client,
    probe: &ProbeInfo,
    file: Arc<File>,
    part_path: PathBuf,
    final_path: PathBuf,
    base_filename: String,
    conflict_resolution: ConflictResolution,
    cancel: CancellationToken,
    local_limiter: Arc<RateLimiter>,
    global_limiter: Option<Arc<RateLimiter>>,
    events: Option<mpsc::UnboundedSender<DownloadEvent>>,
) -> HttpOutcome {
    let probe_out = Some(probe.clone());

    if cancel.is_cancelled() {
        return single_paused(file, part_path, probe_out).await;
    }

    let rb = get_request(client, &probe.final_url, &req.headers);
    let send_result = tokio::select! {
        _ = cancel.cancelled() => {
            return single_paused(file, part_path, probe_out).await;
        }
        r = tokio::time::timeout(REQUEST_TIMEOUT, rb.send()) => r,
    };
    let mut resp = match send_result {
        Err(_) => {
            return single_failed(
                file,
                part_path,
                probe_out,
                HttpError::Network("request timed out".into()),
            )
            .await;
        }
        Ok(Err(e)) => {
            return single_failed(
                file,
                part_path,
                probe_out,
                HttpError::Network(e.to_string()),
            )
            .await;
        }
        Ok(Ok(resp)) => resp,
    };

    let status = resp.status().as_u16();
    if status != 200 && status != 206 {
        let err = if is_transient_status(status) || (400..500).contains(&status) {
            HttpError::HttpStatus(status)
        } else {
            HttpError::UnexpectedStatus(status)
        };
        return single_failed(file, part_path, probe_out, err).await;
    }

    let expected = header_string(resp.headers(), CONTENT_LENGTH)
        .and_then(|v| v.parse::<u64>().ok())
        .or(probe.total_size);
    let mut pos = 0u64;
    let mut progress_tick = tokio::time::interval(PROGRESS_INTERVAL);
    progress_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    progress_tick.tick().await;

    let mut failed: Option<HttpError> = None;
    loop {
        if cancel.is_cancelled() {
            break;
        }
        let step = tokio::select! {
            biased;
            _ = cancel.cancelled() => { break; }
            _ = progress_tick.tick() => {
                emit(&events, DownloadEvent::Progress(ProgressSnapshot {
                    segments: Vec::new(),
                    downloaded: pos,
                    total: expected,
                    resumable: false,
                    single_stream: true,
                }));
                continue;
            }
            r = tokio::time::timeout(READ_TIMEOUT, resp.chunk()) => r,
        };
        match step {
            Err(_) => {
                failed = Some(HttpError::Network("read timed out".into()));
                break;
            }
            Ok(Err(e)) => {
                failed = Some(HttpError::Network(e.to_string()));
                break;
            }
            Ok(Ok(None)) => break,
            Ok(Ok(Some(bytes))) => {
                if bytes.is_empty() {
                    continue;
                }
                if !local_limiter.acquire(bytes.len() as u64, &cancel).await {
                    break;
                }
                if let Some(global) = &global_limiter {
                    if !global.acquire(bytes.len() as u64, &cancel).await {
                        break;
                    }
                }
                let take = bytes.len() as u64;
                if let Err(err) = spawn_write(file.clone(), bytes, pos).await {
                    failed = Some(err);
                    break;
                }
                pos += take;
            }
        }
    }

    if failed.is_none() && !cancel.is_cancelled() {
        emit(
            &events,
            DownloadEvent::Progress(ProgressSnapshot {
                segments: Vec::new(),
                downloaded: pos,
                total: expected.or(Some(pos)),
                resumable: false,
                single_stream: true,
            }),
        );
    }

    if cancel.is_cancelled() {
        return single_paused(file, part_path, probe_out).await;
    }
    if let Some(err) = failed {
        return single_failed(file, part_path, probe_out, err).await;
    }
    if let Some(expected) = expected {
        if pos != expected {
            return single_failed(
                file,
                part_path,
                probe_out,
                HttpError::Protocol(format!(
                    "connection closed after {pos} bytes, expected {expected}"
                )),
            )
            .await;
        }
    }
    if let Err(e) = sync_file(file.clone()).await {
        return single_failed(file, part_path, probe_out, e).await;
    }
    drop(file);
    finalize_part(
        conflict_resolution,
        base_filename,
        final_path,
        part_path,
        probe.clone(),
        pos,
        CheckpointData::empty(),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planner_covers_whole_file() {
        let segs = initial_segments(10_000_000, 8);
        assert_eq!(segs.len(), 8);
        assert_eq!(segs.first().unwrap().start, 0);
        assert_eq!(segs.last().unwrap().end, 10_000_000);
        let total: u64 = segs.iter().map(|s| s.len()).sum();
        assert_eq!(total, 10_000_000);
        for pair in segs.windows(2) {
            assert_eq!(pair[0].end, pair[1].start);
        }
    }

    #[test]
    fn planner_handles_small_and_zero_files() {
        assert!(initial_segments(0, 8).is_empty());
        let segs = initial_segments(100, 8);
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0], SegmentState::new(0, 100));
    }

    #[test]
    fn planner_even_split_with_remainder() {
        let segs = initial_segments(2_000_003, 4);
        assert_eq!(segs.len(), 4);
        assert_eq!(segs.iter().map(|s| s.len()).sum::<u64>(), 2_000_003);
        for pair in segs.windows(2) {
            assert!(pair[0].len() >= pair[1].len());
        }
    }
}
