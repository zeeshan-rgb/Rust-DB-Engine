//! Making a database file as small as its contents (docs/phase11/BACKUP_DESIGN.md §4).
//!
//! Everything is copied, row by row, into the new file `NAME.compact`; that is checked
//! against the old one, and takes its place in one step. Until then the old file is not
//! changed.

use std::path::Path;

use rustdb_common::{Error, Result, PAGE_SIZE};
use rustdb_storage::{wal_path, FileKind, FileSystem, OsFs};

use crate::backup::with_ending;
use crate::catalog::{primary_key_index_name, IndexInfo, TableInfo};
use crate::database::{Database, DEFAULT_CACHE_PAGES};
use crate::definitions::DefinitionKind;
use crate::index::IndexKind;
use crate::users::{Rights, User};

/// Rows copied in one transaction.
const ROWS: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactReport {
    pub bytes_before: u64,
    pub bytes_after: u64,
}

impl Database {
    /// Rewrites the database file `path`, which nobody may have open, without unused
    /// space. A crash leaves the old file or the new one. Takes the disk space of a second
    /// file, and memory for the rows of the largest table with an index.
    pub fn compact(path: impl AsRef<Path>) -> Result<CompactReport> {
        Database::compact_in(&OsFs, path.as_ref())
    }

    pub fn compact_in(fs: &dyn FileSystem, path: &Path) -> Result<CompactReport> {
        let mut old = Database::open_in(fs, path, DEFAULT_CACHE_PAGES)?;
        if old.header().kind == FileKind::Copy {
            return Err(Error::InvalidInput(
                "a copy that follows another server cannot be compacted: compact the \
                 original, and make the copy again"
                    .into(),
            ));
        }
        let new_path = with_ending(path, "compact");
        let new_log = wal_path(&new_path);
        // Left by a crash.
        let clean = || -> Result<()> {
            for file in [&new_path, &new_log] {
                if fs.exists(file) {
                    fs.remove(file)?;
                }
            }
            Ok(())
        };
        clean()?;
        let result = old.write_compact(fs, &new_path).and_then(|bytes_after| {
            let report = CompactReport {
                bytes_before: u64::from(old.header().page_count) * PAGE_SIZE as u64,
                bytes_after,
            };
            // Both are complete without their logs now. The old log must go first: next
            // to the new file it would be a stranger's, and the file would not open.
            old.close()?;
            fs.remove(&new_log)?;
            fs.remove(&wal_path(path))?;
            fs.rename(&new_path, path)?;
            Ok(report)
        });
        if result.is_err() {
            let _ = clean();
        }
        result
    }

    /// Returns the size of the new file, closed and checked.
    fn write_compact(&mut self, fs: &dyn FileSystem, path: &Path) -> Result<u64> {
        let mut new = Database::create_in(fs, path, DEFAULT_CACHE_PAGES)?;
        // An index is made in one transaction, whatever its size.
        new.set_max_transaction_pages(usize::MAX);
        let mut tables: Vec<TableInfo> = self.catalog.tables().cloned().collect();
        tables.sort_by_key(|t| t.schema.id);
        for table in &tables {
            self.copy_table(table, &mut new)?;
        }
        self.copy_definitions(&tables, &mut new)?;
        self.copy_users(&tables, &mut new)?;
        for table in &tables {
            if self.catalog.statistics(table.schema.id).is_some() {
                new.analyze(Some(&table.schema.name))?;
            }
        }
        new.close()?;

        let mut new = Database::open_in(fs, path, DEFAULT_CACHE_PAGES)?;
        new.check_tables()?;
        for table in &tables {
            self.compare_table(&table.schema.name, &mut new)?;
        }
        let bytes = u64::from(new.header().page_count) * PAGE_SIZE as u64;
        new.close()?;
        Ok(bytes)
    }

