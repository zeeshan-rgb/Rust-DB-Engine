//! RustDB storage engine.
//!
//! Layers, bottom to top (see docs/phase2/STORAGE_ENGINE_DESIGN.md):
//! - [`crc32`]: checksum function
//! - [`Page`]: one 4096-byte page with a 24-byte header
//! - [`DatabaseHeader`]: the contents of page 0
//! - [`fs`]: files as the engine sees them; [`MemFs`] simulates a disk for crash tests
//! - [`DiskManager`]: the database file and page I/O
//! - [`wal`]: the write-ahead log (Phase 6)
//! - [`BufferPool`]: page cache, transactions, recovery and checkpoints
//! - [`history`]: commits kept beyond the log, for restoring and copies (Phase 14)
//! - [`CopyFile`]: the file of a backup (Phase 11)

pub mod buffer;
pub mod bytes;
pub mod copy;
pub mod crc32;
pub mod disk;
pub mod fs;
pub mod header;
pub mod history;
pub mod page;
pub mod wal;

#[cfg(test)]
mod crash_tests;
#[cfg(test)]
pub(crate) mod testutil;

pub use buffer::{
    BufferPool, BufferStats, CopyInProgress, LogReport, View, CHECKPOINT_LOG_BYTES,
    DEFAULT_MAX_TRANSACTION_PAGES,
};
pub use copy::{header_of_follower, page_from, CopyFile};
pub use disk::{DiskManager, StorageReport};
pub use fs::{Crash, FileIo, FileSystem, MemFs, OpenMode, OsFs};
pub use header::{DatabaseHeader, FileKind};
pub use history::{Commit, History, HistoryOptions, HistoryReader};
pub use page::{Lsn, Page, PageId, PageType};
pub use wal::{wal_path, Wal};

/// Bytes available to callers in each page, after the page header.
pub const PAGE_CONTENT_SIZE: usize = rustdb_common::PAGE_SIZE - rustdb_common::PAGE_HEADER_SIZE;
