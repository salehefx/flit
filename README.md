# Flit

A light, fast, reliable download and torrent manager for Windows 10/11, written in pure Rust.

Flit downloads HTTP/HTTPS files with segmented, resumable transfers, supports magnet links and
`.torrent` files through an embedded torrent engine, schedules queues while sitting in the tray,
and pairs with a Chrome/Brave extension for automatic browser download handoff.

## Status

Under active development. See `docs/` and the project plan for the current milestone.

## Layout

| Crate | Purpose |
|---|---|
| `crates/flit-core` | Shared domain types, events and errors |
| `crates/flit-http` | Segmented resumable HTTP engine, probe and speed limiter |
| `crates/flit-store` | SQLite persistence and migrations |
| `crates/flit-scheduler` | Queue scheduling rules and after-finish actions |
| `crates/flit-torrent` | `librqbit` wrapper |
| `crates/flit-platform` | Windows power and platform helpers |
| `crates/flit-app` | egui/eframe desktop application (`flit.exe`) |
| `crates/flit-cli` | Headless development CLI |
| `crates/flit-testlab` | Fault-injecting HTTP test server |
| `crates/flit-host` | Browser native-messaging host (`flit-host.exe`) |
| `extension/` | Chromium MV3 extension for Chrome and Brave |

## Building

Requires Windows with the Rust MSVC toolchain and Visual Studio Build Tools (Desktop development
with C++ and a Windows SDK).

```powershell
cargo build --workspace
cargo test --workspace
cargo run -p flit-app
```

## License

GPL-3.0-or-later. See `LICENSE` and `THIRD_PARTY_NOTICES.md`.
