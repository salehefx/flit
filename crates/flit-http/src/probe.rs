use std::path::Path;
use std::time::Duration;

use flit_core::ProbeInfo;
use percent_encoding::percent_decode_str;
use reqwest::header::{
    HeaderMap, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG,
    LAST_MODIFIED, RANGE,
};
use reqwest::{Client, StatusCode};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::error::{is_transient_status, HttpError};

pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub const READ_TIMEOUT: Duration = Duration::from_secs(30);
pub const PROBE_ATTEMPTS: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentRange {
    pub start: u64,
    pub end: u64,
    pub total: Option<u64>,
}

pub fn parse_content_range(value: &str) -> Result<ContentRange, HttpError> {
    let value = value.trim();
    let rest = value
        .strip_prefix("bytes ")
        .or_else(|| value.strip_prefix("BYTES "))
        .ok_or_else(|| HttpError::InvalidContentRange(value.to_string()))?;
    let (range_part, total_part) = rest
        .split_once('/')
        .ok_or_else(|| HttpError::InvalidContentRange(value.to_string()))?;
    let total = if total_part.trim() == "*" {
        None
    } else {
        Some(
            total_part
                .trim()
                .parse::<u64>()
                .map_err(|_| HttpError::InvalidContentRange(value.to_string()))?,
        )
    };
    let (start_s, end_s) = range_part
        .split_once('-')
        .ok_or_else(|| HttpError::InvalidContentRange(value.to_string()))?;
    let start = start_s
        .trim()
        .parse::<u64>()
        .map_err(|_| HttpError::InvalidContentRange(value.to_string()))?;
    let end = end_s
        .trim()
        .parse::<u64>()
        .map_err(|_| HttpError::InvalidContentRange(value.to_string()))?;
    if end < start {
        return Err(HttpError::InvalidContentRange(value.to_string()));
    }
    Ok(ContentRange { start, end, total })
}

fn unsatisfied_total(value: &str) -> Option<u64> {
    let rest = value
        .trim()
        .strip_prefix("bytes ")
        .or_else(|| value.trim().strip_prefix("BYTES "))?;
    let rest = rest.trim().strip_prefix("*/")?;
    rest.trim().parse::<u64>().ok()
}

pub fn header_string(headers: &HeaderMap, name: reqwest::header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn filename_from_disposition(value: &str) -> Option<String> {
    let mut plain: Option<String> = None;
    // Split on ';' but not inside quotes — good enough for real-world Content-Disposition headers.
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for ch in value.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                current.push(ch);
            }
            ';' if !in_quotes => {
                parts.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    for part in parts {
        let Some((key, val)) = part.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let val = val.trim();
        if key == "filename*" {
            let val = val.trim_matches('"');
            let decoded = match val.split_once("''") {
                Some((_charset, encoded)) => {
                    percent_decode_str(encoded).decode_utf8_lossy().to_string()
                }
                None => val.to_string(),
            };
            if !decoded.trim().is_empty() {
                return Some(decoded);
            }
        } else if key == "filename" && plain.is_none() {
            let val = val
                .trim_matches('"')
                .replace("\\\"", "\"")
                .replace("\\\\", "\\");
            if !val.trim().is_empty() {
                plain = Some(val);
            }
        }
    }
    plain
}

fn filename_from_url(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    let segments: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    let last = segments.last()?;
    let decoded = percent_decode_str(last).decode_utf8_lossy().to_string();
    if decoded.is_empty() {
        None
    } else {
        Some(decoded)
    }
}

/// Make a remote filename safe to use as a single Windows path component.
/// Returns None when nothing usable remains.
pub fn sanitize_filename(raw: &str) -> Option<String> {
    // Only ever keep the last path component.
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let mut cleaned: String = base
        .trim()
        .chars()
        .filter_map(|c| {
            if c.is_control() {
                None
            } else if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                Some('_')
            } else {
                Some(c)
            }
        })
        .collect();
    while cleaned.ends_with('.') || cleaned.ends_with(' ') {
        cleaned.pop();
    }
    while cleaned.starts_with(' ') {
        cleaned.remove(0);
    }
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return None;
    }
    if cleaned.len() > 180 {
        let keep = 180;
        let mut cut = keep;
        while !cleaned.is_char_boundary(cut) {
            cut -= 1;
        }
        cleaned.truncate(cut);
        while cleaned.ends_with('.') || cleaned.ends_with(' ') {
            cleaned.pop();
        }
        if cleaned.is_empty() {
            return None;
        }
    }
    let stem = cleaned
        .split('.')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    let reserved = matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if reserved {
        cleaned.insert(0, '_');
    }
    Some(cleaned)
}

