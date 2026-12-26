//! The catalog: every table's definition, stored as records in a chain of Metadata
//! pages starting at the database header's `catalog_root`.
//!
//! Catalog record (all integers little-endian):
//!
//! | field          | type                                                    |
//! |----------------|---------------------------------------------------------|
//! | table id       | u32                                                     |
//! | first page     | u32                                                     |
//! | last page      | u32                                                     |
//! | reserved       | u32, zero                                               |
//! | table name     | u16 length + bytes                                      |
//! | column count   | u16                                                     |
//! | each column    | name (u16 length + bytes), type u8, flags u8; a VECTOR also its dimension u16 |
//!
//! Column flags: bit 0 NOT NULL, bit 1 PRIMARY KEY; other bits must be zero.
//! The fixed fields come first, so updating "last page" never changes the size.
//!
//! **Index records** (format version 2, docs/phase5/INDEX_DESIGN.md §7) share the
//! chain. A table record starts with its table id, which is never 0; an index record
//! starts with the marker `u32 0`:
//!
//! | field          | type                                                    |
//! |----------------|---------------------------------------------------------|
//! | marker         | u32, 0                                                  |
//! | index id       | u32, never 0; same counter as table ids                 |
//! | table id       | u32                                                     |
//! | root page      | u32                                                     |
//! | flags          | u8: bit 0 UNIQUE, bit 1 PRIMARY KEY index, bit 2 FULLTEXT |
//! | index name     | u16 length + bytes                                      |
//! | column count   | u8, 1 to 16                                             |
//! | columns        | u8 each: the column's position in the table             |
//!
//! The fixed fields come first, so changing the root (REINDEX) never changes the size.
//!
//! **Statistics records** (format version 4, Phase 8) start with the marker
//! `u32::MAX`, which is never a table id; see [`crate::stats`]. **Security records**
//! (format version 5, Phase 10) start with `u32::MAX - 1`; see [`crate::users`]. **Definitions** of
//! views, triggers and functions (format version 6, Phase 13) start with `u32::MAX - 2`;
//! see [`crate::definitions`].
//!
//! **Size limit.** A catalog record is one slotted-page record, so it can be at most
//! [`MAX_CATALOG_RECORD_SIZE`] (4048) bytes. Its exact size is
//! [`catalog_record_size`]: 20 + table name + 4 + name per column (6 for a VECTOR). The largest
//! definition the other limits allow (63-byte names, 255 columns) would be 17,168
//! bytes, so this limit is the one that binds for wide tables: for example 255
//! columns fit when every name is at most 11 bytes, and 59 columns always fit. It is
//! checked before anything is allocated or written.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use rustdb_common::{Error, Result};
use rustdb_storage::{BufferPool, PageId};

use crate::definitions::{Definitions, DEFINITION_MARKER};
use crate::heap::{Chain, Cursor, RowId};
use crate::slotted::MAX_RECORD_SIZE;
use crate::stats::{self, TableStatistics, STATISTICS_MARKER};
use crate::types::{
    check_new_column, check_new_table, normalize_name, Column, DataType, TableId, TableSchema,
};
use crate::users::{Users, SECURITY_MARKER};

/// Indexes, and their catalog records, exist from file format 2 on.
pub(crate) const FIRST_FORMAT_WITH_INDEXES: u32 = 2;
/// Statistics records exist from file format 4 on.
const FIRST_FORMAT_WITH_STATISTICS: u32 = 4;
/// Users and rights exist from file format 5 on.
const FIRST_FORMAT_WITH_USERS: u32 = 5;
/// REAL, JSON, VECTOR, full-text indexes, views, triggers and functions exist from file
/// format 6 on.
const FIRST_FORMAT_WITH_DEFINITIONS: u32 = 6;
/// Ids above this are markers of other records.
const MAX_ID: u32 = DEFINITION_MARKER - 1;

const VECTOR_CODE: u8 = 6;
const FLAG_NOT_NULL: u8 = 1;
const FLAG_PRIMARY_KEY: u8 = 2;

const INDEX_MARKER: u32 = 0;
const INDEX_FLAG_UNIQUE: u8 = 1;
const INDEX_FLAG_PRIMARY: u8 = 2;
const INDEX_FLAG_FULLTEXT: u8 = 4;

/// Most columns in one index.
pub const MAX_INDEX_COLUMNS: usize = 16;

/// The name of a table's PRIMARY KEY index.
pub fn primary_key_index_name(table: &str) -> String {
    format!("{table}_pkey")
}

/// Largest catalog record: one record on an empty slotted page.
pub const MAX_CATALOG_RECORD_SIZE: usize = MAX_RECORD_SIZE;

/// Exact size in bytes of the catalog record for a table definition.
pub fn catalog_record_size(table_name: &str, columns: &[Column]) -> usize {
    let dimension = |c: &Column| match c.data_type {
        DataType::Vector(_) => 2,
        _ => 0,
    };
    let columns: usize = columns
        .iter()
        .map(|c| 2 + c.name.len() + 2 + dimension(c))
        .sum();
    16 + 2 + table_name.len() + 2 + columns
}

fn check_catalog_size(table_name: &str, columns: &[Column]) -> Result<()> {
    let size = catalog_record_size(table_name, columns);
    if size > MAX_CATALOG_RECORD_SIZE {
        return Err(Error::InvalidInput(format!(
            "the definition of table {table_name} is {size} bytes, which is too large: \
             a table definition can be at most {MAX_CATALOG_RECORD_SIZE} bytes \
             (use fewer columns or shorter names)"
        )));
    }
    Ok(())
}

/// A table's definition and where its rows are stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableInfo {
    pub schema: TableSchema,
    pub first_page: PageId,
    pub last_page: PageId,
    /// Where this table's catalog record is stored.
    pub(crate) catalog_rid: RowId,
}

