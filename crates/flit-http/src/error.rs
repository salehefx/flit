use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum HttpError {
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("network error: {0}")]
    Network(String),
    #[error("server returned HTTP {0}")]
    HttpStatus(u16),
    #[error("server returned an unexpected HTTP status {0}")]
    UnexpectedStatus(u16),
    #[error("invalid Content-Range header: {0}")]
    InvalidContentRange(String),
    #[error("server no longer honors byte ranges")]
    RangeUnsupported,
    #[error("remote file changed while downloading")]
    FileChanged,
    #[error("disk I/O error: {0}")]
    Io(String),
    #[error("not enough disk space")]
    DiskFull,
    #[error("resume state is no longer valid: {0}")]
    InvalidResume(String),
    #[error("destination already exists: {0}")]
    DestinationExists(String),
    #[error("invalid server response: {0}")]
    Protocol(String),
    #[error("request was cancelled")]
    Cancelled,
}

impl HttpError {
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Network(_) => true,
            Self::HttpStatus(code) => is_transient_status(*code),
            _ => false,
        }
    }
}

pub fn is_transient_status(code: u16) -> bool {
    matches!(code, 408 | 425 | 429 | 500..=599)
}

pub fn is_disk_full(err: &std::io::Error) -> bool {
    // ERROR_DISK_FULL (112) / ERROR_HANDLE_DISK_FULL (39) on Windows; ENOSPC (28) on Unix.
    matches!(err.raw_os_error(), Some(112) | Some(39) | Some(28))
        || err
            .to_string()
            .to_ascii_lowercase()
            .contains("not enough space")
}
