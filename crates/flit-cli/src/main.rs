use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use flit_core::{
    now_unix, paths, CheckpointData, ConflictResolution, DownloadKind, DownloadRecord,
    DownloadStatus, HttpResume, ProbeInfo,
};
use flit_http::{
    build_client, probe_url, run_download, DownloadEvent, HttpOutcome, HttpRequest, RateLimiter,
};
use flit_store::Store;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn usage() -> &'static str {
    "flit-cli — headless development client for Flit\n\
     \n\
     USAGE:\n\
       flit-cli get <URL> [-o DIR] [--name NAME] [--connections N] [--limit BYTES_PER_SEC] [--db PATH]\n\
       flit-cli resume <DOWNLOAD_ID> [--connections N] [--limit BYTES_PER_SEC] [--db PATH]\n\
       flit-cli list [--db PATH]\n\
       flit-cli probe <URL>\n"
}

fn take_value(args: &[String], i: &mut usize, flag: &str) -> Result<String, String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("missing value after {flag}"))
}

fn parse_limit(text: &str) -> Result<u64, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("empty limit".into());
    }
    let (num, mult) = if let Some(v) = text.strip_suffix("MB") {
        (v, 1024.0 * 1024.0)
    } else if let Some(v) = text.strip_suffix("KB") {
        (v, 1024.0)
    } else if let Some(v) = text.strip_suffix("M") {
        (v, 1024.0 * 1024.0)
    } else if let Some(v) = text.strip_suffix("K") {
        (v, 1024.0)
    } else {
        (text, 1.0)
    };
    let value: f64 = num.parse().map_err(|_| format!("invalid limit: {text}"))?;
    if value < 0.0 || !value.is_finite() {
        return Err(format!("invalid limit: {text}"));
    }
    Ok((value * mult) as u64)
}

fn apply_outcome(record: &mut DownloadRecord, outcome: HttpOutcome) {
    match outcome {
        HttpOutcome::Completed { path, size, probe } => {
            record.status = DownloadStatus::Completed;
            record.filename = probe.filename;
            record.size = Some(size);
            record.downloaded = size;
            record.final_path = Some(path.to_string_lossy().to_string());
            record.error = None;
            record.resume = None;
            record.finished_at = Some(now_unix());
        }
        HttpOutcome::Paused { checkpoint, probe } => {
            record.status = DownloadStatus::Paused;
            record.error = None;
            apply_checkpoint(record, &checkpoint, probe, false);
        }
        HttpOutcome::NeedsDecision {
            complete,
            probe,
            final_path,
            ..
        } => {
            record.status = DownloadStatus::NeedsDecision;
            record.conflict_complete = complete;
            if !probe.filename.is_empty() {
                record.filename = probe.filename;
            }
            if !complete {
                record.conflict_resolution = ConflictResolution::Ask;
            }
            record.error = Some(format!(
                "destination already exists: {}; choose overwrite or keep both",
                final_path.display()
            ));
            record.finished_at = None;
        }
        HttpOutcome::Failed {
            error,
            checkpoint,
            probe,
        } => {
            record.status = DownloadStatus::Failed;
            record.error = Some(error.to_string());
            apply_checkpoint(record, &checkpoint, probe, true);
        }
    }
}

fn apply_checkpoint(
    record: &mut DownloadRecord,
    checkpoint: &CheckpointData,
    probe: Option<ProbeInfo>,
    _failed: bool,
) {
    if let Some(probe) = probe {
        record.filename = probe.filename.clone();
        record.size = checkpoint.total.or(record.size).or(probe.total_size);
        if checkpoint.resumable && !checkpoint.segments.is_empty() {
            record.resume = Some(HttpResume {
                probe,
                segments: checkpoint.segments.clone(),
            });
        } else {
            record.resume = None;
        }
    } else if checkpoint.resumable && !checkpoint.segments.is_empty() {
        if let Some(existing) = record.resume.as_mut() {
            existing.segments = checkpoint.segments.clone();
        }
    } else {
        record.resume = None;
    }
    record.downloaded = checkpoint.downloaded;
    if checkpoint.total.is_some() {
        record.size = checkpoint.total;
    }
}