/// An index's definition and where its tree is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexInfo {
    /// Owner id written in each page of the tree.
    pub id: u32,
    pub name: String,
    pub table: TableId,
    /// Root page of the B+Tree; it never moves while the tree lives (REINDEX builds a
    /// new tree with a new root).
    pub root: PageId,
    pub unique: bool,
    /// The index of the table's PRIMARY KEY, created and dropped with the table.
    pub primary: bool,
    /// Has an entry for each word of a TEXT column, instead of one for each row.
    pub fulltext: bool,
    /// Positions of the indexed columns in the table, in index order.
    pub columns: Vec<usize>,
    pub(crate) catalog_rid: RowId,
}

/// All table definitions, kept in memory and written through to the catalog pages.
#[derive(Debug, Default, Clone)]
pub struct Catalog {
    tables: BTreeMap<String, TableInfo>,
    indexes: BTreeMap<String, IndexInfo>,
    /// What the last ANALYZE of each table found. Shared, because the catalog is
    /// copied at the start of every statement.
    statistics: BTreeMap<TableId, Arc<TableStatistics>>,
    /// Where each statistics record is stored.
    statistics_records: BTreeMap<stats::RecordKey, RowId>,
    pub(crate) users: Arc<Users>,
    pub(crate) definitions: Arc<Definitions>,
    /// Last page of the catalog chain (`None` until the first record is written).
    pub(crate) last_page: Option<PageId>,
    next_id: TableId,
}

impl Catalog {
    /// Reads the whole catalog.
    pub fn load(pool: &mut BufferPool) -> Result<Catalog> {
        let mut catalog = Catalog {
            tables: BTreeMap::new(),
            indexes: BTreeMap::new(),
            statistics: BTreeMap::new(),
            statistics_records: BTreeMap::new(),
            users: Arc::default(),
            definitions: Arc::default(),
            last_page: None,
            next_id: 1,
        };
        let Some(root) = pool.header().catalog_root else {
            return Ok(catalog);
        };
        let mut ids = HashSet::new();
        let mut found_statistics = Vec::new();
        let mut cursor = Cursor::new(Chain::CATALOG, root);
        while let Some((rid, bytes)) = cursor.next(pool)? {
            if bytes.len() >= 4 && bytes[..4] == INDEX_MARKER.to_le_bytes() {
                if pool.header().format_version < FIRST_FORMAT_WITH_INDEXES {
                    return Err(Error::Corrupt(format!(
                        "catalog record {rid} is an index, but the file uses format {}, \
                         which has no indexes",
                        pool.header().format_version
                    )));
                }
                let index = decode_index(&bytes, rid)?;
                if index.fulltext && pool.header().format_version < FIRST_FORMAT_WITH_DEFINITIONS {
                    return Err(Error::Corrupt(format!(
                        "catalog record {rid} is a full-text index, but the file uses format \
                         {}, which has none",
                        pool.header().format_version
                    )));
                }
                if !ids.insert(index.id) || catalog.indexes.contains_key(&index.name) {
                    return Err(Error::Corrupt(format!(
                        "catalog has two entries for index {} (id {})",
                        index.name, index.id
                    )));
                }
                catalog.next_id =
                    catalog.next_id.max(index.id.checked_add(1).ok_or_else(|| {
                        Error::Corrupt("catalog contains the largest possible id".into())
                    })?);
                catalog.indexes.insert(index.name.clone(), index);
                continue;
            }
            if bytes.len() >= 4 && bytes[..4] == STATISTICS_MARKER.to_le_bytes() {
                if pool.header().format_version < FIRST_FORMAT_WITH_STATISTICS {
                    return Err(Error::Corrupt(format!(
                        "catalog record {rid} is a statistics record, but the file uses \
                         format {}, which has none",
                        pool.header().format_version
                    )));
                }
                let (key, record) = stats::decode(&bytes)?;
                if catalog.statistics_records.insert(key, rid).is_some() {
                    return Err(Error::Corrupt(format!(
                        "catalog record {rid} repeats a statistics record"
                    )));
                }
                found_statistics.push((key, record));
                continue;
            }
            if bytes.len() >= 4 && bytes[..4] == SECURITY_MARKER.to_le_bytes() {
                if pool.header().format_version < FIRST_FORMAT_WITH_USERS {
                    return Err(Error::Corrupt(format!(
                        "catalog record {rid} is a security record, but the file uses \
                         format {}, which has none",
                        pool.header().format_version
                    )));
                }
                if let Some(id) = catalog.users_mut().load(&bytes, rid)? {
                    if !ids.insert(id) {
                        return Err(Error::Corrupt(format!("two things have the id {id}")));
                    }
                    catalog.next_id = catalog.next_id.max(id.saturating_add(1));
                }
                continue;
            }
            if bytes.len() >= 4 && bytes[..4] == DEFINITION_MARKER.to_le_bytes() {
                if pool.header().format_version < FIRST_FORMAT_WITH_DEFINITIONS {
                    return Err(Error::Corrupt(format!(
                        "catalog record {rid} defines a view, trigger or function, but the \
                         file uses format {}, which has none",
                        pool.header().format_version
                    )));
                }
                let id = catalog.definitions_mut().load(&bytes, rid)?;
                if !ids.insert(id) {
                    return Err(Error::Corrupt(format!("two things have the id {id}")));
                }
                catalog.next_id = catalog.next_id.max(id.saturating_add(1));
                continue;
            }
            let info = decode_table(&bytes, rid)?;
            let is_old = |t| matches!(t, DataType::Integer | DataType::Text | DataType::Boolean);
            if pool.header().format_version < FIRST_FORMAT_WITH_DEFINITIONS
                && !info.schema.columns.iter().all(|c| is_old(c.data_type))
            {
                return Err(Error::Corrupt(format!(
                    "table {} has a column of a type that format {} does not have",
                    info.schema.name,
                    pool.header().format_version
                )));
            }
            let id = info.schema.id;
            if !ids.insert(id) || catalog.tables.contains_key(&info.schema.name) {
                return Err(Error::Corrupt(format!(
                    "catalog has two entries for table {} (id {id})",
                    info.schema.name
                )));
            }
            for page in [info.first_page, info.last_page] {
                if page.0 == 0 || page.0 >= pool.page_count() {
                    return Err(Error::Corrupt(format!(
                        "catalog entry for {} points to page {page}, outside the file",
                        info.schema.name
                    )));
                }
            }
            // Cheap check (two page reads) so inserts never go after a page that is
            // not really the end of the chain; Database::check_tables walks it all.
            Chain::table(id)
                .check_ends(pool, info.first_page, info.last_page)
                .map_err(|e| Error::Corrupt(format!("table {}: {e}", info.schema.name)))?;
            catalog.next_id = catalog.next_id.max(id.checked_add(1).ok_or_else(|| {
                Error::Corrupt("catalog contains the largest possible table id".into())
            })?);
            catalog.tables.insert(info.schema.name.clone(), info);
        }
        catalog.last_page = Chain::CATALOG.pages(pool, root)?.last().copied();
        catalog.check_indexes(pool.page_count())?;
        catalog.load_statistics(found_statistics)?;
        let is_table = |id| catalog.tables.values().any(|t| t.schema.id == id);
        catalog
            .definitions
            .check(is_table, |name| catalog.tables.contains_key(name))?;
        let views = &catalog.definitions;
        catalog
            .users
            .check(|id| is_table(id) || views.is_view(id))?;
        Ok(catalog)
    }