    fn copy_table(&mut self, table: &TableInfo, new: &mut Database) -> Result<()> {
        let schema = &table.schema;
        // The PRIMARY KEY index comes after the rows: that is faster, and it gets smaller.
        new.atomic(|new| {
            let columns = schema.columns.clone();
            new.catalog
                .create_table(&mut new.pool, &schema.name, columns)
        })?;
        let mut scan = self.scan(&schema.name)?;
        let mut more = true;
        while more {
            new.atomic(|new| {
                for _ in 0..ROWS {
                    let Some((_, row)) = scan.next(self)? else {
                        more = false;
                        break;
                    };
                    new.insert(&schema.name, row)?;
                }
                Ok(())
            })?;
        }
        let mut indexes: Vec<IndexInfo> = self.catalog.table_indexes(schema.id);
        indexes.sort_by_key(|index| index.id);
        for index in indexes {
            let info = new.catalog.get(&schema.name)?.clone();
            let name = if index.primary {
                primary_key_index_name(&schema.name)
            } else {
                index.name
            };
            new.atomic(|new| {
                let kind = IndexKind {
                    unique: index.unique,
                    primary: index.primary,
                    fulltext: index.fulltext,
                };
                new.add_index(name, &info, index.columns, kind)
            })?;
        }
        Ok(())
    }

    fn copy_definitions(&self, tables: &[TableInfo], new: &mut Database) -> Result<()> {
        for kind in [
            DefinitionKind::View,
            DefinitionKind::Trigger,
            DefinitionKind::Function,
        ] {
            // Their new ids keep the order, which a dump goes by.
            for d in self.definitions().in_order(kind) {
                let table = tables.iter().find(|t| t.schema.id == d.table);
                let table = table.map(|t| t.schema.name.as_str());
                new.create_definition(kind, &d.name, table, &d.sql)?;
            }
        }
        Ok(())
    }

    fn copy_users(&self, tables: &[TableInfo], new: &mut Database) -> Result<()> {
        let mut users: Vec<&User> = self.users().collect();
        users.sort_by_key(|user| !user.admin); // The first one must be an administrator.
        for user in users {
            new.create_user(&user.name, &user.password_hash, user.admin)?;
            let views = self.definitions().of_kind(DefinitionKind::View);
            let views = views.map(|v| (v.id, &v.name));
            let tables = tables.iter().map(|t| (t.schema.id, &t.schema.name));
            for (id, name) in tables.chain(views) {
                let rights = self.rights(user.id, id);
                if rights != Rights::NONE {
                    new.grant(rights, name, &user.name)?;
                }
            }
        }
        Ok(())
    }

