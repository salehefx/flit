//! Shared domain types for Flit.

pub mod categories;
pub mod fs_ops;
pub mod paths;
pub mod settings;
pub mod types;

pub use categories::*;
pub use fs_ops::*;
pub use settings::{Settings, ThemePreference};
pub use types::*;

/// Current unix time in seconds.
pub fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}
