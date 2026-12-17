//! Segmented, resumable HTTP/HTTPS download engine for Flit.

pub mod engine;
pub mod error;
pub mod limiter;
pub mod probe;

pub use engine::{
    build_client, run_download, DownloadEvent, FolderResolver, HttpOutcome, HttpRequest,
    ProgressSnapshot, SegmentProgress,
};
pub use error::HttpError;
pub use limiter::RateLimiter;
pub use probe::{probe_url, resolve_filename, sanitize_filename, unique_filename};
