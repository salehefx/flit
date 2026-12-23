#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod ipc;
mod service;
mod ui;
mod update;

use std::sync::Arc;

use flit_core::{paths, Settings};

fn usage() -> &'static str {
    "Flit — light, fast download & torrent manager\n\
     \n\
     USAGE:\n\
       flit [URL | magnet-link | file.torrent]\n\
       flit --tray        start hidden in the notification area\n\
       flit --register-browser-host   register the browser extension helper and exit\n\
       flit --set-startup             enable the per-user Start with Windows entry and exit\n\
       flit --init-defaults --download-dir DIR [--no-auto-sort]\n\
                          create fresh settings and folders for the installer and exit\n"
}

fn init_logging() -> Option<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::prelude::*;

    let log_dir = paths::log_dir();
    let _ = std::fs::create_dir_all(&log_dir);
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    match tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("flit")
        .filename_suffix("log")
        .max_log_files(7)
        .build(&log_dir)
    {
        Ok(appender) => {
            let (non_blocking, guard) = tracing_appender::non_blocking(appender);
            let _ = tracing_subscriber::registry()
                .with(env_filter)
                .with(
                    tracing_subscriber::fmt::layer()
                        .with_writer(non_blocking)
                        .with_ansi(false),
                )
                .try_init();
            Some(guard)
        }
        Err(_) => {
            let _ = tracing_subscriber::registry()
                .with(env_filter)
                .with(tracing_subscriber::fmt::layer().with_ansi(false))
                .try_init();
            None
        }
    }
}

/// Called by the installer as `flit.exe --init-defaults --download-dir <folder>`. Creates the
/// download folder, `Torrents` and category subfolders, and writes initial settings only when no
/// `config.toml` exists yet (reinstalls/upgrades keep the user's existing choices).
fn init_default_settings(
    download_dir: Option<String>,
    auto_organize: bool,
) -> Result<String, String> {
    let config_path = paths::config_path();
    if config_path.exists() {
        return Ok(
            "Existing Flit settings preserved; installer defaults were not changed.".to_string(),
        );
    }
    let mut settings = Settings::fresh_defaults();
    if let Some(dir) = download_dir
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty())
    {
        let mut path = std::path::PathBuf::from(&dir);
        if !path.is_absolute() {
            let cwd =
                std::env::current_dir().map_err(|e| format!("current folder unavailable: {e}"))?;
            path = cwd.join(path);
        }
        settings.default_save_dir = path.to_string_lossy().to_string();
    }
    settings.auto_organize = auto_organize;
    service::ensure_settings_folders(&settings)?;
    settings
        .save(&config_path)
        .map_err(|e| format!("could not save {}: {e}", config_path.display()))?;
    Ok(format!(
        "Flit defaults initialized. Downloads root: {}",
        settings.default_save_dir
    ))
}

