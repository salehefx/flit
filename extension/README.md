# Flit Browser Helper

A Manifest V3 extension for Chrome and Brave that connects the browser to the Flit download
manager on Windows through the `com.flit.host` native messaging host.

The extension is plain hand-written JavaScript, HTML, and CSS. There is no Node, npm, bundler, build
step, framework, remote code, or external network request. Load the `extension/` folder directly as
an unpacked extension.

## Files

| File | Purpose |
|---|---|
| `manifest.json` | MV3 manifest, permissions, action popup, and icons. |
| `background.js` | Service worker: native messaging, auto-capture, context menus, link collection. |
| `popup.html`, `popup.css`, `popup.js` | Toolbar popup: host status, auto-capture toggle, and link collection button. |
| `extension-id.txt` | The pinned unpacked extension ID (`dffeholcjjdphalijhckpfbgipplecoa`). |
| `icons/icon16.png`, `icon32.png`, `icon48.png`, `icon128.png` | Flit logo mark (blue gradient rounded tile, white down arrow with speed lines), generated from `scripts/make-icons.ps1`. |

## Loading the extension unpacked

### Chrome

1. Open `chrome://extensions`.
2. Turn on **Developer mode** (top right).
3. Click **Load unpacked** and select this `extension` folder (the folder containing `manifest.json`).
4. Optionally pin **Flit Browser Helper** from the extensions (puzzle-piece) menu.

### Brave

1. Open `brave://extensions`.
2. Turn on **Developer mode**.
3. Click **Load unpacked** and select this `extension` folder.
4. Optionally pin **Flit Browser Helper** from the extensions menu.

`manifest.json` contains a `"key"`, so the unpacked extension always gets the pinned ID
`dffeholcjjdphalijhckpfbgipplecoa` regardless of where the folder is located. There is no ID to
copy or paste. You can also run `scripts\setup-browser-extension.ps1` from the repository, which
registers the host, opens this folder in Explorer, copies its path to the clipboard, and opens the
extensions page in installed browsers.

## Registering the native host (`com.flit.host`)

The extension cannot work until Flit's native messaging host (`flit-host.exe`) is registered for
Flit's pinned extension ID.

- **Installed Flit:** the Inno Setup installer automatically runs `flit.exe --register-browser-host`
  and registers the host for Chrome, Brave, Chromium and Edge registry locations.
- **Portable / development build:** run `flit.exe --register-browser-host` once, or open
  **Flit Settings → Register browser host**.
- Start Flit. Click the extension icon; the popup should say **Flit is running**.
- If registration was done while the browser was open and the host is still reported as not
  reachable, reload the extension or fully restart the browser.
- The Settings field labeled **Extra extension ID** is only needed if you also install a differently
  ID'd build (for example a future Chrome Web Store listing); both IDs are then written to
  `allowed_origins`.

Flit writes the native host manifest to `%LOCALAPPDATA%\Flit\native-host\com.flit.host.json` and
points browsers at it through per-user registry values:

- Chrome: `HKCU\Software\Google\Chrome\NativeMessagingHosts\com.flit.host`
- Brave: `HKCU\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\com.flit.host`
- Chromium: `HKCU\Software\Chromium\NativeMessagingHosts\com.flit.host`
- Edge: `HKCU\Software\Microsoft\Edge\NativeMessagingHosts\com.flit.host`

The manifest looks like this (Flit writes the actual `flit-host.exe` path):

```json
{
  "name": "com.flit.host",
  "description": "Flit browser download handoff host",
  "path": "C:\\Users\\<you>\\AppData\\Local\\Programs\\Flit\\flit-host.exe",
  "type": "stdio",
  "allowed_origins": ["chrome-extension://dffeholcjjdphalijhckpfbgipplecoa/"]
}
```

The uninstaller removes these registry values and the native-host manifest folder; your Flit data
(download database, config, logs) is left in place.

## What it does

### Automatic download capture