async fn download_and_persist(
    store: &Store,
    mut record: DownloadRecord,
    req: HttpRequest,
    limit_bps: u64,
) -> Result<DownloadStatus, String> {
    let client = build_client().map_err(|e| format!("could not build HTTP client: {e}"))?;
    let cancel = CancellationToken::new();
    let (tx, mut rx) = mpsc::unbounded_channel::<DownloadEvent>();
    let local_limiter = Arc::new(RateLimiter::new(limit_bps));
    let engine_cancel = cancel.clone();
    let mut task = tokio::spawn(async move {
        run_download(req, &client, engine_cancel, local_limiter, None, Some(tx)).await
    });

    let mut ctrl_c = Box::pin(tokio::signal::ctrl_c());
    let mut ctrl_c_done = false;
    let mut last_print = Instant::now();
    let mut last_downloaded = 0u64;
    let started = Instant::now();

    let outcome: HttpOutcome = loop {
        tokio::select! {
            _ = &mut ctrl_c, if !ctrl_c_done => {
                ctrl_c_done = true;
                eprintln!("\nPausing (saving resume state)...");
                cancel.cancel();
            }
            event = rx.recv() => {
                let Some(event) = event else { continue; };
                match event {
                    DownloadEvent::Destination { .. } => {}
                    DownloadEvent::Probe(info) => {
                        println!("File: {} ({})", info.filename, format_size_opt(info.total_size));
                        record.filename = info.filename.clone();
                        record.size = info.total_size;
                        let existing_segments = record
                            .resume
                            .as_ref()
                            .map(|r| r.segments.clone())
                            .unwrap_or_default();
                        record.resume = Some(HttpResume { probe: info, segments: existing_segments });
                        let _ = store.update_download(&record);
                    }
                    DownloadEvent::Progress(progress) => {
                        if last_print.elapsed() >= Duration::from_millis(900) || progress.total == Some(progress.downloaded) {
                            let elapsed = last_print.elapsed().as_secs_f64().max(0.001);
                            let speed = (progress.downloaded.saturating_sub(last_downloaded)) as f64 / elapsed;
                            last_print = Instant::now();
                            last_downloaded = progress.downloaded;
                            let pct = progress.total.map(|t| if t == 0 { 100.0 } else { progress.downloaded as f64 * 100.0 / t as f64 });
                            match pct {
                                Some(p) => println!("  {:>5.1}%  {} / {}  {}", p, format_size(progress.downloaded), format_size_opt(progress.total), format_speed(speed)),
                                None => println!("  {} downloaded  {}", format_size(progress.downloaded), format_speed(speed)),
                            }
                        }
                    }
                    DownloadEvent::Checkpoint(checkpoint) => {
                        if checkpoint.resumable && !checkpoint.segments.is_empty() {
                            if let Some(resume) = record.resume.as_mut() {
                                resume.segments = checkpoint.segments.clone();
                            }
                        }
                        record.downloaded = checkpoint.downloaded;
                        if checkpoint.total.is_some() {
                            record.size = checkpoint.total;
                        }
                        if let Err(e) = store.update_download(&record) {
                            eprintln!("warning: could not save checkpoint: {e}");
                        }
                    }
                }
            }
            joined = &mut task => {
                match joined {
                    Ok(outcome) => break outcome,
                    Err(join_err) => {
                        let outcome = HttpOutcome::Failed {
                            checkpoint: CheckpointData::empty(),
                            probe: None,
                            error: flit_http::HttpError::Io(format!("download task failed: {join_err}")),
                        };
                        break outcome;
                    }
                }
            }
        }
    };

    // Apply the final outcome from the engine (authoritative over queued events).
    apply_outcome(&mut record, outcome);
    if record.status == DownloadStatus::Completed {
        println!(
            "Done: {} ({}) in {:.1}s",
            record.final_path.clone().unwrap_or_default(),
            format_size(record.downloaded),
            started.elapsed().as_secs_f64()
        );
    } else if record.status == DownloadStatus::Paused {
        println!("Paused. Resume with: flit-cli resume {}", record.id);
    } else if record.status == DownloadStatus::NeedsDecision {
        eprintln!(
            "Needs decision: {}",
            record
                .error
                .clone()
                .unwrap_or_else(|| "destination already exists".into())
        );
    } else {
        eprintln!(
            "Failed: {}",
            record
                .error
                .clone()
                .unwrap_or_else(|| "unknown error".into())
        );
    }
    if let Err(e) = store.update_download(&record) {
        eprintln!("warning: could not save final state: {e}");
    }
    Ok(record.status)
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
    bytes
        .map(format_size)
        .unwrap_or_else(|| "unknown size".to_string())
}