    /// Puts the statistics records together, table by table, checking them.
    fn load_statistics(&mut self, records: Vec<(stats::RecordKey, stats::Record)>) -> Result<()> {
        let mut by_table: BTreeMap<TableId, Vec<_>> = BTreeMap::new();
        for (key, record) in records {
            let table = match &record {
                stats::Record::Index(_) => {
                    let index = self.indexes.values().find(|i| i.id == key.1);
                    index.map(|i| i.table).ok_or_else(|| {
                        Error::Corrupt(format!(
                            "statistics of index {}, which does not exist",
                            key.1
                        ))
                    })?
                }
                _ => key.1,
            };
            by_table.entry(table).or_default().push((key, record));
        }
        for (table, records) in by_table {
            let info = self
                .tables
                .values()
                .find(|t| t.schema.id == table)
                .ok_or_else(|| {
                    Error::Corrupt(format!("statistics of table {table}, which does not exist"))
                })?;
            let indexes: Vec<(u32, usize)> = self
                .table_indexes(table)
                .iter()
                .map(|i| (i.id, i.columns.len()))
                .collect();
            let statistics = stats::assemble(&info.schema.column_types(), &indexes, records)
                .map_err(|e| Error::Corrupt(format!("table {}: {e}", info.schema.name)))?;
            self.statistics.insert(table, Arc::new(statistics));
        }
        Ok(())
    }

    /// What the last ANALYZE of the table found, if there was one.
    pub fn statistics(&self, table: TableId) -> Option<Arc<TableStatistics>> {
        self.statistics.get(&table).cloned()
    }

    /// Stores the statistics of a table, replacing older ones.
    pub(crate) fn set_statistics(
        &mut self,
        pool: &mut BufferPool,
        info: &TableInfo,
        statistics: TableStatistics,
    ) -> Result<()> {
        let mut last = self
            .last_page
            .ok_or_else(|| Error::Corrupt("catalog has no pages".into()))?;
        let table = info.schema.id;
        for (key, bytes) in stats::encode(table, &statistics, &info.schema.column_types()) {
            let (rid, new_last) = match self.statistics_records.get(&key) {
                // Same size as before, so this is always an in-place update.
                Some(&rid) => Chain::CATALOG
                    .update(pool, last, rid, &bytes)?
                    .ok_or_else(|| {
                        Error::Corrupt(format!(
                            "a statistics record of table {} is missing",
                            info.schema.name
                        ))
                    })?,
                None => Chain::CATALOG.insert(pool, last, &bytes)?,
            };
            last = new_last;
            self.last_page = Some(last);
            self.statistics_records.insert(key, rid);
        }
        self.statistics.insert(table, Arc::new(statistics));
        Ok(())
    }

    /// Deletes the statistics records whose key `matches`.
    fn remove_statistics(
        &mut self,
        pool: &mut BufferPool,
        matches: impl Fn(&stats::RecordKey) -> bool,
    ) -> Result<()> {
        let keys: Vec<_> = self
            .statistics_records
            .keys()
            .filter(|k| matches(k))
            .copied()
            .collect();
        for key in keys {
            let rid = self.statistics_records.remove(&key).expect("just listed");
            if !Chain::CATALOG.delete(pool, rid)? {
                return Err(Error::Corrupt(format!(
                    "statistics record {rid} is missing"
                )));
            }
        }
        Ok(())
    }

    /// Checks every index definition against the tables (after all records are read,
    /// because records can be in any order).
    fn check_indexes(&self, page_count: u32) -> Result<()> {
        for index in self.indexes.values() {
            let bad = |why: String| Error::Corrupt(format!("index {}: {why}", index.name));
            let table = self
                .tables
                .values()
                .find(|t| t.schema.id == index.table)
                .ok_or_else(|| bad(format!("its table (id {}) does not exist", index.table)))?;
            let columns = &table.schema.columns;
            if let Some(&c) = index.columns.iter().find(|&&c| c >= columns.len()) {
                return Err(bad(format!(
                    "column position {c}, but table {} has {} columns",
                    table.schema.name,
                    columns.len()
                )));
            }
            let distinct: HashSet<usize> = index.columns.iter().copied().collect();
            if distinct.len() != index.columns.len() {
                return Err(bad("a column is listed twice".into()));
            }
            if index.root.0 == 0 || index.root.0 >= page_count {
                return Err(bad(format!("root page {} is outside the file", index.root)));
            }
            let types = index.columns.iter().map(|&c| columns[c].data_type);
            if types.clone().any(|t| !t.is_comparable()) {
                return Err(bad("it has a column whose type has no order".into()));
            }
            if index.fulltext
                && (index.unique || index.primary || types.collect::<Vec<_>>() != [DataType::Text])
            {
                return Err(bad("a full-text index is on one TEXT column".into()));
            }
            if index.primary {
                let pk = table.schema.primary_key();
                if !index.unique || pk.is_none() || index.columns != [pk.unwrap_or(0)] {
                    return Err(bad(format!(
                        "it is marked as the PRIMARY KEY index of {}, but does not match its key",
                        table.schema.name
                    )));
                }
                if index.name != primary_key_index_name(&table.schema.name) {
                    return Err(bad("a PRIMARY KEY index has the wrong name".into()));
                }
                let others = self
                    .indexes
                    .values()
                    .filter(|i| i.primary && i.table == index.table)
                    .count();
                if others != 1 {
                    return Err(bad(format!(
                        "table {} has {others} PRIMARY KEY indexes",
                        table.schema.name
                    )));
                }
            } else if normalize_name(&index.name, "index").ok().as_deref() != Some(&index.name) {
                return Err(bad("the name is not in normalized form".into()));
            }
        }
        Ok(())
    }

