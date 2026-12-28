<p align="center">
  <img src="assets/logo/icon-256.png" width="128" alt="Flit logo">
</p>

<h1 align="center">Flit</h1>

<p align="center">
  <strong>Fast, resumable downloads and BitTorrent management for Windows</strong><br>
  Segmented HTTP/HTTPS downloads, queues and scheduling, category folders,<br>
  per-file torrent controls, and Chrome/Brave integration — in a lightweight Rust desktop app.
</p>

<p align="center">
  <a href="https://github.com/salehefx/flit/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/salehefx/flit?style=flat-square&label=Latest%20release&color=2563EB"></a>
  <a href="https://github.com/salehefx/flit/releases"><img alt="Total downloads" src="https://img.shields.io/github/downloads/salehefx/flit/total?style=flat-square&color=2563EB"></a>
  <a href="LICENSE"><img alt="License: GPL-3.0" src="https://img.shields.io/github/license/salehefx/flit?style=flat-square&color=2563EB"></a>
  <img alt="Platform: Windows 10/11 x64" src="https://img.shields.io/badge/Platform-Windows%2010%2F11%20x64-2563EB?style=flat-square">
  <img alt="Built with Rust" src="https://img.shields.io/badge/Built%20with-Rust-2563EB?style=flat-square">
</p>

<p align="center">
  <a href="https://github.com/salehefx/flit/releases/latest"><strong>Download for Windows</strong></a> ·
  <a href="#installation">Installation</a> ·
  <a href="#using-flit">User guide</a> ·
  <a href="#building">Build from source</a> ·
  <a href="#license">License</a>
</p>

---

## Highlights

| Area | What Flit does |
|---|---|
| **Downloads** | Segmented, resumable HTTP/HTTPS downloads with crash-safe checkpoints and safe overwrite handling |
| **Torrents** | Magnet/`.torrent` support with per-file selection, per-file progress, seeding controls, and a configurable default torrent folder |
| **Queues & scheduling** | Multiple queues with concurrency limits, retries, one-time/weekly schedules, and optional post-completion actions |
| **Organization** | Automatic category folders for normal downloads, custom destinations per download, and a separate default torrent folder |
| **Browser integration** | Chrome/Brave/Chromium/Edge extension for automatic capture, right-click handoff, and collecting all links from a page |
| **Tray-first workflow** | Close the window to the tray while downloads continue; pause/resume all from the app or tray |
| **Updates** | Checksum-verified in-app updates for installed copies |

## Quick start

