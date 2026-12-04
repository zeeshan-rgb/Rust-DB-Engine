//! RustDB storage engine.
//!
//! Layers, bottom to top (see docs/phase2/STORAGE_ENGINE_DESIGN.md):
//! - [`crc32`]: checksum function
//! - [`Page`]: one 4096-byte page with a 24-byte header
//! - [`DatabaseHeader`]: the contents of page 0
//! - [`DiskManager`]: the database file, page I/O and the free-page list
//! - [`BufferPool`]: in-memory page cache on top of the disk manager

pub mod buffer;
pub mod bytes;
pub mod crc32;
pub mod disk;
pub mod header;
pub mod page;

#[cfg(test)]
mod crash_tests;
#[cfg(test)]
pub(crate) mod testutil;

pub use buffer::{BufferPool, BufferStats};
pub use disk::{DiskManager, StorageReport};
pub use header::DatabaseHeader;
pub use page::{Page, PageId, PageType};

/// Bytes available to callers in each page, after the page header.
pub const PAGE_CONTENT_SIZE: usize = rustdb_common::PAGE_SIZE - rustdb_common::PAGE_HEADER_SIZE;