fn main() -> eframe::Result<()> {
    let _log_guard = init_logging();

    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if raw_args.iter().any(|a| a == "--apply-update") {
        if let Some(index) = raw_args.iter().position(|a| a == "--apply-update") {
            let code = update::run_apply_update(&raw_args[index + 1..]);
            drop(_log_guard);
            std::process::exit(code);
        }
    }
    if raw_args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", usage());
        return Ok(());
    }
    // Headless helper used by the installer: seeds fresh settings and creates the download
    // category folders (never overwrites existing user settings).
    if raw_args.iter().any(|a| a == "--init-defaults") {
        let mut download_dir: Option<String> = None;
        let mut auto_sort = true;
        let mut index = 0usize;
        while index < raw_args.len() {
            match raw_args[index].as_str() {
                "--download-dir" => {
                    index += 1;
                    download_dir = raw_args.get(index).cloned();
                }
                "--no-auto-sort" => auto_sort = false,
                "--auto-sort" => auto_sort = true,
                _ => {}
            }
            index += 1;
        }
        match init_default_settings(download_dir, auto_sort) {
            Ok(message) => {
                println!("{message}");
                drop(_log_guard);
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("{e}");
                drop(_log_guard);
                std::process::exit(1);
            }
        }
    }
    // Headless helper used by the installer and setup scripts: registers the browser
    // native-messaging host for Flit's pinned extension ID and exits.
    if raw_args.iter().any(|a| a == "--register-browser-host") {
        match ipc::register_native_host_configured() {
            Ok(message) => {
                println!("{message}");
                drop(_log_guard);
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("{e}");
                drop(_log_guard);
                std::process::exit(1);
            }
        }
    }
    // Headless helper used by the installer's Start with Windows task. Running this through the
    // original user context avoids writing the admin's HKCU startup value during OTS UAC.
    if raw_args.iter().any(|a| a == "--set-startup") {
        match std::env::current_exe() {
            Ok(exe) => match flit_platform::set_start_with_windows(true, &exe) {
                Ok(()) => {
                    println!("Flit startup entry enabled for {}.", exe.display());
                    drop(_log_guard);
                    std::process::exit(0);
                }
                Err(e) => {
                    eprintln!("Could not enable the Flit startup entry: {e}");
                    drop(_log_guard);
                    std::process::exit(1);
                }
            },
            Err(e) => {
                eprintln!("Could not locate the Flit executable: {e}");
                drop(_log_guard);
                std::process::exit(1);
            }
        }
    }
    let mut start_hidden = false;
    let mut targets: Vec<String> = Vec::new();
    for arg in &raw_args {
        match arg.as_str() {
            "--tray" | "--minimized" => start_hidden = true,
            a if a.starts_with("--") => {
                // Ignore unknown flags rather than failing to launch from a shortcut.
            }
            other => targets.push(other.to_string()),
        }
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("flit-worker")
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("Flit could not start its background runtime: {e}");
            drop(_log_guard);
            std::process::exit(1);
        }
    };

    // Headless graceful-shutdown helper used by installers/uninstallers. Exits quietly when no
    // Flit instance is running and never launches the UI.
    if raw_args.iter().any(|a| a == "--exit") {
        let sent = runtime.block_on(ipc::request_running_shutdown());
        tracing::info!(
            "shutdown request {}",
            if sent { "delivered" } else { "not delivered" }
        );
        drop(runtime);
        drop(_log_guard);
        return Ok(());
    }

    // Hand off to an already-running instance if there is one. Each forwarded target gets a
    // stable request id so retries after a timeout are idempotent.
    let request_ids: Vec<Option<String>> = targets
        .iter()
        .map(|_| Some(uuid::Uuid::new_v4().to_string()))
        .collect();
    if targets.is_empty() && start_hidden {
        if runtime.block_on(ipc::is_primary_running()) {
            return Ok(());
        }
    } else if targets.is_empty() {
        if runtime.block_on(ipc::try_forward_to_running(None, None)) {
            return Ok(());
        }
    } else {
        let first = targets[0].clone();
        if runtime.block_on(ipc::try_forward_to_running(
            Some(first),
            request_ids[0].clone(),
        )) {
            for (target, req_id) in targets.iter().skip(1).zip(request_ids.iter().skip(1)) {
                let _ = runtime.block_on(ipc::try_forward_to_running(
                    Some(target.clone()),
                    req_id.clone(),
                ));
            }
            return Ok(());
        }
    }

    // Atomic primary election for concurrent launches: if another process became primary while we
    // were starting, retry handing off to it instead of opening a second window.
    let single_instance = match flit_platform::try_acquire_single_instance() {
        Some(guard) => guard,
        None => {
            let mut handed_off = false;
            for _ in 0..85 {
                std::thread::sleep(std::time::Duration::from_millis(100));
                if targets.is_empty() && start_hidden {
                    if runtime.block_on(ipc::is_primary_running()) {
                        handed_off = true;
                        break;
                    }
                } else if targets.is_empty() {
                    if runtime.block_on(ipc::try_forward_to_running(None, None)) {
                        handed_off = true;
                        break;
                    }
                } else if runtime.block_on(ipc::try_forward_to_running(
                    Some(targets[0].clone()),
                    request_ids[0].clone(),
                )) {
                    for (target, req_id) in targets.iter().skip(1).zip(request_ids.iter().skip(1)) {
                        let _ = runtime.block_on(ipc::try_forward_to_running(
                            Some(target.clone()),
                            req_id.clone(),
                        ));
                    }
                    handed_off = true;
                    break;
                }
            }
            if handed_off {
                return Ok(());
            }
            eprintln!("Another Flit instance is already running, but it did not respond.");
            drop(_log_guard);
            std::process::exit(1);
        }
    };
    let _single_instance = single_instance;

    let handle = match service::spawn_service(runtime.handle(), targets) {
        Ok(handle) => handle,
        Err(e) => {
            eprintln!("{e}");
            tracing::error!("Flit startup failed: {e}");
            flit_platform::show_error_dialog("Flit could not start", &e);
            drop(_log_guard);
            std::process::exit(1);
        }
    };
    let shutdown_handle = handle.clone();
    let runtime_handle = runtime.handle().clone();

    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Flit")
            .with_app_id("Flit")
            .with_inner_size([980.0, 610.0])
            .with_min_inner_size([700.0, 440.0])
            .with_position([24.0, 12.0])
            .with_clamp_size_to_monitor_size(true)
            .with_icon(Arc::new(ui::window_icon()))
            .with_visible(!start_hidden),
        ..Default::default()
    };

    let result = eframe::run_native(
        "Flit",
        options,
        Box::new(move |cc| {
            Ok(Box::new(ui::FlitApp::new(
                cc,
                handle,
                runtime_handle,
                start_hidden,
            )))
        }),
    );

    let drained =
        runtime.block_on(shutdown_handle.shutdown_and_wait(std::time::Duration::from_secs(5)));
    if !drained {
        tracing::warn!("Flit did not finish shutting down within 5 seconds; exiting anyway");
    }
    drop(runtime);
    result
}