pub fn resolve_filename(override_name: Option<&str>, suggested: &str) -> String {
    if let Some(name) = override_name {
        if let Some(clean) = sanitize_filename(name) {
            return clean;
        }
    }
    sanitize_filename(suggested)
        .or_else(|| sanitize_filename("download"))
        .unwrap_or_else(|| "download".to_string())
}

/// Pick a final filename in `dir` that does not collide with an existing file or Flit part file.
pub fn unique_filename(dir: &Path, filename: &str) -> String {
    let path = dir.join(filename);
    let part = dir.join(format!("{filename}.flit.part"));
    if !path.exists() && !part.exists() {
        return filename.to_string();
    }
    let (stem, ext) = split_extension(filename);
    for n in 1..10_000u32 {
        let candidate = if ext.is_empty() {
            format!("{stem} ({n})")
        } else {
            format!("{stem} ({n}).{ext}")
        };
        if !dir.join(&candidate).exists() && !dir.join(format!("{candidate}.flit.part")).exists() {
            return candidate;
        }
    }
    // Extremely unlikely fallback.
    format!("{stem} (new).{ext}")
}

fn split_extension(filename: &str) -> (&str, &str) {
    match filename.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => (stem, ext),
        _ => (filename, ""),
    }
}

fn build_request(
    client: &Client,
    url: &str,
    headers: &[(String, String)],
) -> reqwest::RequestBuilder {
    let mut rb = client.get(url);
    let mut has_user_agent = false;
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("user-agent") {
            has_user_agent = true;
        }
        rb = rb.header(name.as_str(), value.as_str());
    }
    if !has_user_agent {
        rb = rb.header(reqwest::header::USER_AGENT, "Flit/0.1");
    }
    rb = rb.header(reqwest::header::ACCEPT_ENCODING, "identity");
    rb
}

/// Probe a URL with a one-byte GET range. Transient failures are retried a few times.
pub async fn probe_url(
    client: &Client,
    url: &str,
    headers: &[(String, String)],
) -> Result<ProbeInfo, HttpError> {
    if Url::parse(url).is_err() {
        return Err(HttpError::InvalidUrl(url.to_string()));
    }
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        match probe_once(client, url, headers).await {
            Ok(info) => return Ok(info),
            Err(err) if err.is_transient() && attempt < PROBE_ATTEMPTS => {
                tokio::time::sleep(Duration::from_millis(150 * attempt as u64)).await;
            }
            Err(err) => return Err(err),
        }
    }
}

async fn probe_once(
    client: &Client,
    url: &str,
    headers: &[(String, String)],
) -> Result<ProbeInfo, HttpError> {
    let rb = build_request(client, url, headers).header(RANGE, "bytes=0-0");
    let resp = tokio::time::timeout(REQUEST_TIMEOUT, rb.send())
        .await
        .map_err(|_| HttpError::Network("request timed out".to_string()))?
        .map_err(|e| {
            if e.is_builder() {
                HttpError::InvalidUrl(e.to_string())
            } else {
                HttpError::Network(e.to_string())
            }
        })?;

    let status = resp.status();
    let final_url = resp.url().to_string();
    let header_map = resp.headers().clone();

    if status == StatusCode::RANGE_NOT_SATISFIABLE {
        if let Some(cr) = header_string(&header_map, CONTENT_RANGE) {
            if unsatisfied_total(&cr) == Some(0) {
                let filename = resolve_filename(
                    None,
                    &filename_from_url(&final_url).unwrap_or_else(|| "download".into()),
                );
                return Ok(ProbeInfo {
                    final_url,
                    filename,
                    total_size: Some(0),
                    resumable: false,
                    etag: header_string(&header_map, ETAG),
                    last_modified: header_string(&header_map, LAST_MODIFIED),
                    content_type: header_string(&header_map, CONTENT_TYPE),
                });
            }
        }
        return Err(HttpError::HttpStatus(status.as_u16()));
    }

    if !(status == StatusCode::OK || status == StatusCode::PARTIAL_CONTENT) {
        return Err(HttpError::HttpStatus(status.as_u16()));
    }

    let resumable;
    let total_size: Option<u64>;
    if status == StatusCode::PARTIAL_CONTENT {
        let cr_value = header_string(&header_map, CONTENT_RANGE)
            .ok_or_else(|| HttpError::InvalidContentRange("missing Content-Range on 206".into()))?;
        let cr = parse_content_range(&cr_value)?;
        resumable = cr.total.is_some();
        total_size = cr.total;
    } else {
        resumable = false;
        total_size = header_string(&header_map, CONTENT_LENGTH).and_then(|v| v.parse::<u64>().ok());
    }

    let disposition_name =
        header_string(&header_map, CONTENT_DISPOSITION).and_then(|v| filename_from_disposition(&v));
    let suggested = disposition_name
        .or_else(|| filename_from_url(&final_url))
        .unwrap_or_else(|| "download".to_string());
    let filename = resolve_filename(None, &suggested);

    // Drop the response without reading the body; this closes the probe connection.
    drop(resp);

    Ok(ProbeInfo {
        final_url,
        filename,
        total_size,
        resumable,
        etag: header_string(&header_map, ETAG),
        last_modified: header_string(&header_map, LAST_MODIFIED),
        content_type: header_string(&header_map, CONTENT_TYPE),
    })
}

