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

use std::collections::{BTreeMap, HashSet};

use rustdb_common::{Error, Result};
use rustdb_storage::{BufferPool, PageId};

use crate::heap::{Chain, Cursor, RowId};
use crate::slotted::MAX_RECORD_SIZE;
use crate::types::{check_new_table, Column, DataType, TableId, TableSchema};

const FLAG_NOT_NULL: u8 = 1;
const FLAG_PRIMARY_KEY: u8 = 2;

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
            },
        };
        // Check the size before allocating anything (page numbers do not change it).
        if encode_table(&info).len() > MAX_RECORD_SIZE {
            return Err(Error::InvalidInput(format!(
                "the definition of table {} is too large for one catalog page",
                info.schema.name
            )));
        }

        // Write order (see the design note §11): catalog page if needed, the table's
        // first page, then the catalog record. A crash leaves at worst unused pages.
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
        // Remove the catalog record first: a crash afterwards leaves unused pages,
        // never a catalog entry pointing at freed pages.
        if !Chain::CATALOG.delete(pool, info.catalog_rid)? {
            return Err(Error::Corrupt(format!(
                "catalog record of table {} is missing",
                info.schema.name
            )));
        }
        self.tables.remove(&info.schema.name);
        Chain::table(info.schema.id).free_all(pool, info.first_page)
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
        assert!(err.to_string().contains("too large"), "{err}");
        assert_eq!(pool.page_count(), 1, "nothing allocated");
    }

    #[test]
    fn unknown_table_is_an_error() {
        let catalog = Catalog::default();
        let err = catalog.get("nope").unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)));
    }
}