When `autoCapture` is enabled (the default), `background.js` listens for
`chrome.downloads.onCreated`:

- Downloads are considered only if the URL starts with `http://` or `https://`. `blob:`, `data:`,
  `file:`, extension URLs, and other schemes are left alone.
- Downloads created by this extension itself (`byExtensionId`) are ignored, and an in-flight guard
  set of download IDs prevents duplicate handoffs.
- The service worker reads the `autoCapture` setting from `chrome.storage.local`. If it is off, the
  event is ignored and the browser keeps the download.
- For eligible downloads it gathers `url` (`finalUrl` when present, otherwise `url`), `filename` (the
  last path component of the browser's suggested local filename, or `null`), `mime`, `total_bytes`
  (`totalBytes` when greater than 0, otherwise `null`), `referrer`, the browser user agent, and a
  Cookie header built with `chrome.cookies.getAll({ url })`.
- It sends `capture_download` to `com.flit.host` with a 2500 ms timeout.
- If Flit replies with `ok: true` and `accepted: true`, the browser download is cancelled with
  `chrome.downloads.cancel(id)` and its downloads-list entry is removed with
  `chrome.downloads.erase({ id })`, each in its own `try`/`catch`. The extension never calls
  `removeFile()`.
- If Flit is not running, rejects the handoff, replies with something malformed, disconnects, or
  times out, the browser keeps its download. No badge or notification is shown for automatic capture.

### Manual "Download with Flit" handoff

Right-click context menus are rebuilt on install/update and browser startup:

- **Download with Flit** on a link (`flit-download-link`) uses `info.linkUrl`.
- **Download with Flit** on a video, audio, or image element (`flit-download-media`) uses
  `info.srcUrl`.
- Both send `capture_download` with the target URL, the page URL as `referrer` when available, the
  Cookie header for the target, and the user agent. Because these are manual URL handoffs with no
  browser download item, `filename`, `mime`, and `total_bytes` are `null`; Flit resolves those from
  the URL and the server response. No browser download was started, so nothing is cancelled.
- Non-HTTP(S) targets are ignored. If Flit accepts, the toolbar icon briefly shows a green `✓` badge.
- If Flit rejects the handoff, is unreachable, or times out, a red `!` badge is shown and the target
  is opened in a new active tab as a fallback so the right-click action does not silently disappear.

### Collect links from the current page

Invoke either the right-click page menu **Send page links to Flit** (`flit-collect-links`, available
on `http://` and `https://` pages) or the popup button **Send links on this page to Flit**.

The background injects a self-contained function with `chrome.scripting.executeScript` into the top
frame of the active tab. It:

- Reads `document.querySelectorAll('a[href]')`, resolves each `anchor.href` to an absolute URL, and
  keeps only `http://` and `https://` links.
- Dedupes by exact URL, keeping the first occurrence and its text.
- Sets each link's `text` to `(anchor.innerText || anchor.title || '').trim().slice(0, 300)`.
- Caps the list at 5000 links and returns `{ pageUrl, pageTitle, links }` along with the page's
  `location.href` and `document.title`.

The service worker then collects a Cookie header for the page URL, uses the tab URL as `referrer`,
and sends `collect_links`. A green `✓` badge means the host accepted the list; a red `!` badge means
the host rejected it, was unreachable, or the page could not be read. The popup also shows a detailed
status message and link count. The extension does not inject a content script automatically or run
the collector without an explicit user action.

### Popup

- Shows **Flit is running** or **Flit is not reachable** by sending a `ping` request to the host.
- Provides an accessible **Auto-capture downloads** switch (`role="switch"`). Its value is stored in
  `chrome.storage.local` under the key `autoCapture` and defaults to `true`.
- Provides the **Send links on this page to Flit** button, which uses the same collector and
  `collect_links` handoff as the page context menu.
- Shows a short hint about right-clicking links and media for manual handoffs.
- Uses only local assets, system fonts, and light/dark colors via `prefers-color-scheme`.

## Native messaging protocol

Every request opens a fresh native port with `chrome.runtime.connectNative('com.flit.host')`, posts
one plain JSON object (never wrapped in an envelope), waits for one plain JSON object reply, then
disconnects. Timeouts are 2500 ms for `ping` and `capture_download`, and 3000 ms for `collect_links`.
Because each request uses its own connection, the host should handle one request per connection and
exit when its stdin closes.

### Requests (extension to host)

`capture_download` is used for both automatic download capture and manual link/media handoffs:

```json
{
  "type": "capture_download",
  "url": "https://example.com/file.zip",
  "filename": "file.zip",
  "referrer": "https://example.com/page",
  "cookies": "session=abc; theme=dark",
  "user_agent": "Mozilla/5.0 ...",
  "mime": "application/zip",
  "total_bytes": 1048576
}
```

| Field | Type | Notes |
|---|---|---|
| `type` | string | Always `"capture_download"`. |
| `url` | string | HTTP(S) target URL. |
| `filename` | string \| null | Last path component of the browser's suggested filename for auto-capture; `null` for manual handoffs. |
| `referrer` | string \| null | Download item referrer, or the page URL for manual handoffs. |
| `cookies` | string \| null | `name=value; name2=value2` built from `chrome.cookies.getAll({ url })`; HTTP-only cookies are included. `null` when there are none or the read failed. |
| `user_agent` | string \| null | Browser user agent at handoff time. |
| `mime` | string \| null | Download item MIME type; `null` for manual handoffs or unknown. |
| `total_bytes` | number \| null | Positive total size when known; `null` otherwise. |

`collect_links` is used by the page context menu and the popup button:

```json
{
  "type": "collect_links",
  "page_url": "https://example.com/links",
  "page_title": "Example links",
  "referrer": "https://example.com/links",
  "cookies": "session=abc",
  "links": [
    { "url": "https://cdn.example.com/a.zip", "text": "Download A" }
  ]
}
```

`ping` checks whether the host can answer:

```json
{ "type": "ping" }
```

### Responses (host to extension)

Accepted capture/collect:

```json
{ "ok": true, "accepted": true, "reason": null }
```

Ping while Flit is running:

```json
{ "ok": true, "accepted": true, "running": true, "reason": null }
```

Rejected or host/app not running:

```json
{ "ok": false, "accepted": false, "reason": "not_running" }
```

```json
{ "ok": false, "accepted": false, "reason": "app_rejected" }
```

`reason` may be another diagnostic string. The extension preserves a non-empty string reason from a
well-formed rejection (`ok: false`, `accepted: false`). Any missing reply, disconnect, timeout,
non-object, or malformed reply is treated as
`{ "ok": false, "accepted": false, "reason": "not_running" }`.

## Permissions and why they are needed

| Permission | Rationale |
|---|---|
| `downloads` | Observe new browser downloads with `chrome.downloads.onCreated` and, only after Flit accepts auto-capture, call `cancel` and `erase` for that download ID. |
| `cookies` | Build the Cookie header for the target URL or page URL with `chrome.cookies.getAll({ url })`. Includes HTTP-only cookies; no cookie data is stored by the extension. |
| `nativeMessaging` | Communicate with the local `com.flit.host` native host. |
| `contextMenus` | Add the right-click **Download with Flit** entries and the page-menu **Send page links to Flit** entry. |
| `storage` | Persist the `autoCapture` boolean in `chrome.storage.local`. |
| `scripting` | Inject the self-contained link collector into the active tab only when the user invokes collect links. |
| `activeTab` | Access the active tab on explicit toolbar/popup and context-menu actions. |
| `host_permissions: ["<all_urls>"]` | Required in this personal v1 build so `chrome.cookies.getAll({ url })` can read cookies for arbitrary download and CDN URLs, so `chrome.scripting.executeScript` can read links from the current page, and so tab URL/title can be read without the broader `tabs` permission. |

`<all_urls>` causes Chrome/Brave to show a broad "read and change your data on websites" warning;
that is expected for an unpacked personal build. The extension registers no content scripts, makes
no network requests of its own, and only sends data to the local Flit native host. `notifications`
is not requested; feedback uses the popup and toolbar badge. `tabs` is not requested either.

## Disabling auto-capture

Click the Flit toolbar icon and turn off **Auto-capture downloads**. The popup writes
`{ "autoCapture": false }` to `chrome.storage.local`; the change takes effect for subsequent
downloads without restarting the browser. While off, the browser keeps new downloads and no
`capture_download` request is made automatically. The manual right-click handoffs and the popup's
link-collection button still work. Turn the switch back on to re-enable automatic capture. There is
no separate master switch inside the extension; to fully deactivate it, disable it from the
browser's extensions page.

## Known v1 limitations and assumptions

- **HTTP(S) only.** `blob:`, `data:`, `file:`, extension, and other non-HTTP(S) downloads are never
  intercepted. DRM-protected streams, MSE/EME playback, HLS/DASH players, and site-specific download
  flows that do not create a normal HTTP(S) browser download are not handled. Magnet links and
  `.torrent` files remain Flit's own responsibility.
- **Auto-capture is best effort.** The extension only sees `onCreated`, so a very small or fast
  download can finish before the cancel arrives. `cancel` and `erase` failures are logged and
  ignored; the extension never deletes a file with `removeFile()`, so a partial or completed file may
  remain on disk even if the history entry was removed. The browser's download shelf may briefly
  flash a cancelled item.
- **Timeouts.** If Flit is not running or does not answer within 2500 ms for a download handoff, the
  browser keeps the download. A host that is slow to cold-start can miss the window.
- **Host registration is external.** The extension cannot register `com.flit.host` itself. The host
  must be installed and registered for the exact browser and extension ID, and Flit must be running.
  Flit Settings is the supported place to register or repair the host.
- **One request per connection.** Each request opens and closes its own native port. The host is
  expected to reply with one plain JSON message and exit when stdin closes; there is no persistent
  session or shared state between requests.
- **Manual handoff metadata.** Right-click link and media handoffs have no browser download item to
  inspect, so `filename`, `mime`, and `total_bytes` are sent as `null`; Flit must derive them from the
  URL and the server response. If Flit rejects a manual handoff, the target opens in a new tab as a
  fallback (which can itself trigger a browser download and then auto-capture).
- **Cookies are limited to what the browser exposes for the URL.** HTTP-only cookies are included and
  Chrome omits expired cookies, but partitioned cookies, cross-domain redirect targets, or request
  headers such as `Authorization` are not reconstructed. Cross-domain redirects during a download may
  need cookies for the redirect host that the extension did not gather.
- **Collect links runs on regular web pages only.** Script injection is blocked on `chrome://`,
  `brave://`, `chrome-extension://`, browser Web Store pages, the built-in PDF viewer, and similar
  restricted pages; the popup reports that the page cannot be read. Only the top frame is scanned
  (no iframes), and only anchors present in the DOM at click time are collected. Links are deduped by
  exact URL (fragments count as different URLs), capped at 5000, and link text is capped at 300
  characters per link.
- **Pinned unpacked extension ID.** `manifest.json` includes a `key`, so the unpacked ID is always
  `dffeholcjjdphalijhckpfbgipplecoa`; the installer pre-registers the native host for it. A Chrome
  Web Store publication would get its own listing/review and ID; the Settings "Extra extension ID"
  field can allow that ID as well.
- **Local-only settings and no store packaging.** `autoCapture` is stored in `chrome.storage.local`
  and is not synced across profiles or browsers. This is an unpacked personal v1 extension: there is
  no store listing, auto-update channel, options page, or notification UI yet. Chrome and Brave are
  the supported targets.
- **Original icons.** The PNG icons in `icons/` were generated for this project (blue rounded square
  with a white downward arrow) and are not copied from IDM or any other download manager.