fn format_speed(bytes_per_sec: f64) -> String {
    format!("{}/s", format_size(bytes_per_sec.max(0.0) as u64))
}

async fn cmd_get(args: &[String]) -> Result<i32, String> {
    let mut i = 0usize;
    let mut url: Option<String> = None;
    let mut dest_dir: Option<PathBuf> = None;
    let mut filename: Option<String> = None;
    let mut connections: u32 = 8;
    let mut limit_bps: u64 = 0;
    let mut db = paths::db_path();
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "-o" | "--output-dir" => dest_dir = Some(PathBuf::from(take_value(args, &mut i, arg)?)),
            "--name" => filename = Some(take_value(args, &mut i, arg)?),
            "--connections" => {
                connections = take_value(args, &mut i, arg)?
                    .parse()
                    .map_err(|_| "invalid --connections value".to_string())?;
            }
            "--limit" => limit_bps = parse_limit(&take_value(args, &mut i, arg)?)?,
            "--db" => db = PathBuf::from(take_value(args, &mut i, arg)?),
            "get" => {}
            flag if flag.starts_with('-') => return Err(format!("unknown option: {flag}")),
            other => {
                if url.is_none() {
                    url = Some(other.to_string());
                } else {
                    return Err(format!("unexpected argument: {other}"));
                }
            }
        }
        i += 1;
    }
    let url = url.ok_or_else(|| "missing <URL>".to_string())?;
    let dest_dir =
        dest_dir.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let store =
        Store::open(&db).map_err(|e| format!("could not open database {}: {e}", db.display()))?;
    let queue = store.default_queue().map_err(|e| e.to_string())?;
    let position = store
        .next_download_position(queue.id)
        .map_err(|e| e.to_string())?;
    let record = DownloadRecord {
        id: Uuid::new_v4(),
        kind: DownloadKind::Http,
        url: url.clone(),
        filename: filename.clone().unwrap_or_else(|| "download".to_string()),
        save_dir: dest_dir.to_string_lossy().to_string(),
        final_path: None,
        queue_id: queue.id,
        position,
        status: DownloadStatus::Downloading,
        auto_organize: false,
        conflict_resolution: ConflictResolution::Ask,
        conflict_complete: false,
        size: None,
        downloaded: 0,
        error: None,
        resume: None,
        torrent_info_hash: None,
        torrent_selected_files: None,
        connections: Some(connections.clamp(1, 32)),
        added_at: now_unix(),
        started_at: Some(now_unix()),
        finished_at: None,
    };
    store.insert_download(&record).map_err(|e| e.to_string())?;
    println!("Download id: {}", record.id);

    let req = HttpRequest {
        download_id: record.id,
        url,
        dest_dir,
        filename_override: filename,
        connections: connections.clamp(1, 32),
        headers: Vec::new(),
        resume: None,
        folder_resolver: None,
        conflict_resolution: ConflictResolution::Ask,
    };
    let status = download_and_persist(&store, record.clone(), req, limit_bps).await?;
    Ok(if status == DownloadStatus::Completed {
        0
    } else {
        1
    })
}

