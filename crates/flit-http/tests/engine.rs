use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use flit_core::{HttpResume, ProbeInfo};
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

    // Downloading again with the same name must not overwrite the first file.
    let normal = server.url("/file?filename=evil%3Aname.txt");
    let outcome = run(
        request(normal, dir.path().to_path_buf()),
        CancellationToken::new(),
        None,
    )
    .await;
    let second = match outcome {
        HttpOutcome::Completed { path, .. } => path,
        other => panic!("unexpected outcome: {other:?}"),
    };
    assert_eq!(second.file_name().unwrap(), "evil_name (1).txt");
    assert_eq!(std::fs::read(first).unwrap(), data);
    assert_eq!(std::fs::read(second).unwrap(), data);
}
