#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod ipc;
mod service;
mod ui;

use std::sync::Arc;

use flit_core::paths;
use service::Command;

fn usage() -> &'static str {
    "Flit — light, fast download & torrent manager\n\
     \n\
     USAGE:\n\
       flit [URL | magnet-link | file.torrent]\n\
       flit --tray        start hidden in the notification area\n\
       flit --register-browser-host   register the browser extension helper and exit\n"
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

fn main() -> eframe::Result<()> {
    let _log_guard = init_logging();

    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if raw_args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", usage());
        return Ok(());
    }
    // Headless helper used by the installer and setup scripts: registers the browser
    // native-messaging host for Flit's pinned extension ID and exits.
    if raw_args.iter().any(|a| a == "--register-browser-host") {
        match ipc::register_native_host(None) {
            Ok(message) => {
                println!("{message}");
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
    }
    let mut start_hidden = false;
    let mut targets: Vec<String> = Vec::new();
    for arg in raw_args {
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
            std::process::exit(1);
        }
    };

    // Hand off to an already-running instance if there is one.
    if targets.is_empty() && start_hidden {
        if runtime.block_on(ipc::is_primary_running()) {
            return Ok(());
        }
    } else if targets.is_empty() {
        if runtime.block_on(ipc::try_forward_to_running(None)) {
            return Ok(());
        }
    } else {
        let first = targets[0].clone();
        if runtime.block_on(ipc::try_forward_to_running(Some(first))) {
            for target in targets.iter().skip(1) {
                let _ = runtime.block_on(ipc::try_forward_to_running(Some(target.clone())));
            }
            return Ok(());
        }
    }

    let handle = service::spawn_service(runtime.handle(), targets);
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

    shutdown_handle.send(Command::Shutdown);
    drop(runtime);
    result
}