    /// A table by name (case-insensitive).
    pub fn get(&self, name: &str) -> Result<&TableInfo> {
        self.tables
            .get(&name.to_ascii_lowercase())
            .ok_or_else(|| Error::InvalidInput(format!("no table named {name}")))
    }

    /// All tables, sorted by name.
    pub fn tables(&self) -> impl Iterator<Item = &TableInfo> {
        self.tables.values()
    }

    /// An index by name (case-insensitive).
    pub fn index(&self, name: &str) -> Result<&IndexInfo> {
        self.indexes
            .get(&name.to_ascii_lowercase())
            .ok_or_else(|| Error::InvalidInput(format!("no index named {name}")))
    }

    /// All indexes, sorted by name.
    pub fn indexes(&self) -> impl Iterator<Item = &IndexInfo> {
        self.indexes.values()
    }

    /// The indexes of one table, sorted by name.
    pub fn table_indexes(&self, table: TableId) -> Vec<IndexInfo> {
        self.indexes
            .values()
            .filter(|i| i.table == table)
            .cloned()
            .collect()
    }

    /// A new id for an index, never given before in this session. The tree's pages
    /// are written with it before the index record exists.
    pub(crate) fn take_id(&mut self) -> Result<u32> {
        let id = self.next_id;
        if id > MAX_ID {
            return Err(Error::InvalidInput("no ids left".into()));
        }
        self.next_id = id + 1;
        Ok(id)
    }

    /// The last page of the catalog, which is made now if there is none yet.
    pub(crate) fn last_page_or_new(&mut self, pool: &mut BufferPool) -> Result<PageId> {
        if let Some(page) = self.last_page {
            return Ok(page);
        }
        let root = Chain::CATALOG.create_page(pool)?;
        pool.set_catalog_root(Some(root))?;
        self.last_page = Some(root);
        Ok(root)
    }

    /// Writes the record of a new index whose tree already exists. The caller has
    /// checked the name, the table and the columns.
    pub(crate) fn add_index(&mut self, pool: &mut BufferPool, mut index: IndexInfo) -> Result<()> {
        if self.indexes.contains_key(&index.name) {
            return Err(Error::InvalidInput(format!(
                "index {} already exists",
                index.name
            )));
        }
        let catalog_last = match self.last_page {
            Some(page) => page,
            None => return Err(Error::Corrupt("catalog has no pages".into())),
        };
        let (rid, last) = Chain::CATALOG.insert(pool, catalog_last, &encode_index(&index))?;
        self.last_page = Some(last);
        index.catalog_rid = rid;
        self.indexes.insert(index.name.clone(), index);
        Ok(())
    }

    /// Deletes an index's record. The caller frees the tree.
    pub(crate) fn remove_index(&mut self, pool: &mut BufferPool, name: &str) -> Result<IndexInfo> {
        let index = self.index(name)?.clone();
        if !Chain::CATALOG.delete(pool, index.catalog_rid)? {
            return Err(Error::Corrupt(format!(
                "catalog record of index {} is missing",
                index.name
            )));
        }
        self.indexes.remove(&index.name);
        let key = stats::index_key(index.id);
        self.remove_statistics(pool, |k| *k == key)?;
        if let Some(statistics) = self.statistics.get_mut(&index.table) {
            Arc::make_mut(statistics).indexes.remove(&index.id);
        }
        Ok(index)
    }

    /// Tests only: rewrites an index's catalog record after `change` (which may make
    /// it invalid), without checking it. The in-memory copy keeps the old definition.
    #[cfg(test)]
    pub(crate) fn rewrite_index_record(
        &mut self,
        pool: &mut BufferPool,
        name: &str,
        change: impl FnOnce(&mut IndexInfo),
    ) -> Result<()> {
        let mut index = self.index(name)?.clone();
        change(&mut index);
        let last = self.last_page.expect("catalog pages");
        let (rid, last) = Chain::CATALOG
            .update(pool, last, index.catalog_rid, &encode_index(&index))?
            .expect("record exists");
        self.last_page = Some(last);
        if let Some(i) = self.indexes.get_mut(name) {
            i.catalog_rid = rid;
        }
        Ok(())
    }

    /// Points an index at a new tree (REINDEX). The caller frees the old tree.
    pub(crate) fn set_index_root(
        &mut self,
        pool: &mut BufferPool,
        name: &str,
        root: PageId,
    ) -> Result<()> {
        let catalog_last = self
            .last_page
            .ok_or_else(|| Error::Corrupt("catalog has no pages".into()))?;
        let index = self
            .indexes
            .get_mut(name)
            .ok_or_else(|| Error::InvalidInput(format!("no index named {name}")))?;
        index.root = root;
        // Same size as before, so this is always an in-place update.
        let (rid, new_catalog_last) = Chain::CATALOG
            .update(pool, catalog_last, index.catalog_rid, &encode_index(index))?
            .ok_or_else(|| Error::Corrupt(format!("catalog record of index {name} is missing")))?;
        index.catalog_rid = rid;
        self.last_page = Some(new_catalog_last);
        Ok(())
    }

