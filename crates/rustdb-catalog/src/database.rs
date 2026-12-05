//! `Database`: one open database file with its catalog. This is the API the SQL engine
//! (Phase 4) builds on.

use std::path::Path;

use rustdb_common::{Error, Result};
use rustdb_storage::{BufferPool, StorageReport};

use crate::catalog::{Catalog, TableInfo};
use crate::heap::{Chain, Cursor, RowId};
use crate::row::{decode_row, encode_row};
use crate::types::{Column, DataType, Row, TableId, TableSchema, Value};

/// Pages kept in memory when no size is given (256 × 4 KB = 1 MB).
pub const DEFAULT_CACHE_PAGES: usize = 256;

pub struct Database {
    pool: BufferPool,
    catalog: Catalog,
}

impl Database {
    /// Creates a new database file. Fails if it exists.
    pub fn create(path: impl AsRef<Path>) -> Result<Database> {
        Database::create_with_cache(path, DEFAULT_CACHE_PAGES)
    }

    pub fn create_with_cache(path: impl AsRef<Path>, cache_pages: usize) -> Result<Database> {
        let mut pool = BufferPool::create(path, cache_pages)?;
        let catalog = Catalog::load(&mut pool)?;
        Ok(Database { pool, catalog })
    }

    /// Opens an existing database file and reads its catalog.
    pub fn open(path: impl AsRef<Path>) -> Result<Database> {
        Database::open_with_cache(path, DEFAULT_CACHE_PAGES)
    }

    pub fn open_with_cache(path: impl AsRef<Path>, cache_pages: usize) -> Result<Database> {
        let mut pool = BufferPool::open(path, cache_pages)?;
        let catalog = Catalog::load(&mut pool)?;
        Ok(Database { pool, catalog })
    }

    pub fn create_table(&mut self, name: &str, columns: Vec<Column>) -> Result<TableId> {
        self.catalog.create_table(&mut self.pool, name, columns)
    }

    pub fn drop_table(&mut self, name: &str) -> Result<()> {
        self.catalog.drop_table(&mut self.pool, name)
    }

    pub fn table(&self, name: &str) -> Result<&TableSchema> {
        Ok(&self.catalog.get(name)?.schema)
    }

    /// All tables, sorted by name.
    pub fn tables(&self) -> Vec<&TableSchema> {
        self.catalog.tables().map(|t| &t.schema).collect()
    }

    /// Adds a row and returns its row id.
    pub fn insert(&mut self, table: &str, values: Vec<Value>) -> Result<RowId> {
        let info = self.catalog.get(table)?;
        info.schema.check_row(&values)?;
        let rec = encode_row(&values)?;
        let (name, id, last) = (info.schema.name.clone(), info.schema.id, info.last_page);
        let (rid, new_last) = Chain::table(id).insert(&mut self.pool, last, &rec)?;
        if new_last != last {
            self.catalog
                .set_last_page(&mut self.pool, &name, new_last)?;
        }
        Ok(rid)
    }

    /// The row at `rid`, or `None` if it was deleted or never existed.
    pub fn get(&mut self, table: &str, rid: RowId) -> Result<Option<Row>> {
        let info = self.catalog.get(table)?;
        let (id, types) = (info.schema.id, info.schema.column_types());
        match Chain::table(id).get(&mut self.pool, rid)? {
            Some(bytes) => Ok(Some(decode_row(&bytes, &types)?)),
            None => Ok(None),
        }
    }

    /// Replaces the row at `rid`. Returns the row's id afterwards, which differs from
    /// `rid` if the row had to move to another page; `None` if there is no such row.
    pub fn update(&mut self, table: &str, rid: RowId, values: Vec<Value>) -> Result<Option<RowId>> {
        let info = self.catalog.get(table)?;
        info.schema.check_row(&values)?;
        let rec = encode_row(&values)?;
        let (name, id, last) = (info.schema.name.clone(), info.schema.id, info.last_page);
        let Some((new_rid, new_last)) = Chain::table(id).update(&mut self.pool, last, rid, &rec)?
        else {
            return Ok(None);
        };
        if new_last != last {
            self.catalog
                .set_last_page(&mut self.pool, &name, new_last)?;
        }
        Ok(Some(new_rid))
    }

    /// Deletes the row at `rid`. Returns `false` if there was no such row.
    pub fn delete(&mut self, table: &str, rid: RowId) -> Result<bool> {
        let id = self.catalog.get(table)?.schema.id;
        Chain::table(id).delete(&mut self.pool, rid)
    }

    /// Starts a scan over all rows of a table. Call [`TableScan::next`] repeatedly.
    pub fn scan(&self, table: &str) -> Result<TableScan> {
        let info: &TableInfo = self.catalog.get(table)?;
        Ok(TableScan {
            table: info.schema.name.clone(),
            id: info.schema.id,
            types: info.schema.column_types(),
            cursor: Cursor::new(Chain::table(info.schema.id), info.first_page),
        })
    }

    /// Checks every page of the file (Phase 2 `verify`).
    pub fn verify(&mut self) -> Result<StorageReport> {
        self.pool.verify()
    }

    /// Writes all changes and closes the file, reporting any error.
    pub fn close(self) -> Result<()> {
        self.pool.close()
    }
}

/// A scan over one table. It holds no page between calls, so the database can be used
/// for other work in between (rows inserted during a scan may or may not be returned).
pub struct TableScan {
    table: String,
    id: TableId,
    types: Vec<DataType>,
    cursor: Cursor,
}

