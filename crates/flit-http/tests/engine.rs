use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use flit_core::{CheckpointData, ConflictResolution, HttpResume, ProbeInfo, SegmentState};
use flit_http::{
    build_client, run_download, DownloadEvent, HttpError, HttpOutcome, HttpRequest, RateLimiter,
};
use flit_testlab::TestServer;
use tempfile::tempdir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn sample_data(len: usize) -> Vec<u8> {
    let mut x: u32 = 0x9e37_79b9;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        x = x.wrapping_mul(1664525).wrapping_add(1013904223);
        out.push((x >> 24) as u8);
    }
    out
}

fn request(url: String, dest_dir: PathBuf) -> HttpRequest {
    HttpRequest {
        download_id: Uuid::new_v4(),
        url,
        dest_dir,
        filename_override: None,
        connections: 4,
        headers: Vec::new(),
        conflict_resolution: ConflictResolution::Ask,
        resume: None,
        folder_resolver: None,
    }
}

async fn run(
    req: HttpRequest,
    cancel: CancellationToken,
    events: Option<mpsc::UnboundedSender<DownloadEvent>>,
) -> HttpOutcome {
    let client = build_client().unwrap();
    run_download(
        req,
        &client,
        cancel,
        Arc::new(RateLimiter::unlimited()),
        None,
        events,
    )
    .await
}