    pub fn create_table(
        &mut self,
        pool: &mut BufferPool,
        name: &str,
        columns: Vec<Column>,
    ) -> Result<TableId> {
        let (name, columns) = check_new_table(name, columns)?;
        if self.tables.contains_key(&name) {
            return Err(Error::InvalidInput(format!("table {name} already exists")));
        }
        self.definitions.check_no_view(&name)?;
        let id = self.take_id()?;
        let mut info = TableInfo {
            schema: TableSchema { id, name, columns },
            first_page: PageId(1),
            last_page: PageId(1),
            catalog_rid: RowId {
                page: PageId(0),
                slot: 0,
                generation: 0,
            },
        };
        // Check the size before allocating anything (page numbers do not change it).
        check_catalog_size(&info.schema.name, &info.schema.columns)?;
        debug_assert_eq!(
            encode_table(&info).len(),
            catalog_record_size(&info.schema.name, &info.schema.columns)
        );

        // Order: catalog page if needed, the table's first page, then the catalog
        // record. Since Phase 6 the order does not matter for crashes: all of it is
        // one transaction, committed or lost together.
        let catalog_last = self.last_page_or_new(pool)?;
        info.first_page = Chain::table(id).create_page(pool)?;
        info.last_page = info.first_page;
        let (rid, last) = Chain::CATALOG.insert(pool, catalog_last, &encode_table(&info))?;
        self.last_page = Some(last);
        info.catalog_rid = rid;
        self.tables.insert(info.schema.name.clone(), info);
        Ok(id)
    }

    /// Removes a table and frees all its pages.
    pub fn drop_table(&mut self, pool: &mut BufferPool, name: &str) -> Result<()> {
        let info = self.get(name)?.clone();
        // Remove the catalog record first, then free the pages (one transaction since
        // Phase 6; see create_table).
        if !Chain::CATALOG.delete(pool, info.catalog_rid)? {
            return Err(Error::Corrupt(format!(
                "catalog record of table {} is missing",
                info.schema.name
            )));
        }
        self.tables.remove(&info.schema.name);
        self.remove_statistics(pool, |k| stats::is_of_table(k, info.schema.id))?;
        self.statistics.remove(&info.schema.id);
        self.users_mut()
            .remove_rights(pool, |_, table| table == info.schema.id)?;
        self.remove_triggers_of(pool, info.schema.id)?;
        Chain::table(info.schema.id).free_all(pool, info.first_page)
    }

    /// Adds a nullable column at the end of a table (rules: `types::check_new_column`).
    /// Existing rows are not rewritten; they read the new column as NULL.
    pub fn add_column(&mut self, pool: &mut BufferPool, table: &str, column: Column) -> Result<()> {
        let info = self.get(table)?;
        let column = check_new_column(&info.schema, column)?;
        let mut changed = info.clone();
        changed.schema.columns.push(column);
        check_catalog_size(&changed.schema.name, &changed.schema.columns)?;
        let catalog_last = self
            .last_page
            .ok_or_else(|| Error::Corrupt("catalog has no pages".into()))?;
        // The record grows, so it may move to another catalog page (new row id).
        let (rid, new_catalog_last) = Chain::CATALOG
            .update(
                pool,
                catalog_last,
                info.catalog_rid,
                &encode_table(&changed),
            )?
            .ok_or_else(|| {
                Error::Corrupt(format!(
                    "catalog record of table {} is missing",
                    changed.schema.name
                ))
            })?;
        changed.catalog_rid = rid;
        self.last_page = Some(new_catalog_last);
        if let Some(statistics) = self.statistics.get_mut(&changed.schema.id) {
            Arc::make_mut(statistics).columns.push(None);
        }
        self.tables.insert(changed.schema.name.clone(), changed);
        Ok(())
    }

    /// Records a table's new last page (after an insert added a page).
    pub(crate) fn set_last_page(
        &mut self,
        pool: &mut BufferPool,
        name: &str,
        last: PageId,
    ) -> Result<()> {
        let catalog_last = self
            .last_page
            .ok_or_else(|| Error::Corrupt("catalog has no pages".into()))?;
        let info = self
            .tables
            .get_mut(name)
            .ok_or_else(|| Error::InvalidInput(format!("no table named {name}")))?;
        info.last_page = last;
        // Same size as before, so this is always an in-place update.
        let (rid, new_catalog_last) = Chain::CATALOG
            .update(pool, catalog_last, info.catalog_rid, &encode_table(info))?
            .ok_or_else(|| Error::Corrupt(format!("catalog record of table {name} is missing")))?;
        info.catalog_rid = rid;
        self.last_page = Some(new_catalog_last);
        Ok(())
    }
}

fn encode_table(info: &TableInfo) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&info.schema.id.to_le_bytes());
    out.extend_from_slice(&info.first_page.0.to_le_bytes());
    out.extend_from_slice(&info.last_page.0.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    put_name(&mut out, &info.schema.name);
    out.extend_from_slice(&(info.schema.columns.len() as u16).to_le_bytes());
    for column in &info.schema.columns {
        put_name(&mut out, &column.name);
        out.push(column.data_type.code());
        let mut flags = 0;
        if column.not_null {
            flags |= FLAG_NOT_NULL;
        }
        if column.primary_key {
            flags |= FLAG_PRIMARY_KEY;
        }
        out.push(flags);
        if let DataType::Vector(n) = column.data_type {
            out.extend_from_slice(&n.to_le_bytes());
        }
    }
    out
}

fn encode_index(index: &IndexInfo) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&INDEX_MARKER.to_le_bytes());
    out.extend_from_slice(&index.id.to_le_bytes());
    out.extend_from_slice(&index.table.to_le_bytes());
    out.extend_from_slice(&index.root.0.to_le_bytes());
    let mut flags = 0;
    if index.unique {
        flags |= INDEX_FLAG_UNIQUE;
    }
    if index.primary {
        flags |= INDEX_FLAG_PRIMARY;
    }
    if index.fulltext {
        flags |= INDEX_FLAG_FULLTEXT;
    }
    out.push(flags);
    put_name(&mut out, &index.name);
    out.push(index.columns.len() as u8);
    out.extend(index.columns.iter().map(|&c| c as u8));
    out
}