1. Download the installer from the [latest release](https://github.com/salehefx/flit/releases/latest).
2. Run `Flit-Setup-<version>.exe` and choose **Install for me only** or **Install for all users**. Pick the download folder during setup (defaults to your Downloads folder, or the shared Public Downloads folder for all-users installs).
3. In Chrome/Brave/Edge, load the unpacked extension from the installed `extension` folder once (see [Browser integration](#browser-integration-chrome--brave)).
4. Add a link with **+ Add URL**, a batch with **Add Links**, or a magnet/`.torrent` with **Add Torrent**.

> **Status:** current releases are usable Windows desktop builds under active development. See [Limitations](#limitations).

## Contents

- [Installation](#installation)
- [Using Flit](#using-flit)
- [Download folders and categories](#download-folders-and-categories)
- [Torrents](#torrents)
- [Browser integration](#browser-integration-chrome--brave)
- [Data locations](#data-locations)
- [Building](#building)
- [Development layout](#development-layout)
- [Limitations](#limitations)
- [License](#license)

## Installation

### Download

Download the latest **Flit-Setup-0.1.6.exe** installer or portable zip from the
[GitHub Releases page](https://github.com/salehefx/flit/releases/latest).

### Installer (recommended)

Run `Flit-Setup-0.1.6.exe` (built locally at `dist\installer\Flit-Setup-0.1.6.exe`). It offers both modes:

- **Install for all users** — UAC prompt, installs to `C:\Program Files\Flit`, shortcuts and uninstaller are per-machine. Install/repair/update/uninstall require administrator approval.
- **Install for me only** — no UAC prompt, installs to `%LOCALAPPDATA%\Programs\Flit`, shortcuts and uninstaller are per-user.

Both modes show a **Select Destination Location** page so you can keep the default or browse to another program
folder. Upgrades reuse the previously installed program folder. Choosing “Install for me only” and pointing at
`Program Files`, `Program Files (x86)` or `C:\Windows` is blocked with a clear message instead of failing with an
access-denied error.

**Download folder behavior:**

- Both install modes show a **Choose download folder** page so you can browse to where Flit should save files.
- **Install for me only:** the default is `%USERPROFILE%\Downloads\Flit`. Setup creates that root plus `Torrents`
  and the category folders (`Video`, `Music`, `Compressed`, `Images`, `Documents`, `Programs`, `Other`) and writes
  initial settings for the current user.
- **Install for all users:** the default is `C:\Users\Public\Downloads\Flit`, a shared folder accessible to every
  local Windows user (the installer grants standard users modify access and creates the category/Torrents
  folders). Setup stores this as a machine-wide default; each Windows user without their own `config.toml` uses it
  on first launch and can still change the downloads root later in Settings. Download history/database remains
  per-user, so users share the folder but not the Flit UI history.
- **`/DOWNLOADDIR=<folder>`:** overrides the page default in both modes, including silent installs
  (`Flit-Setup.exe /VERYSILENT /ALLUSERS /DOWNLOADDIR=D:\Downloads\Flit`). In that case the folder is created and
  seed settings are written for the launching user; an all-users install also stores the machine-wide default.
- Existing `config.toml` is never overwritten by reinstalling or upgrading.
- If Flit is running when Setup starts, the installer asks it to exit gracefully through
  `flit.exe --exit` (downloads checkpoint, tray-hidden window closes too). Older Flit versions that
  predate `--exit` get a clear prompt to exit Flit from the tray and retry instead of hanging.

The setup helper steps (`--init-defaults`, `--register-browser-host`, and the optional startup task's
`--set-startup`) run as the original user via `runasoriginaluser`/`ExecAsOriginalUser`, so with standard User
Account Control the config, browser-host registry keys and optional Startup entry land in the logged-in user's
profile even when an administrator approves the UAC prompt. Caveat: those original-user helpers have no effect if
Setup was started via “Run as administrator” or from an already-elevated process; in that case they run as that
elevated account. The uninstall startup cleanup removes the current user's startup value; under over-the-shoulder
elevation where a different administrator installs for all users, remove the standard user's `Flit` value from
`HKCU\Software\Microsoft\Windows\CurrentVersion\Run` manually after uninstalling if needed.

Flit normally runs as a normal user; your database/config/logs stay under `%LOCALAPPDATA%\Flit`. If Setup
itself was launched elevated (for example via “Run as administrator” or from an already-elevated process), the
postinstall launch and helper steps can also run elevated. The **Start with Windows** installer task writes the
startup entry for the user running the installer (`HKCU\...\Run`).

- Adds Start Menu shortcuts, an optional Desktop shortcut, and an uninstaller.
- Offers **Start Flit when Windows starts (minimized to the tray)** as an installer task (checked
  by default; can be changed later in Flit Settings or Windows Task Manager → Startup apps).
- Automatically registers `flit-host.exe` as the browser native-messaging host for Flit's pinned
  extension ID (Chrome, Brave, Chromium and Edge registry locations). Loading the unpacked
  extension is the only browser step; no extension ID copy/paste is needed. Reinstalling or
  upgrading preserves any extra extension ID saved in Flit Settings.
- Checks helper exit codes and warns if folder seeding or browser-host registration could not
  complete, instead of silently reporting success.
- Uninstall removes the app, shortcuts, startup value (even if you enabled startup later from
  Settings), browser host registry keys and the native host manifest; your
  download database/config/logs under `%LOCALAPPDATA%\Flit` are kept.

### Settings and dialogs

Settings uses a searchable left navigation list (**Downloads**, **Torrents**, **General**,
**Browser integration**, **Updates & About**) with the selected section shown on the right.
**Downloads** combines destination, the category-folder editor, connections per download, and
the global speed limit in separate cards; **Torrents** covers the default torrent folder, seeding,
and DHT (applied on next launch). Save is enabled only when settings changed, **Cancel** reverts
edits, and closing with unsaved changes asks whether to discard them. Dialogs and windows clamp
their sizes to the current Flit viewport; the larger forms (Add Links, Add Torrent, Download
details, Scheduler, Settings, and updates) scroll internally while compact confirmations use
wrapped text and bounded widths.

### Portable folder

Extract `Flit-0.1.6-portable.zip` (or run the locally built `dist\Flit\flit.exe`) directly without
installing. `flit.exe` and `flit-host.exe` must stay together, and the portable folder still keeps
its database/config/logs in `%LOCALAPPDATA%\Flit`. For browser integration from a portable copy,
run `flit.exe --register-browser-host` once. Portable copies show in-app update notifications but
do not install updates automatically; use the release page to download the new portable zip.

### In-app updates

- Installed copies check GitHub Releases for a newer version at most once a day (`Settings →
  Check for updates automatically`), and **Check for updates** in Settings checks immediately.
- When an update is available, the update dialog shows release notes and can download
  `Flit-Setup-<version>.exe` while showing progress. The download is verified against the
  release's `SHA256SUMS.txt` before it can be installed.
- **Install and restart** closes Flit gracefully (active downloads checkpoint), runs the installer
  silently in the same install mode, and relaunches Flit. All-users installs may still show a UAC
  prompt.
- If a release has no checksum file, automatic installation is disabled and only **View release**
  is offered.
- When an update is available, a banner appears below the toolbar and a filled accent button
  (`Update to <version>`) appears in the status bar. Settings also highlights the Updates section.

## Using Flit

### Adding downloads

- **+ Add URL** — one HTTP/HTTPS/magnet link. **Save to** defaults to *Automatic by category*
  and shows the resolved folder (for a magnet, the configured default torrent folder). Choose *Specific folder* to
  browse to a different destination for that download. Choose a queue, then *Download Now* or
  *Download Later*.
- **Add Links** — opens a picker that reads the clipboard once. Paste a list of links (for
  example from a site's *Copy all links* button), click **Find Links**, let Flit check names
  and sizes, then tick the files you want and click **Download Selected** or **Download Later**.
  Each row shows its **Folder** (auto category, `Torrents`, or the selected specific folder).
  *Save to* can be *Automatic by category* or a *Specific folder*; click **Select folder…** to
  choose a destination for the batch (this switches to *Specific folder* automatically).
  Checkboxes support Shift-click ranges, filtering by text/type, *Select all filtered* and
  *Select none*. There is no background clipboard watcher.
- **Add Torrent** — paste a magnet link, a `.torrent` URL, or a local `.torrent` path (or drop a
  `.torrent` file onto the window), click **Fetch File List**, tick files, then download. Save
  location defaults to the configured torrent folder (Settings → Torrents; follows
  `<downloads root>\Torrents` unless a separate folder is set); use **Browse…** for a different
  folder for this torrent or **Default Torrents** to reset to the setting.
- Command line / shortcuts: `flit.exe <URL|magnet|file.torrent>` hands the link to the running
  instance (or starts Flit), and `flit.exe --tray` starts hidden in the notification area.
- **Specific folder fields** in every add dialog require a full folder path; use **Browse…** or
  enter an absolute path such as `D:\Downloads`. Empty or relative paths are rejected instead of
  silently falling back to the default folder.

### Existing files and overwrite prompts

- **Normal HTTP/HTTPS downloads:** if a file with the target name already exists, Flit pauses
  before overwriting and asks whether to **Overwrite existing** or **Keep both**. *Keep both*
  saves alongside the existing file using the next numbered name (`Name (1).ext`, `Name (2).ext`,
  …). The prompt appears for add dialogs, browser captures, CLI/second-instance links, queued
  items, and when a matching file appears while a download is still running.
- **Overwrite is safe until completion:** the existing file is left untouched while the new
  download is written to a `.flit.part` file; it is replaced atomically only after the new download
  completes successfully. Cancelling or failing the download leaves the original file intact.
- **Part files are reserved atomically:** two same-name downloads cannot share or truncate each
  other's part file, and finalizing never replaces an existing file unless you explicitly chose
  *Overwrite*.
- **Waiting items** show status **Needs decision**. Right-click the row and choose **Resolve
  conflict…** to bring the prompt back if you closed it with *Decide later*.
- **Torrents:** Flit checks the selected output files before adding and lists any existing files.
  Nothing is overwritten unless you explicitly click **Overwrite existing files**; you can instead
  change the destination folder. A torrent that collides while queued also waits in the
  **Needs decision** state with the same choices.
- Both conflict choices are remembered on the download record so retries and resumes do not ask
  again.

### Download list

- Toolbar: Add URL, Add Links, Add Torrent, Pause, Resume, Delete, Scheduler, Settings.
- Status bar: item/active counts, total speed, **Pause all** and **Resume all**, and version.
  Pause all applies to queued, probing, and downloading items; Resume all applies to paused and
  failed items and works the same as the tray menu's Pause all / Resume all entries.
- Sidebar: All / Unfinished / Finished / Downloads / Torrents and queues with running state.
- Table: name, folder button, size, progress, speed, time left, status, queue, and added date/time
  (local time; full timestamp on hover).
- Click the folder icon next to a download to open its folder; completed files are opened in
  Explorer with the file selected. Double-click a completed row to open it (single-file torrents
  open the file; multi-file torrents open their output folder); double-click a running row for
  details. Right-click anywhere on a row for Details, Open file/folder, Pause/Resume, Copy source
  URL, Remove, or Delete with file.
- If a completed file or its folder was moved, renamed, or deleted outside Flit, opening it shows
  a **File no longer exists** / **Folder no longer exists** dialog with the saved path instead of
  a transient error; Flit does not search for or relink moved files.
- Details show HTTP connection/segment progress and torrent state (ratio, uploaded bytes),
  added/started/finished timestamps, a per-download speed limit in KB/s (0 = unlimited), and
  **Change folder…** for queued/paused downloads (paused HTTP downloads move their part file
  too). Completed files and torrents that have already started cannot be moved from Flit yet.
- Details for a torrent list every file with a **Download** checkbox, size, per-file progress,
  and status (`Downloading` / `Paused` / `Checking` / `Completed` / `Skipped`). Unchecking skips
  the file without deleting downloaded data; checking it resumes it. Selection is saved with the
  download. If every file is unchecked on an active torrent, it pauses with **No files selected**
  and resumes automatically when any file is checked again; a manually paused torrent stays paused
  until resumed. Completed files remain checkable for selection but are never deleted by the
  toggle. BitTorrent pieces can span adjacent files, so a skipped file may still receive boundary
  bytes needed by an active neighbor.
- Closing the window hides to the tray while Flit keeps running. Choose **Exit** from the tray
  (or use the window close only when close-to-tray is disabled) to actually quit. The tray menu
  has Open Flit, Pause all, Resume all, and Exit.
- **Start with Windows:** Settings → *Start Flit with Windows* writes the per-user startup entry
  (`flit.exe --tray`). The installer also offers this as a task; both point at the installed
  `flit.exe`. Flit reconciles this setting with the actual Windows startup entry on launch, and the
  uninstaller removes the entry even if it was enabled later from Settings.

### Scheduler

Open **Scheduler** from the toolbar. Left side: queues (create, delete, start now/stop, max active
downloads). Right side: **Schedule** and **Files in queue**.

- Pick **Once** (date + time) or **Weekly** (days + time), optional **Stop at**, retries per file,
  and an action when finished: Do nothing, Exit Flit, Sleep, or Shut down.
- A schedule must be enabled and Flit must be running (it may be hidden in the tray).
- Weekly schedules with a stop time define an active window; windows may cross midnight. A
  weekly schedule without a stop time simply starts the queue at its time. One-time starts that
  pass while Flit is not running are marked missed in the Scheduler.
- When a scheduled queue finishes, if every item completed, Flit shows a cancelable 30-second
  countdown before Exit/Sleep/Shut down. If any item failed or was paused, the power action is
  skipped to keep the PC on.
- v0.1 does **not** wake a sleeping PC and does not register Windows Task Scheduler tasks.

### Download folders and categories

Settings → **Downloads → Normal downloads folder** has a **Browse…** button and a switch to sort
normal downloads into category folders by file type. Default categories and folders:

| Category | Folder | Extensions |
|---|---|---|
| Video | `Video` | mkv, mp4, avi, mov, webm, m4v, wmv, flv, ts, mpg, mpeg, 3gp |
| Music | `Music` | mp3, flac, wav, m4a, ogg, aac, opus, wma |
| Compressed | `Compressed` | zip, rar, 7z, tar, gz, bz2, xz, zst |
| Images | `Images` | jpg, jpeg, png, gif, webp, bmp, svg, tiff, tif, heic |
| Documents | `Documents` | pdf, doc, docx, txt, rtf, odt, xls, xlsx, ppt, pptx, csv, epub, mobi |
| Programs | `Programs` | exe, msi, msix, appx, bat, cmd, ps1 |
| Other | `Other` | unmatched files |

- Category names, folder names, extension lists and enabled state are editable; custom categories
  can be added and removed, and **Reset categories** restores the defaults. Extensions must be
  unique across enabled categories, and enabled categories must use distinct folder names
  (case-insensitive on Windows). “Other” is a read-only catch-all and has no extension list.
- Unmatched files go to the enabled `Other` folder, or directly to the downloads root if `Other`
  is disabled/removed.
- **Torrents are never sorted by type:** they use the default torrent folder from
  Settings → Torrents, which follows `<downloads root>\Torrents` unless a separate folder is set.
- Classification happens using the final filename (resolved from the server/torrent metadata)
  before the file is created, so files land in the correct folder from the start.
- Changing category settings affects new downloads only; existing files are not moved.
- Every add dialog has a **Browse…** folder picker: Add URL, Add Links, Add Torrent, and Settings.
- Existing settings from older builds keep their old download folder and start with autosort off
  until enabled; fresh installs default to `%USERPROFILE%\Downloads\Flit` with autosort on.

### Torrents

- Magnet links and `.torrent` files are downloaded with an embedded `librqbit` engine. New
  torrents use the default torrent folder from Settings → Torrents, which follows
  `<downloads root>\Torrents` unless a separate folder is configured. Individual torrents can
  still override the folder in the Add Torrent dialog.
- **Stop seeding when complete** is the default. In Settings you can enable seeding with a share
  ratio limit and/or a time limit. A completed torrent frees its queue slot; seeding (if enabled)
  continues independently, and a scheduled shutdown/sleep/exit will stop seeding.
- Duplicate torrents are detected by info hash; adding one that is already in the list fails the
  duplicate row with a clear message instead of creating two copies. Removing a duplicate that is
  still being added never deletes the already-managed torrent or its files.
- Per-file selection can be changed after starting from **Download details → Torrent files**:
  check a skipped file to resume it or uncheck an active file to skip it. Those file-selection
  changes are persisted with the torrent record.
- Runtime per-torrent rate limits are not exposed in the UI yet; global HTTP download limits and
  per-HTTP-download limits are supported.

### Browser integration (Chrome / Brave)

The extension lives in `extension/` (or `extension/` next to the installed app) and needs no
build step. See [`extension/README.md`](extension/README.md) for the full details.

**Stable extension ID:** the extension pins a fixed ID (`dffeholcjjdphalijhckpfbgipplecoa`) in its
manifest, so loading it unpacked on any machine gives the same ID. The installer automatically
registers the browser native-messaging host for that ID; there is no ID to copy or paste.

Quick setup:

1. Install Flit (the host is registered automatically) — or for a portable/dev build run
   `flit.exe --register-browser-host` once, or use the guided helper:
   `powershell -NoProfile -ExecutionPolicy Bypass -File scripts\setup-browser-extension.ps1`
   (it registers the host, opens the extension folder in Explorer, copies its path, and opens
   the extensions page in installed Chrome/Brave/Edge).
2. Open `chrome://extensions` or `brave://extensions`, turn on **Developer mode**, click
   **Load unpacked**, and choose the `extension` folder (Start Menu also has a shortcut that
   opens the installed extension folder).
3. That's it. If the browser was already open while installing/registering, reload the extension
   or restart the browser once. The Settings page has a **Register browser host** button to
   repair the registration if needed; the **Extra extension ID** field is only for a future
   Chrome Web Store-published ID.

A fully click-once “Add to Chrome → Enable” flow (like IDM's store extension) would require
publishing Flit's extension on the Chrome Web Store; browsers do not let installers silently load
extensions. The pinned-ID unpacked flow above removes the ID step and needs only Developer mode →
Load unpacked once.

What the extension does:

- **Automatic download capture** (default on, toggle in the extension popup): HTTP(S) downloads
  are handed to Flit and cancelled in the browser only after Flit accepts the handoff. If Flit
  is not running, the browser keeps the download. Handoffs carry an idempotency key and retry once
  after a timeout so a slow response does not create a duplicate download; if the target filename
  already exists, Flit accepts the handoff into the **Needs decision** prompt described above.
- **Right-click → Download with Flit** on links and media.
- **Send page links to Flit** from the page context menu or popup: collects links on the page
  and opens Flit's **Add Links** picker filled in with those links.
- Unsupported downloads (`blob:`, `data:`, DRM-protected streams, etc.) stay in the browser.
- Cookies and Referer are passed transiently so login-protected links can be captured. Cookies
  collected from a page are only sent back to URLs on that same origin. They are never written to
  logs or the database.

If you prefer not to use the extension, copying links into **Add Links** from the clipboard works
without it.

## Data locations

| Item | Location |
|---|---|
| Database | `%LOCALAPPDATA%\Flit\flit.db` |
| Settings | `%LOCALAPPDATA%\Flit\config.toml` |
| Logs | `%LOCALAPPDATA%\Flit\logs\flit.<date>.log` |
| Torrent engine data / saved `.torrent` inputs | `%LOCALAPPDATA%\Flit\torrents\` |
| Local IPC token | `%LOCALAPPDATA%\Flit\ipc.token` (regenerated each run) |
| Default downloads root | Per-user default `%USERPROFILE%\Downloads\Flit`; all-users default `C:\Users\Public\Downloads\Flit` (both chosen on the installer's download-folder page; editable with Browse in Settings / add dialogs) |
| Category folders | `<root>\Video`, `Music`, `Compressed`, `Images`, `Documents`, `Programs`, `Other` |
| Default torrent folder | `<root>\Torrents` by default, or the separate folder configured in Settings → Torrents |

Settings changed in the UI are saved to `config.toml`. If `config.toml` cannot be read, is not
valid UTF-8, or cannot be parsed, Flit backs up the original to `config.toml.bak` where possible,
starts with defaults, and shows a visible warning instead of silently discarding the file.

Flit refuses to start with a clear error dialog if its database cannot be opened or read, rather
than running with temporary in-memory storage. Your downloads are left untouched so you can close
any other program using the database and try again (or back up `flit.db` before resetting it).
Folder moves are recorded in a pending-move journal and reconciled on the next start if Flit
exits or the database write fails mid-move. Proxy authentication, per-site logins and full browser
profiles are not implemented in v0.1.

## Building

Requirements:

- Windows 10/11 x64
- Rust MSVC toolchain (`rustup default stable-x86_64-pc-windows-msvc`)
- Visual Studio Build Tools with **Desktop development with C++** and a Windows SDK
- Git (only for development)

```powershell
# Debug build (console window stays attached in debug builds; useful for logs)
cargo build --workspace

# Run Flit
cargo run -p flit-app

# Run all tests
cargo test --workspace

# Formatting / lint checks
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
```

A release build is produced with:

```powershell
cargo build --release -p flit-app -p flit-host
```

Release binaries (v0.1.2 and newer) link the MSVC C runtime statically via `.cargo/config.toml`, so
they do **not** require the Microsoft Visual C++ 2015–2022 Redistributable on end-user PCs. Earlier
v0.1.x releases were built against the dynamic runtime and need that redistributable installed.

`flit.exe` and `flit-host.exe` must live in the same folder (Cargo puts both in
`target\release` or `target\debug`).

### Packaging (portable folder + installer)

Inno Setup is required for the installer (Inno Setup 6.3 or newer; `ISCC.exe` is located
automatically).

```powershell
# Portable folder under dist\Flit
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\package.ps1

# Portable folder + installer under dist\installer\Flit-Setup-0.1.6.exe
# Also creates dist\Flit-0.1.6-portable.zip and dist\SHA256SUMS.txt
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\build-installer.ps1
```

`dist\SHA256SUMS.txt` is required for in-app updates and must be uploaded with the installer and
portable zip on each GitHub release.

The icon assets under `assets\logo` (SVG source, PNG sizes and multi-resolution `flit.ico`) are
generated from `scripts\make-icons.ps1`; the same artwork is used for the exe resources, window
icon, tray icon, installer and browser extension icons.

## Development layout

| Crate | Purpose |
|---|---|
| `crates/flit-core` | Shared domain types, settings, paths |
| `crates/flit-http` | Probe, segmented resumable HTTP engine, rate limiter, checkpointing |
| `crates/flit-store` | SQLite schema, migrations, CRUD |
| `crates/flit-scheduler` | Pure schedule rules (windows, DST, missed runs), countdown policy |
| `crates/flit-torrent` | `librqbit` wrapper: preview, add, pause/resume, files, delete, snapshots |
| `crates/flit-platform` | Windows sleep/shutdown and startup registration |
| `crates/flit-app` | Background `AppService`, local IPC, egui desktop UI (`flit.exe`) |
| `crates/flit-cli` | Headless development CLI (`get`, `resume`, `list`, `probe`) |
| `crates/flit-testlab` | Fault-injecting HTTP test server and manual test fixture |
| `crates/flit-host` | Browser native-messaging host (`flit-host.exe`) |
| `extension/` | Chromium MV3 extension for Chrome and Brave |

### Debug helpers

```powershell
# Start a local fault-injectable HTTP file server (prints its URL)
cargo run -p flit-testlab -- 33554432

# Add the printed URL to Flit from another terminal, or use the CLI:
cargo run -p flit-cli -- get "http://127.0.0.1:<port>/file?filename=sample.bin" -o .
cargo run -p flit-cli -- list --db "$env:LOCALAPPDATA\Flit\flit.db"
cargo run -p flit-cli -- resume <download-id>
```

The HTTP engine is tested for multi-segment downloads, fallback for servers without range
support, chunked unknown-length streams, redirects, truncated ranges, pause/resume, validator
changes, crash recovery via a killed CLI process, rate limiting and filename/path safety, including
existing-file Ask/Overwrite/KeepBoth flows, concurrent same-name part reservation, mid-download
final-name collisions, and pre-cancelled resume checkpoints. Store tests cover v1/v2 schema
migration, conflict choices and pending-move rows; torrent tests cover existing-output detection
and path-traversal rejection. The scheduler is tested for active windows, cross-midnight runs, DST
gaps/repeated hours, missed one-time runs and countdown policy.

## Limitations (v0.1)

- Windows 10/11 only. No Linux/macOS build.
- No wake-from-sleep or Windows Task Scheduler registration; schedules run while Flit is open or
  in the tray.
- Chrome/Brave extension is loaded unpacked; not published to browser stores. `<all_urls>` host
  permission is used for cookie access across CDNs in this personal-use build.
- Firefox extension is not included.
- No FTP/SFTP, video-site extraction, link grabber, Metalink, remote control or aria2 RPC.
- Browser handoff with cookies/Referer works for the current run; after restarting Flit, a paused
  browser-protected download may need to be re-handed from the browser if the site rejects
  cookie-less requests.
- Seeding is off by default; per-torrent runtime speed limits are not in the UI yet.
- In-app updates support installed copies (checksum-verified installer download and silent
  restart); portable copies still update from the release page. Code signing is not done yet, so
  Windows SmartScreen may show an unknown-publisher warning for downloaded installers. Debug
  builds keep a console window open; release builds hide it.
- Windows 10 is supported by the code paths used but was not separately tested on a Windows 10
  machine during development.

## License

GPL-3.0-or-later. See `LICENSE` and `THIRD_PARTY_NOTICES.md`.