    fn compare_table(&mut self, name: &str, new: &mut Database) -> Result<()> {
        let (mut here, mut there) = (self.scan(name)?, new.scan(name)?);
        loop {
            let a = here.next(self)?.map(|(_, row)| row);
            let b = there.next(new)?.map(|(_, row)| row);
            if a != b {
                return Err(Error::Corrupt(format!(
                    "internal error: table {name} was not copied correctly; the file is \
                     unchanged"
                )));
            }
            if a.is_none() {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Column, DataType, Row, Value};
    use rustdb_storage::{Crash, MemFs};

    const DB: &str = "a.rdb";

    /// A table with holes, one without a key, one that is empty; indexes, users,
    /// statistics.
    fn filled(fs: &MemFs, rows: i64) -> Database {
        let mut db = Database::create_in(fs, Path::new(DB), 32).unwrap();
        let int = |name: &str| Column::new(name, DataType::Integer);
        let text = Column::new("s", DataType::Text);
        db.create_table("big", vec![int("id").primary_key(), text.clone(), int("n")])
            .unwrap();
        db.create_table("plain", vec![text]).unwrap();
        db.create_table("empty", vec![int("a").not_null()]).unwrap();
        db.atomic(|db| {
            for id in 0..rows {
                let text = Value::from("x".repeat(200).as_str());
                db.insert(
                    "big",
                    vec![Value::Integer(id), text, Value::Integer(id % 7)],
                )?;
            }
            for text in ["b", "a", "b"] {
                db.insert("plain", vec![Value::from(text)])?;
            }
            db.insert("plain", vec![Value::Null])?;
            Ok(())
        })
        .unwrap();
        db.create_index("big_n", "big", &["n", "s"], false).unwrap();
        db.create_index("big_u", "big", &["n", "id"], true).unwrap();
        db.create_user("zoe", "hash z", true).unwrap();
        db.create_user("ann", "hash a", false).unwrap();
        db.grant(Rights::SELECT.and(Rights::DELETE), "plain", "ann")
            .unwrap();
        db.analyze(Some("big")).unwrap();
        db.atomic(|db| {
            for id in (0..rows).filter(|id| id % 10 != 0) {
                let rid = db.find_by_primary_key("big", &Value::Integer(id))?;
                db.delete("big", rid.unwrap())?;
            }
            Ok(())
        })
        .unwrap();
        db
    }

    /// All there is to know, but for ids and pages.
    fn describe(db: &mut Database) -> String {
        db.check_tables().unwrap();
        let mut text = String::new();
        for table in ["big", "empty", "plain"] {
            let schema = db.table(table).unwrap().clone();
            text += &format!("{schema}\n");
            for index in db.table_indexes(table).unwrap() {
                let (unique, primary) = (index.unique, index.primary);
                text += &format!("{} {:?} {unique} {primary}\n", index.name, index.columns);
            }
            let mut scan = db.scan(table).unwrap();
            let mut rows: Vec<Row> = Vec::new();
            while let Some((_, row)) = scan.next(db).unwrap() {
                rows.push(row);
            }
            text += &format!("{rows:?}\n");
            for user in db.users() {
                let rights = db.rights(user.id, schema.id);
                text += &format!("{} {} {}", user.name, user.admin, user.password_hash);
                text += &format!(" {rights}\n");
            }
            text += &format!("{}\n", db.catalog.statistics(schema.id).is_some());
        }
        text
    }

    fn open(fs: &MemFs) -> Database {
        Database::open_in(fs, Path::new(DB), 32).unwrap()
    }

    #[test]
    fn compacting_keeps_everything_but_the_space() {
        let fs = MemFs::new();
        let mut db = filled(&fs, 5_000);
        let before = describe(&mut db);
        let err = Database::compact_in(&fs, Path::new(DB)).unwrap_err();
        assert!(matches!(err, Error::Locked(_)), "{err}");
        db.close().unwrap();
        // Left by a crash.
        fs.write("a.rdb.compact", vec![1; 10]);
        fs.write("a.rdb.compact-wal", vec![1; 10]);
        let report = Database::compact_in(&fs, Path::new(DB)).unwrap();
        assert_eq!(report.bytes_after, fs.read(DB).unwrap().len() as u64);
        assert!(report.bytes_after * 5 < report.bytes_before, "{report:?}");
        for left in ["a.rdb.compact", "a.rdb.compact-wal", "a.rdb-wal"] {
            assert!(!fs.exists(Path::new(left)), "{left}");
        }
        let mut db = open(&fs);
        assert_eq!(describe(&mut db), before);
        db.insert("plain", vec![Value::from("c")]).unwrap();
        db.create_table("later", vec![Column::new("a", DataType::Text)])
            .unwrap();
        db.close().unwrap();
        // A second time there is nothing to gain, and nothing grows.
        let again = Database::compact_in(&fs, Path::new(DB)).unwrap();
        assert!(again.bytes_after <= again.bytes_before, "{again:?}");
    }

    #[test]
    fn a_crash_at_any_write_leaves_the_old_file_or_the_new() {
        let start = MemFs::new();
        let mut db = filled(&start, 60);
        let wanted = describe(&mut db);
        db.close().unwrap();
        let files = (start.read(DB).unwrap(), start.read("a.rdb-wal").unwrap());
        for steps in 0.. {
            let mut finished = false;
            for how in [
                Crash::KeepAll,
                Crash::LoseAll,
                Crash::LoseFirst,
                Crash::Random(steps),
            ] {
                let fs = MemFs::new();
                fs.write(DB, files.0.clone());
                fs.write("a.rdb-wal", files.1.clone());
                fs.fail_after(steps);
                finished = Database::compact_in(&fs, Path::new(DB)).is_ok();
                fs.crash(how);
                assert_eq!(describe(&mut open(&fs)), wanted, "{steps} {how:?}");
                // And it can be done again.
                Database::compact_in(&fs, Path::new(DB)).unwrap();
                assert_eq!(describe(&mut open(&fs)), wanted, "{steps} {how:?}");
            }
            if finished {
                assert!(steps > 40, "{steps}");
                return;
            }
        }
    }
}