/// Perform a GET request (without Range) for single-stream downloads or engine workers.
pub fn get_request(
    client: &Client,
    url: &str,
    headers: &[(String, String)],
) -> reqwest::RequestBuilder {
    build_request(client, url, headers)
}

pub fn transient_status(status: u16) -> bool {
    is_transient_status(status)
}

/// True if an error is worth retrying. Used by worker and probe loops.
pub async fn sleep_or_cancel(duration: Duration, cancel: &CancellationToken) -> bool {
    tokio::select! {
        _ = cancel.cancelled() => false,
        _ = tokio::time::sleep(duration) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_windows_names() {
        assert_eq!(
            sanitize_filename("normal file.txt").as_deref(),
            Some("normal file.txt")
        );
        assert_eq!(
            sanitize_filename("..\\..\\evil.exe").as_deref(),
            Some("evil.exe")
        );
        assert_eq!(sanitize_filename("a/b/c?.bin").as_deref(), Some("c_.bin"));
        assert_eq!(sanitize_filename("CON.txt").as_deref(), Some("_CON.txt"));
        assert_eq!(sanitize_filename("name...   ").as_deref(), Some("name"));
        assert_eq!(sanitize_filename(".."), None);
        assert_eq!(sanitize_filename("   "), None);
        assert_eq!(sanitize_filename("com1").as_deref(), Some("_com1"));
        assert_eq!(
            sanitize_filename("ok\u{0000}name").as_deref(),
            Some("okname")
        );
    }

    #[test]
    fn parses_content_range() {
        let cr = parse_content_range("bytes 0-99/1000").unwrap();
        assert_eq!(
            cr,
            ContentRange {
                start: 99 - 99,
                end: 99,
                total: Some(1000)
            }
        );
        assert!(parse_content_range("bytes 10-5/100").is_err());
        assert!(parse_content_range("items 0-1/2").is_err());
        assert_eq!(parse_content_range("bytes 0-0/*").unwrap().total, None);
    }

    #[test]
    fn parses_disposition() {
        assert_eq!(
            filename_from_disposition("attachment; filename=\"report final.pdf\"").as_deref(),
            Some("report final.pdf")
        );
        assert_eq!(
            filename_from_disposition("attachment; filename*=UTF-8''caf%C3%A9.txt").as_deref(),
            Some("café.txt")
        );
        assert_eq!(
            filename_from_disposition("inline; filename=plain.bin; size=4").as_deref(),
            Some("plain.bin")
        );
    }

    #[test]
    fn splits_extensions_for_unique_names() {
        assert_eq!(split_extension("movie.mkv"), ("movie", "mkv"));
        assert_eq!(split_extension("archive.tar.gz"), ("archive.tar", "gz"));
        assert_eq!(split_extension("README"), ("README", ""));
        assert_eq!(split_extension(".gitignore"), (".gitignore", ""));
    }
}
