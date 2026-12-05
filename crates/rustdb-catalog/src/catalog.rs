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
//! | each column    | name (u16 length + bytes), type u8, flags u8            |
//!
//! Column flags: bit 0 NOT NULL, bit 1 PRIMARY KEY; other bits must be zero.
//! The fixed fields come first, so updating "last page" never changes the size.
//!
//! **Size limit.** A catalog record is one slotted-page record, so it can be at most
//! [`MAX_CATALOG_RECORD_SIZE`] (4048) bytes. Its exact size is
//! [`catalog_record_size`]: 20 + table name + 4 + name per column. The largest
//! definition the other limits allow (63-byte names, 255 columns) would be 17,168
//! bytes, so this limit is the one that binds for wide tables: for example 255
//! columns fit when every name is at most 11 bytes, and 59 columns always fit. It is
//! checked before anything is allocated or written.

use std::collections::{BTreeMap, HashSet};

use rustdb_common::{Error, Result};
use rustdb_storage::{BufferPool, PageId};

use crate::heap::{Chain, Cursor, RowId};
use crate::slotted::MAX_RECORD_SIZE;
use crate::types::{check_new_column, check_new_table, Column, DataType, TableId, TableSchema};

const FLAG_NOT_NULL: u8 = 1;
const FLAG_PRIMARY_KEY: u8 = 2;

/// Largest catalog record: one record on an empty slotted page.
pub const MAX_CATALOG_RECORD_SIZE: usize = MAX_RECORD_SIZE;

/// Exact size in bytes of the catalog record for a table definition.
pub fn catalog_record_size(table_name: &str, columns: &[Column]) -> usize {
    let columns: usize = columns.iter().map(|c| 2 + c.name.len() + 2).sum();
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

/// All table definitions, kept in memory and written through to the catalog pages.
#[derive(Debug, Default)]
pub struct Catalog {
    tables: BTreeMap<String, TableInfo>,
    /// Last page of the catalog chain (`None` until the first table is created).
    last_page: Option<PageId>,
    next_id: TableId,
}

impl Catalog {
    /// Reads the whole catalog.
    pub fn load(pool: &mut BufferPool) -> Result<Catalog> {
        let mut catalog = Catalog {
            tables: BTreeMap::new(),
            last_page: None,
            next_id: 1,
        };
        let Some(root) = pool.header().catalog_root else {
            return Ok(catalog);
        };
        let mut ids = HashSet::new();
        let mut cursor = Cursor::new(Chain::CATALOG, root);
        while let Some((rid, bytes)) = cursor.next(pool)? {
            let info = decode_table(&bytes, rid)?;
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
        Ok(catalog)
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
        let id = self.next_id;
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
        // record. This is only the order of changes in the buffer pool, not a crash
        // guarantee: pages reach the disk in eviction order until Phase 6.
        let catalog_last = match self.last_page {
            Some(page) => page,
            None => {
                let root = Chain::CATALOG.create_page(pool)?;
                pool.set_catalog_root(Some(root))?;
                self.last_page = Some(root);
                root
            }
        };
        info.first_page = Chain::table(id).create_page(pool)?;
        info.last_page = info.first_page;
        let (rid, last) = Chain::CATALOG.insert(pool, catalog_last, &encode_table(&info))?;
        self.last_page = Some(last);
        info.catalog_rid = rid;
        self.next_id = id
            .checked_add(1)
            .ok_or_else(|| Error::InvalidInput("no table ids left".into()))?;
        self.tables.insert(info.schema.name.clone(), info);
        Ok(id)
    }

    /// Removes a table and frees all its pages.
    pub fn drop_table(&mut self, pool: &mut BufferPool, name: &str) -> Result<()> {
        let info = self.get(name)?.clone();
        // Remove the catalog record first, then free the pages (not crash-safe before
        // Phase 6; see create_table).
        if !Chain::CATALOG.delete(pool, info.catalog_rid)? {
            return Err(Error::Corrupt(format!(
                "catalog record of table {} is missing",
                info.schema.name
            )));
        }
        self.tables.remove(&info.schema.name);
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
    }
    out
}

fn put_name(out: &mut Vec<u8>, name: &str) {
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
        let data_type = DataType::from_code(code).ok_or_else(|| bad("unknown column type"))?;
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

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        let end = self.pos.checked_add(n).filter(|&e| e <= self.buf.len())?;
        let out = &self.buf[self.pos..end];
        self.pos = end;
        Some(out)
    }

    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|b| u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Option<u32> {
        self.take(4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn name(&mut self) -> Option<String> {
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
