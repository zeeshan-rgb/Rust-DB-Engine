//! Shared building blocks used by every RustDB crate.

pub mod error;
pub mod json;
pub mod log;
pub mod stop;
pub mod time;

pub use error::{Error, Result};
pub use stop::{StopSignal, Watch};

/// Size of every database page in bytes (see docs/RUSTDB_STORAGE_FORMAT.md).
pub const PAGE_SIZE: usize = 4096;

/// Size of the header at the start of every page; page content starts after it.
pub const PAGE_HEADER_SIZE: usize = 24;

/// Version of the on-disk file format this build reads and writes.
/// Version 2 (Phase 5) adds index pages and index records in the catalog, version 3
/// (Phase 6) the write-ahead log, version 4 (Phase 8) statistics records in the catalog,
/// version 5 (Phase 10) users and rights in the catalog, version 6 (Phase 13) REAL, JSON
/// and VECTOR columns, full-text indexes, views, triggers and functions, version 7
/// (Phase 14) the history a file belongs to, and whether it is a copy or a backup.
pub const FORMAT_VERSION: u32 = 7;

/// Oldest file format `rustdb upgrade` converts to [`FORMAT_VERSION`]. Normal opening
/// refuses it with a hint to upgrade (docs/phase5/INDEX_DESIGN.md §8, decision D10).
pub const OLDEST_UPGRADABLE_VERSION: u32 = 1;

/// RustDB release version, taken from Cargo.toml.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