fn decode_index(bytes: &[u8], rid: RowId) -> Result<IndexInfo> {
    let bad = |msg: &str| Error::Corrupt(format!("catalog record {rid} (an index): {msg}"));
    let mut r = Reader { buf: bytes, pos: 0 };
    let short = || bad("too short");
    r.u32().ok_or_else(short)?; // the marker, already checked
    let id = r.u32().ok_or_else(short)?;
    let table = r.u32().ok_or_else(short)?;
    let root = r.u32().ok_or_else(short)?;
    let flags = r.u8().ok_or_else(short)?;
    if flags & !(INDEX_FLAG_UNIQUE | INDEX_FLAG_PRIMARY | INDEX_FLAG_FULLTEXT) != 0 {
        return Err(bad("unknown index flags"));
    }
    let name = r.name().ok_or_else(|| bad("bad index name"))?;
    let count = r.u8().ok_or_else(short)? as usize;
    let columns: Vec<usize> = r
        .take(count)
        .ok_or_else(short)?
        .iter()
        .map(|&c| c as usize)
        .collect();
    if r.pos != bytes.len() {
        return Err(bad("unexpected bytes at the end"));
    }
    if id == 0 || table == 0 {
        return Err(bad("index id and table id cannot be 0"));
    }
    if count == 0 || count > MAX_INDEX_COLUMNS {
        return Err(bad(&format!(
            "{count} columns; an index has 1 to {MAX_INDEX_COLUMNS}"
        )));
    }
    Ok(IndexInfo {
        id,
        name,
        table,
        root: PageId(root),
        unique: flags & INDEX_FLAG_UNIQUE != 0,
        primary: flags & INDEX_FLAG_PRIMARY != 0,
        fulltext: flags & INDEX_FLAG_FULLTEXT != 0,
        columns,
        catalog_rid: rid,
    })
}

pub(crate) fn put_name(out: &mut Vec<u8>, name: &str) {
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(name.as_bytes());
}

fn decode_table(bytes: &[u8], rid: RowId) -> Result<TableInfo> {
    let bad = |msg: &str| Error::Corrupt(format!("catalog record {rid}: {msg}"));
    let mut r = Reader { buf: bytes, pos: 0 };
    let id = r.u32().ok_or_else(|| bad("too short"))?;
    let first = r.u32().ok_or_else(|| bad("too short"))?;
    let last = r.u32().ok_or_else(|| bad("too short"))?;
    if r.u32().ok_or_else(|| bad("too short"))? != 0 {
        return Err(bad("reserved field is not zero"));
    }
    let name = r.name().ok_or_else(|| bad("bad table name"))?;
    let count = r.u16().ok_or_else(|| bad("too short"))? as usize;
    let mut columns = Vec::with_capacity(count);
    for _ in 0..count {
        let col_name = r.name().ok_or_else(|| bad("bad column name"))?;
        let code = r.u8().ok_or_else(|| bad("too short"))?;
        let flags = r.u8().ok_or_else(|| bad("too short"))?;
        let data_type = match code {
            VECTOR_CODE => DataType::Vector(r.u16().ok_or_else(|| bad("too short"))?),
            _ => DataType::from_code(code).ok_or_else(|| bad("unknown column type"))?,
        };
        if flags & !(FLAG_NOT_NULL | FLAG_PRIMARY_KEY) != 0 {
            return Err(bad("unknown column flags"));
        }
        let primary_key = flags & FLAG_PRIMARY_KEY != 0;
        let not_null = flags & FLAG_NOT_NULL != 0;
        if primary_key && !not_null {
            return Err(bad("PRIMARY KEY column is not NOT NULL"));
        }
        columns.push(Column {
            name: col_name,
            data_type,
            not_null,
            primary_key,
        });
    }
    if r.pos != bytes.len() {
        return Err(bad("unexpected bytes at the end"));
    }
    if id == 0 {
        return Err(bad("table id 0 is reserved for the catalog"));
    }
    // The stored definition must pass the same checks as a new one, unchanged.
    let (checked_name, checked_columns) =
        check_new_table(&name, columns.clone()).map_err(|e| bad(&e.to_string()))?;
    if checked_name != name || checked_columns != columns {
        return Err(bad("names are not in normalized form"));
    }
    Ok(TableInfo {
        schema: TableSchema { id, name, columns },
        first_page: PageId(first),
        last_page: PageId(last),
        catalog_rid: rid,
    })
}