#[tokio::test]
async fn downloads_multi_segment_file_and_emits_probe() {
    let data = sample_data(1_000_000 + 12_345);
    let server = TestServer::start(data.clone()).await.unwrap();
    let dir = tempdir().unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let req = request(
        server.url("/file?filename=hello.bin"),
        dir.path().to_path_buf(),
    );

    let outcome = run(req, CancellationToken::new(), Some(tx)).await;
    match outcome {
        HttpOutcome::Completed { path, size, probe } => {
            assert_eq!(path, dir.path().join("hello.bin"));
            assert_eq!(size, data.len() as u64);
            assert_eq!(probe.filename, "hello.bin");
            assert_eq!(probe.total_size, Some(data.len() as u64));
            assert!(probe.resumable);
            assert_eq!(std::fs::read(&path).unwrap(), data);
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
    assert!(!dir.path().join("hello.bin.flit.part").exists());

    let mut saw_probe = false;
    while let Ok(event) = rx.try_recv() {
        if let DownloadEvent::Probe(p) = event {
            saw_probe = true;
            assert_eq!(p.filename, "hello.bin");
            assert_eq!(p.total_size, Some(data.len() as u64));
            assert!(p.resumable);
        }
    }
    assert!(saw_probe);
}

#[tokio::test]
async fn norange_falls_back_to_single_stream() {
    let data = sample_data(300_000);
    let server = TestServer::start(data.clone()).await.unwrap();
    let dir = tempdir().unwrap();
    let outcome = run(
        request(server.url("/norange"), dir.path().to_path_buf()),
        CancellationToken::new(),
        None,
    )
    .await;
    match outcome {
        HttpOutcome::Completed { path, size, probe } => {
            assert!(!probe.resumable);
            assert_eq!(size, data.len() as u64);
            assert_eq!(std::fs::read(&path).unwrap(), data);
            assert_eq!(path.file_name().unwrap(), "norange");
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
}

#[tokio::test]
async fn chunked_unknown_length_completes() {
    let data = sample_data(200_000);
    let server = TestServer::start(data.clone()).await.unwrap();
    let dir = tempdir().unwrap();
    let outcome = run(
        request(server.url("/chunked"), dir.path().to_path_buf()),
        CancellationToken::new(),
        None,
    )
    .await;
    match outcome {
        HttpOutcome::Completed { path, size, probe } => {
            assert_eq!(size, data.len() as u64);
            assert_eq!(probe.total_size, None);
            assert!(!probe.resumable);
            assert_eq!(std::fs::read(&path).unwrap(), data);
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
}

#[tokio::test]
async fn follows_redirect_for_probe() {
    let data = sample_data(400_000);
    let server = TestServer::start(data.clone()).await.unwrap();
    let dir = tempdir().unwrap();
    let outcome = run(
        request(server.url("/redirect"), dir.path().to_path_buf()),
        CancellationToken::new(),
        None,
    )
    .await;
    match outcome {
        HttpOutcome::Completed { path, probe, .. } => {
            assert!(
                probe.final_url.ends_with("/file"),
                "final_url: {}",
                probe.final_url
            );
            assert_eq!(std::fs::read(&path).unwrap(), data);
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
}

#[tokio::test]
async fn truncated_range_responses_are_resumed_by_workers() {
    let data = sample_data(200_000);
    let server = TestServer::start(data.clone()).await.unwrap();
    let dir = tempdir().unwrap();
    let req = request(
        server.url("/file?drop_after=8192&filename=chunks.bin"),
        dir.path().to_path_buf(),
    );
    let outcome = run(req, CancellationToken::new(), None).await;
    match outcome {
        HttpOutcome::Completed { path, size, .. } => {
            assert_eq!(size, data.len() as u64);
            assert_eq!(std::fs::read(&path).unwrap(), data);
            assert!(
                server.state().requests_hit() > 3,
                "server should have been hit repeatedly"
            );
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
}

async fn start_and_pause(
    url: String,
    dir: &std::path::Path,
) -> (HttpOutcome, Option<ProbeInfo>, PathBuf) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let req = request(url, dir.to_path_buf());
    let cancel_task = cancel.clone();
    let task = tokio::spawn(async move { run(req, cancel_task, Some(tx)).await });
    let mut got_progress = false;
    let wait = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = rx.recv().await {
            if let DownloadEvent::Progress(p) = event {
                if p.downloaded > 0 {
                    got_progress = true;
                    break;
                }
            }
        }
    })
    .await;
    assert!(wait.is_ok(), "timed out waiting for progress");
    assert!(got_progress, "event stream ended before progress");
    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("pause took too long")
        .unwrap();
    drop(rx);
    let probe = match &outcome {
        HttpOutcome::Paused { probe, .. } => probe.clone(),
        other => panic!("expected Paused, got {other:?}"),
    };
    (outcome, probe, dir.to_path_buf())
}

#[tokio::test]
async fn pause_then_resume_completes_without_gaps() {
    let data = sample_data(600_000);
    let server = TestServer::start(data.clone()).await.unwrap();
    let dir = tempdir().unwrap();
    let url = server.url("/file?filename=pause.bin&delay_ms=60&chunk_size=8192");

    let (outcome, probe, _) = start_and_pause(url.clone(), dir.path()).await;
    let (checkpoint, resume_probe) = match outcome {
        HttpOutcome::Paused { checkpoint, probe } => {
            assert!(checkpoint.resumable);
            assert_eq!(checkpoint.total, Some(data.len() as u64));
            assert!(checkpoint.downloaded > 0, "some bytes should be durable");
            assert!(checkpoint.downloaded < data.len() as u64);
            assert!(checkpoint.segments.iter().any(|s| s.durable > s.start));
            (checkpoint, probe.unwrap())
        }
        other => panic!("expected Paused, got {other:?}"),
    };
    assert_eq!(resume_probe.filename, "pause.bin");
    assert!(probe.is_some());

    let part = dir.path().join("pause.bin.flit.part");
    assert!(part.exists(), "part file should remain after pause");
    assert!(!dir.path().join("pause.bin").exists());

    let resume = HttpResume {
        probe: resume_probe.clone(),
        segments: checkpoint.segments.clone(),
    };
    let mut req = request(url, dir.path().to_path_buf());
    req.resume = Some(resume);
    let outcome = run(req, CancellationToken::new(), None).await;
    match outcome {
        HttpOutcome::Completed { path, size, probe } => {
            assert_eq!(path, dir.path().join("pause.bin"));
            assert_eq!(size, data.len() as u64);
            assert_eq!(probe.filename, "pause.bin");
            assert_eq!(std::fs::read(&path).unwrap(), data);
        }
        other => panic!("resume failed: {other:?}"),
    }
    assert!(!part.exists());
}

#[tokio::test]
async fn resume_fails_when_remote_etag_changes() {
    let data = sample_data(400_000);
    let server = TestServer::start(data).await.unwrap();
    let dir = tempdir().unwrap();
    let url = server.url("/file?filename=changed.bin&delay_ms=60&chunk_size=8192");
    let (outcome, _probe, _) = start_and_pause(url.clone(), dir.path()).await;
    let (checkpoint, probe) = match outcome {
        HttpOutcome::Paused { checkpoint, probe } => (checkpoint, probe.unwrap()),
        other => panic!("expected Paused, got {other:?}"),
    };
    assert!(probe.etag.is_some());
    server.state().set_etag("\"flit-etag-changed\"");

    let mut req = request(url, dir.path().to_path_buf());
    req.resume = Some(HttpResume {
        probe,
        segments: checkpoint.segments,
    });
    let outcome = run(req, CancellationToken::new(), None).await;
    match outcome {
        HttpOutcome::Failed { error, probe, .. } => {
            assert_eq!(error, HttpError::FileChanged);
            assert!(probe.is_some());
        }
        other => panic!("expected Failed(FileChanged), got {other:?}"),
    }
    assert!(!dir.path().join("changed.bin").exists());
}

#[tokio::test]
async fn missing_part_file_invalidates_resume_state() {
    let data = sample_data(400_000);
    let server = TestServer::start(data.clone()).await.unwrap();
    let dir = tempdir().unwrap();
    let url = server.url("/file?filename=missing.bin&delay_ms=60&chunk_size=8192");
    let (outcome, _, _) = start_and_pause(url.clone(), dir.path()).await;
    let checkpoint = match outcome {
        HttpOutcome::Paused { checkpoint, .. } => checkpoint,
        other => panic!("expected Paused, got {other:?}"),
    };
    std::fs::remove_file(dir.path().join("missing.bin.flit.part")).unwrap();
    let mut req = request(url, dir.path().to_path_buf());
    req.resume = Some(HttpResume {
        probe: ProbeInfo {
            final_url: String::new(),
            filename: "missing.bin".into(),
            total_size: Some(data.len() as u64),
            resumable: true,
            etag: None,
            last_modified: None,
            content_type: None,
        },
        segments: checkpoint.segments,
    });
    let outcome = run(req, CancellationToken::new(), None).await;
    match outcome {
        HttpOutcome::Failed { error, .. } => assert!(matches!(error, HttpError::InvalidResume(_))),
        other => panic!("expected InvalidResume, got {other:?}"),
    }
}

#[tokio::test]
async fn pauses_single_stream_and_discards_partial() {
    let data = sample_data(300_000);
    let server = TestServer::start(data).await.unwrap();
    let dir = tempdir().unwrap();
    let url = server.url("/norange?delay_ms=20&chunk_size=8192");
    let (outcome, _, _) = start_and_pause(url, dir.path()).await;
    match outcome {
        HttpOutcome::Paused { checkpoint, .. } => {
            assert!(!checkpoint.resumable);
            assert_eq!(checkpoint.downloaded, 0);
        }
        other => panic!("expected Paused, got {other:?}"),
    }
    assert!(!dir.path().join("norange").exists());
    assert!(!dir.path().join("norange.flit.part").exists());
}

#[tokio::test]
async fn transient_probe_failures_are_retried() {
    let data = sample_data(300_000);
    let server = TestServer::start(data.clone()).await.unwrap();
    let dir = tempdir().unwrap();
    let url = server.url("/file?filename=retry.bin&error_first=2&error_status=503");
    let outcome = run(
        request(url, dir.path().to_path_buf()),
        CancellationToken::new(),
        None,
    )
    .await;
    match outcome {
        HttpOutcome::Completed { path, .. } => assert_eq!(std::fs::read(&path).unwrap(), data),
        other => panic!("expected Completed, got {other:?}"),
    }
    // 2 failed probes + 1 good probe + worker requests.
    assert!(server.state().requests_hit() >= 3);
}

#[tokio::test]
async fn sanitizes_disposition_and_avoids_name_collision() {
    let data = sample_data(100_000);
    let server = TestServer::start(data.clone()).await.unwrap();
    let dir = tempdir().unwrap();

    let evil = server.url("/file?filename=..%2F..%5Cevil%3Aname.txt");
    let outcome = run(
        request(evil, dir.path().to_path_buf()),
        CancellationToken::new(),
        None,
    )
    .await;
    let first = match outcome {
        HttpOutcome::Completed { path, .. } => path,
        other => panic!("unexpected outcome: {other:?}"),
    };
    assert_eq!(first.parent().unwrap(), dir.path());
    assert_eq!(first.file_name().unwrap(), "evil_name.txt");

    // Downloading again with the same name must not overwrite the first file; Ask pauses.
    let normal = server.url("/file?filename=evil%3Aname.txt");
    let outcome = run(
        request(normal.clone(), dir.path().to_path_buf()),
        CancellationToken::new(),
        None,
    )
    .await;
    match outcome {
        HttpOutcome::NeedsDecision {
            final_path,
            part_path,
            complete,
            probe,
            checkpoint,
        } => {
            assert!(!complete);
            assert_eq!(final_path, first);
            assert_eq!(part_path, dir.path().join("evil_name.txt.flit.part"));
            assert_eq!(probe.filename, "evil_name.txt");
            assert_eq!(checkpoint, CheckpointData::empty());
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
    assert_eq!(std::fs::read(&first).unwrap(), data);
    assert!(!dir.path().join("evil_name.txt.flit.part").exists());

    // KeepBoth saves alongside the existing file under the next numbered name.
    let mut keep_req = request(normal, dir.path().to_path_buf());
    keep_req.conflict_resolution = ConflictResolution::KeepBoth;
    let outcome = run(keep_req, CancellationToken::new(), None).await;
    let second = match outcome {
        HttpOutcome::Completed { path, probe, .. } => {
            assert_eq!(probe.filename, "evil_name (1).txt");
            path
        }
        other => panic!("unexpected outcome: {other:?}"),
    };
    assert_eq!(second.file_name().unwrap(), "evil_name (1).txt");
    assert_eq!(std::fs::read(first).unwrap(), data);
    assert_eq!(std::fs::read(second).unwrap(), data);
}

#[tokio::test]
async fn existing_final_with_ask_needs_decision_without_touching_files() {
    let data = sample_data(120_000);
    let server = TestServer::start(data).await.unwrap();
    let dir = tempdir().unwrap();
    let final_path = dir.path().join("report.bin");
    let part_path = dir.path().join("report.bin.flit.part");
    std::fs::write(&final_path, b"sentinel").unwrap();

    let (tx, mut rx) = mpsc::unbounded_channel();
    let outcome = run(
        request(
            server.url("/file?filename=report.bin"),
            dir.path().to_path_buf(),
        ),
        CancellationToken::new(),
        Some(tx),
    )
    .await;
    match outcome {
        HttpOutcome::NeedsDecision {
            final_path: got_final,
            part_path: got_part,
            complete,
            probe,
            checkpoint,
        } => {
            assert!(!complete);
            assert_eq!(got_final, final_path);
            assert_eq!(got_part, part_path);
            assert_eq!(probe.filename, "report.bin");
            assert_eq!(checkpoint, CheckpointData::empty());
        }
        other => panic!("expected NeedsDecision, got {other:?}"),
    }
    assert_eq!(std::fs::read(&final_path).unwrap(), b"sentinel");
    assert!(!part_path.exists());

    let mut saw_destination = false;
    let mut saw_probe = false;
    while let Ok(event) = rx.try_recv() {
        match event {
            DownloadEvent::Destination { filename, .. } if filename == "report.bin" => {
                saw_destination = true;
            }
            DownloadEvent::Probe(p) if p.filename == "report.bin" => saw_probe = true,
            _ => {}
        }
    }
    assert!(saw_destination, "Destination event should be emitted");
    assert!(saw_probe, "Probe event should be emitted");
}

#[tokio::test]
async fn existing_final_with_overwrite_replaces_it() {
    let data = sample_data(150_000);
    let server = TestServer::start(data.clone()).await.unwrap();
    let dir = tempdir().unwrap();
    let final_path = dir.path().join("overwrite.bin");
    std::fs::write(&final_path, b"old contents").unwrap();

    let mut req = request(
        server.url("/file?filename=overwrite.bin"),
        dir.path().to_path_buf(),
    );
    req.conflict_resolution = ConflictResolution::Overwrite;
    let outcome = run(req, CancellationToken::new(), None).await;
    match outcome {
        HttpOutcome::Completed { path, size, probe } => {
            assert_eq!(path, final_path);
            assert_eq!(size, data.len() as u64);
            assert_eq!(probe.filename, "overwrite.bin");
        }
        other => panic!("expected Completed, got {other:?}"),
    }
    assert_eq!(std::fs::read(&final_path).unwrap(), data);
    assert!(!dir.path().join("overwrite.bin.flit.part").exists());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn existing_final_with_keep_both_writes_numbered_file() {
    let data = sample_data(150_000);
    let server = TestServer::start(data.clone()).await.unwrap();
    let dir = tempdir().unwrap();
    let original = dir.path().join("keep.bin");
    std::fs::write(&original, b"original").unwrap();

    let mut req = request(
        server.url("/file?filename=keep.bin"),
        dir.path().to_path_buf(),
    );
    req.conflict_resolution = ConflictResolution::KeepBoth;
    let outcome = run(req, CancellationToken::new(), None).await;
    let numbered = dir.path().join("keep (1).bin");
    match outcome {
        HttpOutcome::Completed { path, size, probe } => {
            assert_eq!(path, numbered);
            assert_eq!(size, data.len() as u64);
            assert_eq!(probe.filename, "keep (1).bin");
        }
        other => panic!("expected Completed, got {other:?}"),
    }
    assert_eq!(std::fs::read(&original).unwrap(), b"original");
    assert_eq!(std::fs::read(&numbered).unwrap(), data);
    assert!(!dir.path().join("keep.bin.flit.part").exists());
    assert!(!dir.path().join("keep (1).bin.flit.part").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_same_name_downloads_reserve_distinct_parts() {
    let data = sample_data(1_000_000);
    let server = TestServer::start(data.clone()).await.unwrap();
    let dir = tempdir().unwrap();
    let url = server.url("/file?filename=hello.bin&delay_ms=20&chunk_size=8192");
    let req1 = request(url.clone(), dir.path().to_path_buf());
    let req2 = request(url, dir.path().to_path_buf());
    let task1 = tokio::spawn(async move { run(req1, CancellationToken::new(), None).await });
    let task2 = tokio::spawn(async move { run(req2, CancellationToken::new(), None).await });

    let first = tokio::time::timeout(Duration::from_secs(30), task1)
        .await
        .expect("first download timed out")
        .unwrap();
    let second = tokio::time::timeout(Duration::from_secs(30), task2)
        .await
        .expect("second download timed out")
        .unwrap();

    let mut names = Vec::new();
    for outcome in [first, second] {
        match outcome {
            HttpOutcome::Completed { path, size, .. } => {
                assert_eq!(size, data.len() as u64);
                assert_eq!(std::fs::read(&path).unwrap(), data);
                names.push(path.file_name().unwrap().to_string_lossy().to_string());
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }
    names.sort();
    assert_eq!(
        names,
        vec!["hello (1).bin".to_string(), "hello.bin".to_string()]
    );
    let mut entries: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec!["hello (1).bin".to_string(), "hello.bin".to_string()]
    );
}

#[tokio::test]
async fn final_appearing_during_download_needs_decision_complete() {
    let data = sample_data(600_000);
    let server = TestServer::start(data.clone()).await.unwrap();
    let dir = tempdir().unwrap();
    let final_path = dir.path().join("appearing.bin");
    let part_path = dir.path().join("appearing.bin.flit.part");
    let (tx, mut rx) = mpsc::unbounded_channel();
    let url = server.url("/file?filename=appearing.bin&delay_ms=40&chunk_size=4096");
    let req = request(url, dir.path().to_path_buf());
    let task = tokio::spawn(async move { run(req, CancellationToken::new(), Some(tx)).await });

    let wait = tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(event) = rx.recv().await {
            if let DownloadEvent::Progress(p) = event {
                if p.downloaded > 0 {
                    return true;
                }
            }
        }
        false
    })
    .await;
    assert!(wait.is_ok(), "timed out waiting for progress");
    assert!(wait.unwrap(), "event stream ended before progress");

    std::fs::write(&final_path, b"sentinel").unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(30), task)
        .await
        .expect("download took too long")
        .unwrap();
    match outcome {
        HttpOutcome::NeedsDecision {
            final_path: got_final,
            part_path: got_part,
            complete,
            probe,
            checkpoint,
        } => {
            assert!(complete);
            assert_eq!(got_final, final_path);
            assert_eq!(got_part, part_path);
            assert_eq!(probe.filename, "appearing.bin");
            assert!(checkpoint.resumable);
            assert_eq!(checkpoint.downloaded, data.len() as u64);
        }
        other => panic!("expected NeedsDecision, got {other:?}"),
    }
    assert_eq!(std::fs::read(&final_path).unwrap(), b"sentinel");
    assert_eq!(std::fs::read(&part_path).unwrap(), data);
}

#[tokio::test]
async fn pre_cancelled_resume_preserves_checkpoint_and_probe() {
    let dir = tempdir().unwrap();
    let probe = ProbeInfo {
        final_url: "http://example.invalid/file.bin".into(),
        filename: "file.bin".into(),
        total_size: Some(1000),
        resumable: true,
        etag: Some("\"abc\"".into()),
        last_modified: None,
        content_type: Some("application/octet-stream".into()),
    };
    let segments = vec![
        SegmentState {
            start: 0,
            end: 500,
            durable: 200,
        },
        SegmentState {
            start: 500,
            end: 1000,
            durable: 750,
        },
    ];
    let mut req = request(
        "http://example.invalid/file.bin".into(),
        dir.path().to_path_buf(),
    );
    req.resume = Some(HttpResume {
        probe: probe.clone(),
        segments: segments.clone(),
    });
    let cancel = CancellationToken::new();
    cancel.cancel();
    let outcome = run(req, cancel, None).await;
    match outcome {
        HttpOutcome::Paused {
            checkpoint,
            probe: got_probe,
        } => {
            assert_eq!(checkpoint.segments, segments);
            assert_eq!(checkpoint.total, Some(1000));
            assert!(checkpoint.resumable);
            assert_eq!(checkpoint.downloaded, 450);
            assert_eq!(got_probe, Some(probe));
        }
        other => panic!("expected Paused, got {other:?}"),
    }

    let cancel = CancellationToken::new();
    cancel.cancel();
    let outcome = run(
        request(
            "http://example.invalid/file.bin".into(),
            dir.path().to_path_buf(),
        ),
        cancel,
        None,
    )
    .await;
    match outcome {
        HttpOutcome::Paused {
            checkpoint,
            probe: got_probe,
        } => {
            assert_eq!(checkpoint, CheckpointData::empty());
            assert!(got_probe.is_none());
        }
        other => panic!("expected Paused, got {other:?}"),
    }
}
