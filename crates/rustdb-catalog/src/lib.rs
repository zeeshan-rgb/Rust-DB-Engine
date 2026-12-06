//! RustDB records and catalog (Phase 3).
//!
//! Layers, bottom to top (see docs/phase3/RECORDS_AND_CATALOG_DESIGN.md):
//! - [`types`]: data types, values, columns, table schemas
//! - [`key`]: values as index keys whose byte order is the SQL order (Phase 5)
//! - [`row`]: a row <-> bytes
//! - [`slotted`]: rows inside one page
//! - [`heap`]: a table's rows across a chain of pages; row ids
//! - [`catalog`]: table definitions, stored on Metadata pages
//! - [`Database`]: one handle that ties it together (used by Phase 4)
//!
//! All page changes go through the Phase 2 `BufferPool`. Nothing here is crash-atomic
//! or transactional; that arrives with the WAL (Phase 6) and transactions (Phase 7).

pub mod catalog;
pub mod database;
pub mod heap;
pub mod key;
pub mod row;
pub mod slotted;
pub mod types;

#[cfg(test)]
pub(crate) mod testutil;

pub use catalog::{catalog_record_size, TableInfo, MAX_CATALOG_RECORD_SIZE};
pub use database::{Database, TableScan, TableStats, TablesReport, DEFAULT_CACHE_PAGES};
pub use heap::RowId;
pub use key::{decode_key, encode_key, MAX_KEY_SIZE};
pub use types::{Column, DataType, Row, TableId, TableSchema, Value};