pub(crate) struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl Reader<'_> {
    pub(crate) fn new(buf: &[u8]) -> Reader<'_> {
        Reader { buf, pos: 0 }
    }

    pub(crate) fn at_end(&self) -> bool {
        self.pos == self.buf.len()
    }

    fn take(&mut self, n: usize) -> Option<&[u8]> {
        let end = self.pos.checked_add(n).filter(|&e| e <= self.buf.len())?;
        let out = &self.buf[self.pos..end];
        self.pos = end;
        Some(out)
    }

    pub(crate) fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|b| u16::from_le_bytes([b[0], b[1]]))
    }

    pub(crate) fn u32(&mut self) -> Option<u32> {
        self.take(4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub(crate) fn name(&mut self) -> Option<String> {
        let len = self.u16()? as usize;
        // Returned as stored; `decode_table` checks it is already normalized.
        let text = std::str::from_utf8(self.take(len)?).ok()?;
        Some(text.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use rustdb_storage::PageType;

    fn columns() -> Vec<Column> {
        vec![
            Column::new("id", DataType::Integer).primary_key(),
            Column::new("name", DataType::Text).not_null(),
            Column::new("active", DataType::Boolean),
        ]
    }

    fn sample_info() -> TableInfo {
        TableInfo {
            schema: TableSchema {
                id: 4,
                name: "users".into(),
                columns: columns(),
            },
            first_page: PageId(10),
            last_page: PageId(12),
            catalog_rid: RowId {
                page: PageId(1),
                slot: 0,
                generation: 1,
            },
        }
    }

    #[test]
    fn record_round_trips() {
        let info = sample_info();
        let bytes = encode_table(&info);
        assert_eq!(decode_table(&bytes, info.catalog_rid).unwrap(), info);
    }

    #[test]
    fn damaged_records_are_rejected() {
        let rid = RowId {
            page: PageId(1),
            slot: 0,
            generation: 1,
        };
        let good = encode_table(&sample_info());
        let name_at = 16 + 2; // after fixed fields and the name length
        let first_col_type = name_at + 5 + 2 + 2 + 2; // "users", count, len, "id"
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("too short", good[..10].to_vec()),
            ("reserved", {
                let mut b = good.clone();
                b[12] = 1;
                b
            }),
            ("not in normalized form", {
                let mut b = good.clone();
                b[name_at] = b'U';
                b
            }),
            ("unknown column type", {
                let mut b = good.clone();
                b[first_col_type] = 9;
                b
            }),
            ("unknown column flags", {
                let mut b = good.clone();
                b[first_col_type + 1] = 0x80;
                b
            }),
            ("PRIMARY KEY column is not NOT NULL", {
                let mut b = good.clone();
                b[first_col_type + 1] = FLAG_PRIMARY_KEY;
                b
            }),
            ("unexpected bytes", {
                let mut b = good.clone();
                b.push(0);
                b
            }),
            ("id 0", {
                let mut b = good.clone();
                b[0..4].fill(0);
                b
            }),
        ];
        for (expected, bytes) in cases {
            let err = decode_table(&bytes, rid).unwrap_err();
            assert!(matches!(err, Error::Corrupt(_)), "{expected}: {err}");
            assert!(err.to_string().contains(expected), "{expected}: {err}");
        }
    }

    #[test]
    fn create_load_and_drop() {
        let dir = TempDir::new();
        let path = dir.file("c.rdb");
        {
            let mut pool = BufferPool::create(&path, 16).unwrap();
            let mut catalog = Catalog::load(&mut pool).unwrap();
            assert_eq!(catalog.tables().count(), 0);
            assert_eq!(
                catalog.create_table(&mut pool, "Users", columns()).unwrap(),
                1
            );
            assert_eq!(
                catalog
                    .create_table(
                        &mut pool,
                        "orders",
                        vec![Column::new("n", DataType::Integer)]
                    )
                    .unwrap(),
                2
            );
            let err = catalog
                .create_table(&mut pool, "USERS", columns())
                .unwrap_err();
            assert!(err.to_string().contains("already exists"), "{err}");
            pool.close().unwrap();
        }
        let mut pool = BufferPool::open(&path, 16).unwrap();
        let mut catalog = Catalog::load(&mut pool).unwrap();
        let names: Vec<_> = catalog.tables().map(|t| t.schema.name.clone()).collect();
        assert_eq!(names, vec!["orders", "users"]);
        assert_eq!(catalog.get("USERS").unwrap().schema.columns, columns());

        catalog.drop_table(&mut pool, "users").unwrap();
        assert!(catalog.get("users").is_err());
        let report = pool.verify().unwrap();
        assert_eq!(report.pages_by_type[&PageType::Table], 1);
        assert_eq!(report.free_list_length, 1, "the dropped table's page");
        // Ids are never reused; the freed page is.
        assert_eq!(
            catalog.create_table(&mut pool, "users", columns()).unwrap(),
            3
        );
        let report = pool.verify().unwrap();
        assert_eq!(report.pages_by_type[&PageType::Table], 2);
        assert_eq!(report.free_list_length, 0);
    }

    #[test]
    fn many_tables_spill_onto_more_catalog_pages() {
        let dir = TempDir::new();
        let path = dir.file("c.rdb");
        let wide: Vec<Column> = (0..40)
            .map(|i| Column::new(format!("column_with_a_long_name_{i:02}"), DataType::Text))
            .collect();
        {
            let mut pool = BufferPool::create(&path, 4).unwrap();
            let mut catalog = Catalog::load(&mut pool).unwrap();
            for t in 0..12 {
                catalog
                    .create_table(&mut pool, &format!("t{t}"), wide.clone())
                    .unwrap();
            }
            pool.close().unwrap();
        }
        let mut pool = BufferPool::open(&path, 4).unwrap();
        let catalog = Catalog::load(&mut pool).unwrap();
        assert_eq!(catalog.tables().count(), 12);
        let root = pool.header().catalog_root.unwrap();
        assert!(Chain::CATALOG.pages(&mut pool, root).unwrap().len() > 1);
    }

    #[test]
    fn oversized_definition_is_refused_before_allocating() {
        let dir = TempDir::new();
        let mut pool = BufferPool::create(dir.file("c.rdb"), 4).unwrap();
        let mut catalog = Catalog::load(&mut pool).unwrap();
        let huge: Vec<Column> = (0..255)
            .map(|i| {
                Column::new(
                    format!("a_rather_long_column_name_number_{i:03}"),
                    DataType::Integer,
                )
            })
            .collect();
        let err = catalog.create_table(&mut pool, "wide", huge).unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{err}");
        assert!(err.to_string().contains("too large"), "{err}");
        assert_eq!(pool.page_count(), 1, "nothing allocated");
    }

    fn named(prefix: char, width: usize, n: usize) -> Column {
        // A valid, unique name exactly `width` bytes long.
        Column::new(format!("{prefix}{n:0w$}", w = width - 1), DataType::Integer)
    }

    #[test]
    fn documented_size_limits_hold() {
        let limit = MAX_CATALOG_RECORD_SIZE;
        assert_eq!(limit, 4048);
        let long_table = "t".repeat(63);
        let full = |w: usize, n: usize| (0..n).map(|i| named('c', w, i)).collect::<Vec<_>>();
        // Largest definition the name and column limits allow.
        assert_eq!(catalog_record_size(&long_table, &full(63, 255)), 17_168);
        // 59 columns always fit; 60 columns with 63-byte names do not.
        assert!(catalog_record_size(&long_table, &full(63, 59)) <= limit);
        assert!(catalog_record_size(&long_table, &full(63, 60)) > limit);
        // 255 columns fit with names up to 11 bytes, not 12.
        assert!(catalog_record_size(&long_table, &full(11, 255)) <= limit);
        assert!(catalog_record_size(&long_table, &full(12, 255)) > limit);
    }

    #[test]
    fn definition_of_exactly_the_limit_is_accepted_one_byte_more_is_not() {
        let dir = TempDir::new();
        let path = dir.file("c.rdb");
        // "t": 21 bytes fixed; 59 × 67 + 2 × 37 = 4027 more.
        let mut exact: Vec<Column> = (0..59).map(|i| named('c', 63, i)).collect();
        exact.push(named('d', 33, 0));
        exact.push(named('d', 33, 1));
        assert_eq!(catalog_record_size("t", &exact), MAX_CATALOG_RECORD_SIZE);
        let mut over = exact.clone();
        over[60] = named('e', 34, 0);
        assert_eq!(catalog_record_size("u", &over), MAX_CATALOG_RECORD_SIZE + 1);
        {
            let mut pool = BufferPool::create(&path, 4).unwrap();
            let mut catalog = Catalog::load(&mut pool).unwrap();
            catalog.create_table(&mut pool, "t", exact.clone()).unwrap();
            let pages = pool.page_count();
            let err = catalog.create_table(&mut pool, "u", over).unwrap_err();
            assert!(err.to_string().contains("4049 bytes"), "{err}");
            assert_eq!(pool.page_count(), pages, "nothing allocated");
            pool.close().unwrap();
        }
        let mut pool = BufferPool::open(&path, 4).unwrap();
        let catalog = Catalog::load(&mut pool).unwrap();
        assert_eq!(catalog.get("t").unwrap().schema.columns, exact);
        assert!(catalog.get("u").is_err());
    }

    #[test]
    fn add_column_persists_and_respects_the_limit() {
        let dir = TempDir::new();
        let path = dir.file("c.rdb");
        {
            let mut pool = BufferPool::create(&path, 4).unwrap();
            let mut catalog = Catalog::load(&mut pool).unwrap();
            catalog.create_table(&mut pool, "users", columns()).unwrap();
            assert_eq!(catalog_record_size("users", &columns()), 49);
            // A 3990-byte definition fills catalog page 1 to 1 free byte:
            // 4072 - 16 (header) - 2 × 8 (slots) - 49 - 3990 = 1.
            let mut wide: Vec<Column> = (0..59).map(|i| named('c', 63, i)).collect();
            wide.push(named('d', 7, 0)); // 26 + 59 × 67 + 11 = 3990
            assert_eq!(catalog_record_size("filler", &wide), 3990);
            catalog
                .create_table(&mut pool, "filler", wide.clone())
                .unwrap();
            let root = pool.header().catalog_root.unwrap();
            assert_eq!(Chain::CATALOG.pages(&mut pool, root).unwrap().len(), 1);

            // users grows by 9 bytes, which no longer fit: its record moves.
            let before = catalog.get("users").unwrap().catalog_rid;
            catalog
                .add_column(&mut pool, "USERS", Column::new("Email", DataType::Text))
                .unwrap();
            let after = catalog.get("users").unwrap();
            assert_eq!(after.schema.columns.len(), 4);
            assert_eq!(after.schema.columns[3].name, "email");
            assert_ne!(
                after.catalog_rid.page, before.page,
                "the grown record moved"
            );
            assert_eq!(Chain::CATALOG.get(&mut pool, before).unwrap(), None);

            // filler can grow to exactly the limit (58 more bytes), then no further.
            catalog
                .add_column(&mut pool, "filler", named('y', 54, 0))
                .unwrap();
            wide.push(named('y', 54, 0));
            assert_eq!(
                catalog_record_size("filler", &wide),
                MAX_CATALOG_RECORD_SIZE
            );
            let err = catalog
                .add_column(&mut pool, "filler", named('z', 1, 0))
                .unwrap_err();
            assert!(err.to_string().contains("too large"), "{err}");
            assert_eq!(catalog.get("filler").unwrap().schema.columns, wide);
            pool.close().unwrap();
        }
        let mut pool = BufferPool::open(&path, 4).unwrap();
        let catalog = Catalog::load(&mut pool).unwrap();
        assert_eq!(
            catalog.get("users").unwrap().schema.columns[3].name,
            "email"
        );
        assert_eq!(catalog.get("filler").unwrap().schema.columns.len(), 61);
        assert_eq!(catalog.tables().count(), 2);
    }

    #[test]
    fn load_rejects_a_last_page_that_is_not_the_end_of_the_chain() {
        let dir = TempDir::new();
        let path = dir.file("c.rdb");
        {
            let mut pool = BufferPool::create(&path, 4).unwrap();
            let mut catalog = Catalog::load(&mut pool).unwrap();
            let id = catalog.create_table(&mut pool, "t", columns()).unwrap();
            let first = catalog.get("t").unwrap().first_page;
            // Grow the chain without telling the catalog: its "last page" is now wrong.
            let mut last = first;
            for _ in 0..3 {
                last = Chain::table(id)
                    .insert(&mut pool, last, &[7; 3000])
                    .unwrap()
                    .1;
            }
            assert_ne!(last, first);
            pool.close().unwrap();
        }
        let mut pool = BufferPool::open(&path, 4).unwrap();
        let err = Catalog::load(&mut pool).unwrap_err();
        assert!(matches!(err, Error::Corrupt(_)), "{err}");
        assert!(err.to_string().contains("links to page"), "{err}");
    }

    #[test]
    fn unknown_table_is_an_error() {
        let catalog = Catalog::default();
        let err = catalog.get("nope").unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)));
    }
}
