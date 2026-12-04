//! Minimal logging to stderr, switched on with the `RUSTDB_LOG` environment variable.
//!
//! Kept dependency-free for Phase 1. It can be swapped for the `tracing` crate later
//! without changing call sites much.

use std::sync::OnceLock;

fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(
        || matches!(std::env::var("RUSTDB_LOG").as_deref(), Ok(v) if v != "0" && !v.is_empty()),
    )
}

/// Writes one log line to stderr when logging is enabled.
pub fn write(level: &str, module: &str, message: std::fmt::Arguments<'_>) {
    if enabled() {
        eprintln!("[{level}] {module}: {message}");
    }
}

/// Logs a debug message: `rustdb_common::debug!("opened {}", path)`.
#[macro_export]
macro_rules! debug {
    ($($arg:tt)*) => { $crate::log::write("DEBUG", module_path!(), format_args!($($arg)*)) };
}

/// Logs a warning message.
#[macro_export]
macro_rules! warn {
    ($($arg:tt)*) => { $crate::log::write("WARN", module_path!(), format_args!($($arg)*)) };
}
