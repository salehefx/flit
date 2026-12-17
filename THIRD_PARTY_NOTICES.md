# Third-Party Notices

Flit is licensed under GPL-3.0-or-later. It uses open-source dependencies; their licenses and
notices are reproduced here and in the distributed package metadata.

## Direct dependencies

| Component | License | Use |
|---|---|---|
| eframe / egui / egui_extras | MIT OR Apache-2.0 | Desktop user interface |
| tokio | MIT | Async runtime |
| reqwest | MIT OR Apache-2.0 | HTTP client |
| rusqlite (bundled SQLite) | MIT; SQLite public domain | Local persistence |
| librqbit | Apache-2.0 | Embedded BitTorrent engine |
| tray-icon | MIT OR Apache-2.0 | Windows tray icon |
| chrono / chrono-tz | MIT OR Apache-2.0 | Time and timezone handling |
| windows-sys | MIT OR Apache-2.0 | Windows platform APIs |
| arboard | MIT OR Apache-2.0 | Clipboard access |
| open | MIT | Opening files/folders with the system handler |
| rfd | MIT | Native Windows folder picker dialogs |
| image | MIT OR Apache-2.0 | Decoding the embedded Flit logo PNGs |
| winresource | MIT | Embedding the Flit icon and version info in the Windows executables |

`librqbit` is Copyright Igor Katson and licensed under the Apache License, Version 2.0.

Additional transitive dependencies and their licenses are listed by `cargo metadata` and must be
included in release packaging. If code is borrowed from Mister Download Manager (GPL-3.0-or-later)
or another project, the source, commit and modifications will be recorded here.

## Assets

- UI icons: original Flit artwork unless listed here.
- Fonts are loaded from the installed Windows system when available; no Microsoft fonts are
  redistributed with Flit. Any bundled fallback font will be listed here with its license.
