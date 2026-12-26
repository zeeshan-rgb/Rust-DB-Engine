//! RustDB records and catalog (Phase 3).
//!
//! Layers, bottom to top (see docs/phase3/RECORDS_AND_CATALOG_DESIGN.md):
//! - [`types`]: data types, values, columns, table schemas
//! - [`key`]: values as index keys whose byte order is the SQL order (Phase 5)
//! - [`row`]: a row <-> bytes
//! - [`slotted`]: rows inside one page
//! - [`heap`]: a table's rows across a chain of pages; row ids
//! - [`catalog`]: table and index definitions, stored on Metadata pages
//! - [`index`]: index upkeep, index scans and the format upgrade (Phase 5)
//! - [`stats`]: what `ANALYZE` counts, and its catalog records (Phase 8)
//! - [`users`]: users and what they may do (Phase 10)
//! - [`definitions`]: views, triggers and functions (Phase 13)
//! - [`words`]: words of a text, for full-text search (Phase 13)
//! - [`backup`]: copying a database while it is used (Phase 11)
//! - [`mod@restore`]: a backup brought forward with the history; copies (Phase 14)
//! - [`compact`], [`dump`]: a smaller file, and an SQL script (Phase 11)
//! - [`Database`]: one handle that ties it together (used by Phase 4)
//!
//! All page changes go through the `BufferPool`, inside its transactions: every
//! changing `Database` call is atomic and survives crashes once it returns (Phase 6).
//! Several users share a `Database` through `rustdb-transaction` (Phase 7), which
//! uses [`Database::read_committed`] and the statement marks of [`Database::atomic`].

pub mod backup;
pub mod catalog;
pub mod compact;
pub mod database;
pub mod definitions;
pub mod dump;
pub mod heap;
pub mod index;
pub mod key;
pub mod restore;
pub mod row;
pub mod slotted;
pub mod stats;
pub mod types;
pub mod users;
pub mod words;

#[cfg(test)]
pub(crate) mod testutil;

pub use backup::{copy_database, copy_file, send_copy, BackupReport};
pub use catalog::{
    catalog_record_size, primary_key_index_name, IndexInfo, TableInfo, MAX_CATALOG_RECORD_SIZE,
    MAX_INDEX_COLUMNS,
};
pub use compact::CompactReport;
pub use database::{
    Database, Facts, Pause, TableScan, TableStats, TablesReport, DEFAULT_CACHE_PAGES,
    MAX_KEPT_PAGES,
};
pub use definitions::{Definition, DefinitionKind, Definitions};
pub use dump::create_index_sql;
pub use heap::RowId;
pub use index::{IndexScan, UpgradeReport};
pub use key::{decode_key, encode_key, MAX_KEY_SIZE};
pub use restore::{restore, IncomingCopy, RestoreReport};
pub use rustdb_index::KeyBound;
pub use stats::{
    histogram_key, AnalyzeReport, ColumnStatistics, IndexStatistics, TableStatistics,
    HISTOGRAM_RANGES, MAX_BOUND_SIZE,
};
pub use types::{vector_text, Column, DataType, Row, TableId, TableSchema, Value, MAX_DIMENSION};
pub use users::{Rights, User, Users};