impl TableScan {
    /// The next row, or `None` when the scan is finished.
    pub fn next(&mut self, db: &mut Database) -> Result<Option<(RowId, Row)>> {
        match db.catalog.get(&self.table) {
            Ok(info) if info.schema.id == self.id => {}
            _ => {
                return Err(Error::InvalidInput(format!(
                    "table {} was dropped during the scan",
                    self.table
                )))
            }
        }
        match self.cursor.next(&mut db.pool)? {
            Some((rid, bytes)) => Ok(Some((rid, decode_row(&bytes, &self.types)?))),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    fn users_columns() -> Vec<Column> {
        vec![
            Column::new("id", DataType::Integer).primary_key(),
            Column::new("name", DataType::Text).not_null(),
            Column::new("active", DataType::Boolean),
        ]
    }

    fn all_rows(db: &mut Database, table: &str) -> Vec<(RowId, Row)> {
        let mut scan = db.scan(table).unwrap();
        let mut out = Vec::new();
        while let Some(item) = scan.next(db).unwrap() {
            out.push(item);
        }
        out
    }

    #[test]
    fn documented_api_example_works() {
        let dir = TempDir::new();
        let mut db = Database::create(dir.file("company.rdb")).unwrap();
        db.create_table("users", users_columns()).unwrap();
        let rid = db
            .insert("users", vec![Value::Integer(1), "Ada".into(), true.into()])
            .unwrap();
        assert_eq!(
            db.get("users", rid).unwrap(),
            Some(vec![1.into(), "Ada".into(), true.into()])
        );
        let rid = db
            .update("users", rid, vec![1.into(), "Ada L.".into(), Value::Null])
            .unwrap()
            .unwrap();
        assert_eq!(all_rows(&mut db, "users").len(), 1);
        assert!(db.delete("users", rid).unwrap());
        assert!(all_rows(&mut db, "users").is_empty());
        db.drop_table("users").unwrap();
        db.close().unwrap();
    }

    #[test]
    fn invalid_rows_are_refused_and_change_nothing() {
        let dir = TempDir::new();
        let mut db = Database::create(dir.file("a.rdb")).unwrap();
        db.create_table("users", users_columns()).unwrap();
        let rid = db
            .insert("users", vec![1.into(), "Ada".into(), Value::Null])
            .unwrap();
        assert!(db.insert("users", vec![1.into()]).is_err());
        assert!(db
            .insert("users", vec![Value::Null, "x".into(), Value::Null])
            .is_err());
        assert!(db
            .update("users", rid, vec![1.into(), 5.into(), Value::Null])
            .is_err());
        assert!(db.insert("nope", vec![]).is_err());
        assert_eq!(all_rows(&mut db, "users").len(), 1);
        assert_eq!(
            db.get("users", rid).unwrap().unwrap()[1],
            Value::from("Ada")
        );
    }

    #[test]
    fn duplicate_primary_keys_are_allowed_until_phase_5() {
        // Decision D1: uniqueness is enforced once the index exists.
        let dir = TempDir::new();
        let mut db = Database::create(dir.file("a.rdb")).unwrap();
        db.create_table("users", users_columns()).unwrap();
        db.insert("users", vec![1.into(), "a".into(), Value::Null])
            .unwrap();
        db.insert("users", vec![1.into(), "b".into(), Value::Null])
            .unwrap();
        assert_eq!(all_rows(&mut db, "users").len(), 2);
    }

    #[test]
    fn row_id_from_another_table_is_refused() {
        let dir = TempDir::new();
        let mut db = Database::create(dir.file("a.rdb")).unwrap();
        db.create_table("a", vec![Column::new("x", DataType::Integer)])
            .unwrap();
        db.create_table("b", vec![Column::new("x", DataType::Integer)])
            .unwrap();
        let rid = db.insert("a", vec![1.into()]).unwrap();
        assert!(db.get("b", rid).is_err());
        assert!(db.delete("b", rid).is_err());
        assert!(db.update("b", rid, vec![2.into()]).is_err());
        assert_eq!(db.get("a", rid).unwrap(), Some(vec![1.into()]));
    }

    #[test]
    fn scan_notices_a_dropped_table() {
        let dir = TempDir::new();
        let mut db = Database::create(dir.file("a.rdb")).unwrap();
        db.create_table("t", vec![Column::new("x", DataType::Integer)])
            .unwrap();
        db.insert("t", vec![1.into()]).unwrap();
        let mut scan = db.scan("t").unwrap();
        db.drop_table("t").unwrap();
        db.create_table("t", vec![Column::new("x", DataType::Integer)])
            .unwrap();
        let err = scan.next(&mut db).unwrap_err();
        assert!(err.to_string().contains("dropped during the scan"), "{err}");
    }

    #[test]
    fn largest_text_value_and_one_byte_more() {
        let dir = TempDir::new();
        let mut db = Database::create(dir.file("a.rdb")).unwrap();
        db.create_table("t", vec![Column::new("s", DataType::Text)])
            .unwrap();
        // Row = 2 (count) + 1 (bitmap) + 4 (length) + text.
        let max_text = crate::slotted::MAX_RECORD_SIZE - 7;
        let rid = db.insert("t", vec!["x".repeat(max_text).into()]).unwrap();
        assert_eq!(
            db.get("t", rid).unwrap().unwrap()[0],
            Value::Text("x".repeat(max_text))
        );
        let err = db
            .insert("t", vec!["x".repeat(max_text + 1).into()])
            .unwrap_err();
        assert!(err.to_string().contains("larger than one page"), "{err}");
    }
}
