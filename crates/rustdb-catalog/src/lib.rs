//! RustDB records and catalog (Phase 3).
//!
//! Layers, bottom to top (see docs/phase3/RECORDS_AND_CATALOG_DESIGN.md):
//! - [`types`]: data types, values, columns, table schemas
//! - [`row`]: a row <-> bytes
//! - [`slotted`]: rows inside one page
//! - [`heap`]: a table's rows across a chain of pages; row ids
//! - [`catalog`]: table definitions, stored on Metadata pages
//! - [`Database`]: one handle that ties it together (used by Phase 4)
//!
//! All page changes go through the Phase 2 `BufferPool`.

pub mod catalog;
pub mod database;
pub mod heap;
pub mod row;
pub mod slotted;
pub mod types;

#[cfg(test)]
pub(crate) mod testutil;

pub use catalog::TableInfo;
pub use database::{Database, TableScan, DEFAULT_CACHE_PAGES};
pub use heap::RowId;
pub use types::{Column, DataType, Row, TableId, TableSchema, Value};
