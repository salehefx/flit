use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use flit_core::DownloadStatus;
use flit_store::Store;
use flit_testlab::TestServer;
use tempfile::tempdir;

fn sample_data(len: usize) -> Vec<u8> {
    let mut x: u32 = 0x51ed_270b;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        x = x.wrapping_mul(1664525).wrapping_add(1013904223);
        out.push((x >> 24) as u8);
    }
    out
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_flit-cli")
}

fn spawn_get(url: &str, out_dir: &Path, db: &Path, connections: u32) -> Child {
    Command::new(bin())
        .args([
            "get",
            url,
            "-o",
            &out_dir.to_string_lossy(),
            "--db",
            &db.to_string_lossy(),
            "--connections",
            &connections.to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn flit-cli get")
}

#[test]
fn get_downloads_and_marks_completed() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let data = sample_data(150_000);
    let server = rt.block_on(TestServer::start(data.clone())).unwrap();
    let dir = tempdir().unwrap();
    let out = dir.path().join("downloads");
    std::fs::create_dir_all(&out).unwrap();
    let db = dir.path().join("flit.db");
    let url = server.url("/file?filename=cli.bin");

    let output = Command::new(bin())
        .args([
            "get",
            &url,
            "-o",
            &out.to_string_lossy(),
            "--db",
            &db.to_string_lossy(),
            "--connections",
            "2",
        ])
        .output()
        .expect("run flit-cli get");
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let final_path = out.join("cli.bin");
    assert_eq!(std::fs::read(&final_path).unwrap(), data);
    assert!(!out.join("cli.bin.flit.part").exists());

    let store = Store::open(&db).unwrap();
    let downloads = store.list_downloads().unwrap();
    assert_eq!(downloads.len(), 1);
    let d = &downloads[0];
    assert_eq!(d.status, DownloadStatus::Completed);
    assert_eq!(d.filename, "cli.bin");
    assert_eq!(d.size, Some(data.len() as u64));
    assert_eq!(d.downloaded, data.len() as u64);
    assert_eq!(
        d.final_path.as_deref(),
        Some(final_path.to_string_lossy().as_ref())
    );
    assert!(d.resume.is_none());
    assert!(d.finished_at.is_some());
    drop(store);
    drop(server);
}

fn wait_for_durable_checkpoint(db: &Path, timeout: Duration) -> Option<uuid::Uuid> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if let Ok(store) = Store::open(db) {
            if let Ok(downloads) = store.list_downloads() {
                if let Some(d) = downloads.first() {
                    if d.status == DownloadStatus::Downloading {
                        if let Some(resume) = &d.resume {
                            if resume.segments.iter().any(|s| s.durable > s.start) {
                                return Some(d.id);
                            }
                        }
                    }
                    if d.status == DownloadStatus::Completed {
                        return None;
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

#[test]
fn kill_and_resume_recovers_without_corruption() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let data = sample_data(800_000);
    let server = rt.block_on(TestServer::start(data.clone())).unwrap();
    let dir = tempdir().unwrap();
    let out = dir.path().join("downloads");
    std::fs::create_dir_all(&out).unwrap();
    let db = dir.path().join("flit.db");
    let url = server.url("/file?filename=resume.bin&delay_ms=70&chunk_size=8192");

    let mut child = spawn_get(&url, &out, &db, 2);
    let id = wait_for_durable_checkpoint(&db, Duration::from_secs(20));
    // Kill even if the checkpoint wasn't observed in time, so the failure message is informative.
    let _ = child.kill();
    let _ = child.wait();
    let id = id.expect("expected a durable checkpoint from the running child before timeout");

    {
        let store = Store::open(&db).unwrap();
        let record = store.get_download(id).unwrap().expect("download record");
        assert_eq!(record.status, DownloadStatus::Downloading);
        let resume = record.resume.as_ref().expect("resume state");
        assert!(resume.probe.resumable);
        assert!(resume.segments.iter().any(|s| s.durable > s.start));
        assert!(!out.join("resume.bin").exists());
    }

    let output = Command::new(bin())
        .args(["resume", &id.to_string(), "--db", &db.to_string_lossy()])
        .output()
        .expect("run flit-cli resume");
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let final_path = out.join("resume.bin");
    assert_eq!(std::fs::read(&final_path).unwrap(), data);
    assert!(!out.join("resume.bin.flit.part").exists());

    let store = Store::open(&db).unwrap();
    let record = store.get_download(id).unwrap().unwrap();
    assert_eq!(record.status, DownloadStatus::Completed);
    assert_eq!(record.downloaded, data.len() as u64);
    assert_eq!(record.size, Some(data.len() as u64));
    assert_eq!(
        record.final_path.as_deref(),
        Some(final_path.to_string_lossy().as_ref())
    );
    drop(store);
    drop(server);
}

#[test]
fn unknown_download_resume_fails_cleanly() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("flit.db");
    let output = Command::new(bin())
        .args([
            "resume",
            &uuid::Uuid::new_v4().to_string(),
            "--db",
            &db.to_string_lossy(),
        ])
        .output()
        .expect("run flit-cli resume");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("not found"), "stderr: {stderr}");
}