async fn cmd_resume(args: &[String]) -> Result<i32, String> {
    let mut i = 0usize;
    let mut id: Option<Uuid> = None;
    let mut connections_override: Option<u32> = None;
    let mut limit_bps: u64 = 0;
    let mut db = paths::db_path();
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "--db" => db = PathBuf::from(take_value(args, &mut i, arg)?),
            "--connections" => {
                connections_override = Some(
                    take_value(args, &mut i, arg)?
                        .parse()
                        .map_err(|_| "invalid --connections value".to_string())?,
                );
            }
            "--limit" => limit_bps = parse_limit(&take_value(args, &mut i, arg)?)?,
            "resume" => {}
            flag if flag.starts_with('-') => return Err(format!("unknown option: {flag}")),
            other => {
                if id.is_none() {
                    id = Some(
                        Uuid::parse_str(other)
                            .map_err(|_| format!("invalid download id: {other}"))?,
                    );
                } else {
                    return Err(format!("unexpected argument: {other}"));
                }
            }
        }
        i += 1;
    }
    let id = id.ok_or_else(|| "missing <DOWNLOAD_ID>".to_string())?;
    let store =
        Store::open(&db).map_err(|e| format!("could not open database {}: {e}", db.display()))?;
    let mut record = store
        .get_download(id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("download {id} not found"))?;
    if record.kind != DownloadKind::Http {
        return Err("only HTTP downloads can be resumed with this command".into());
    }
    let resume = record
        .resume
        .clone()
        .ok_or_else(|| "download has no resumable state".to_string())?;
    let connections = connections_override
        .or(record.connections)
        .unwrap_or(8)
        .clamp(1, 32);
    record.status = DownloadStatus::Downloading;
    record.error = None;
    record.started_at = Some(now_unix());
    record.finished_at = None;
    record.connections = Some(connections);
    store.update_download(&record).map_err(|e| e.to_string())?;
    println!("Resuming download id: {}", record.id);

    let req = HttpRequest {
        download_id: record.id,
        url: record.url.clone(),
        dest_dir: PathBuf::from(&record.save_dir),
        filename_override: Some(record.filename.clone()),
        connections,
        headers: Vec::new(),
        resume: Some(resume),
        folder_resolver: None,
        conflict_resolution: record.conflict_resolution,
    };
    let status = download_and_persist(&store, record.clone(), req, limit_bps).await?;
    Ok(if status == DownloadStatus::Completed {
        0
    } else {
        1
    })
}

async fn cmd_list(args: &[String]) -> Result<i32, String> {
    let mut db = paths::db_path();
    let mut i = 0usize;
    while i < args.len() {
        if args[i] == "--db" {
            db = PathBuf::from(take_value(args, &mut i, "--db")?);
        } else if args[i] != "list" {
            return Err(format!("unknown option: {}", args[i]));
        }
        i += 1;
    }
    let store =
        Store::open(&db).map_err(|e| format!("could not open database {}: {e}", db.display()))?;
    let downloads = store.list_downloads().map_err(|e| e.to_string())?;
    if downloads.is_empty() {
        println!("(no downloads)");
        return Ok(0);
    }
    for d in downloads {
        let segments = d
            .resume
            .as_ref()
            .map(|r| {
                r.segments
                    .iter()
                    .map(|s| format!("{}-{}:{}", s.start, s.end, s.durable))
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .unwrap_or_default();
        println!(
            "{}  {:?} {}  {}\n  url: {}\n  dir: {}  conns: {:?}  size: {:?}  downloaded: {}\n  final: {:?}\n  error: {:?}\n  resume: {}\n  segments: [{}]",
            d.id,
            d.kind,
            d.status,
            d.filename,
            d.url,
            d.save_dir,
            d.connections,
            d.size,
            d.downloaded,
            d.final_path,
            d.error,
            if d.resume.is_some() { "yes" } else { "no" },
            segments,
        );
    }
    Ok(0)
}

async fn cmd_probe(args: &[String]) -> Result<i32, String> {
    let url = args
        .iter()
        .find(|a| !a.starts_with('-'))
        .ok_or_else(|| "missing <URL>".to_string())?;
    let client = build_client().map_err(|e| format!("could not build HTTP client: {e}"))?;
    let info = probe_url(&client, url, &[])
        .await
        .map_err(|e| e.to_string())?;
    println!(
        "{}",
        serde_json::to_string_pretty(&info).map_err(|e| e.to_string())?
    );
    Ok(0)
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().cloned() else {
        eprintln!("{}", usage());
        std::process::exit(2);
    };
    if cmd == "--help" || cmd == "-h" || cmd == "help" {
        println!("{}", usage());
        return;
    }
    let rest = &args[1..];
    let outcome = match cmd.as_str() {
        "get" => cmd_get(rest).await,
        "resume" => cmd_resume(rest).await,
        "list" => cmd_list(rest).await,
        "probe" => cmd_probe(rest).await,
        other => Err(format!("unknown command: {other}\n\n{}", usage())),
    };
    match outcome {
        Ok(code) => std::process::exit(code),
        Err(message) => {
            eprintln!("error: {message}");
            std::process::exit(1);
        }
    }
}
