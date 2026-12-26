//! `Database`: one open database file with its catalog. This is the API the SQL engine
//! (Phase 4) builds on.
//!
//! Every method that changes the database is atomic (Phase 6): it runs as one
//! transaction of the buffer pool, so after a crash either all of its changes are
//! there or none. A caller can group several calls into one transaction with
//! [`Database::begin`] and [`Database::commit`]; the SQL executor does that for each
//! statement, and SQL `BEGIN` for several (Phase 7).
//!
//! Inside an open transaction, each changing call is a *statement*: if it fails, its
//! changes are undone and the transaction stays as it was before it (Phase 7 §6).
//!
//! [`Database::read_committed`] runs reads that see only committed data, while a
//! transaction is open: how another session reads (Phase 7 §3).

use std::collections::HashSet;
use std::path::Path;

use rustdb_common::{Error, Result, Watch, PAGE_SIZE};
use rustdb_storage::{
    BufferPool, BufferStats, DatabaseHeader, FileKind, FileSystem, LogReport, OsFs, PageType,
    StorageReport,
};

use crate::catalog::{primary_key_index_name, Catalog, IndexInfo, TableInfo};
use crate::heap::{Chain, Cursor, RowId};
use crate::index::IndexKind;
use crate::key::encode_key;
use crate::row::{decode_row, encode_row};
use crate::types::{normalize_name, Column, DataType, Row, TableId, TableSchema, Value};

/// Pages kept in memory when no size is given (256 × 4 KB = 1 MB).
pub const DEFAULT_CACHE_PAGES: usize = 256;

pub struct Database {
    pub(crate) pool: BufferPool,
    pub(crate) catalog: Catalog,
    /// The catalog as it was when the open transaction began, to restore on rollback.
    pub(crate) saved_catalog: Option<Catalog>,
    /// The catalog as it was when the running statement began, to restore if the
    /// statement fails inside a transaction.
    statement_catalog: Option<Catalog>,
    /// Looked at by every scan and every change of a row (Phase 9).
    pub(crate) watch: Watch,
    /// How a statement that only reads lets others go on, if it may (Phase 14).
    pause: Option<Box<dyn Pause>>,
    reading: Option<Reading>,
}

/// What [`Database::read_committed`] puts back at its end.
enum Reading {
    /// The catalog of the open transaction, if there is one.
    LastCommit(Option<Catalog>),
    /// The statement paused, so it reads a view of its own. The catalog as it is for
    /// the others.
    View(Catalog),
}

/// Most pages put aside for a statement that pauses (64 MiB). With more, it finishes in
/// one turn. One round of commits by others can go beyond it.
pub const MAX_KEPT_PAGES: usize = 16_384;

/// Lets others use the database in the middle of a statement that only reads (Phase 14
/// design note §3). The statement goes on seeing the state it began with.
pub trait Pause: Send {
    /// Whether the statement should pause now. Asked every few rows.
    fn due(&mut self) -> bool;
    /// Hands the database to the others, and returns it when this statement may go on.
    /// If it fails, the statement has lost the database and ends with that error.
    fn pause(&mut self, db: Database) -> Result<Database>;
}

fn committed_view_error() -> Error {
    Error::InvalidInput("a session that is only reading cannot change the database".into())
}

/// Sizes and counters of an open database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Facts {
    /// The data file, as of the last commit.
    pub file_bytes: u64,
    pub log_bytes: u64,
    /// Since the file was opened.
    pub cache: BufferStats,
    pub kind: FileKind,
    pub history_id: u64,
    /// The last commit.
    pub last_lsn: u64,
}

/// Space used by one table, counted by walking its pages (not stored anywhere).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TableStats {
    pub pages: u32,
    pub rows: u64,
    /// Bytes of row data.
    pub row_bytes: u64,
    /// Free bytes inside the table's pages (reusable by later rows of those pages).
    pub free_bytes: u64,
}

/// Result of [`Database::check_tables`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TablesReport {
    pub tables: u32,
    pub rows: u64,
    /// Table and catalog pages reachable from the catalog.
    pub pages_in_use: u32,
    /// Table, catalog or index pages that nothing reaches. REINDEX of a damaged index,
    /// or a crash in a file before format 3, can leave these behind; they do not
    /// damage the data that is reachable, but their space is not reused.
    pub unreachable_pages: u32,
    pub indexes: u32,
    pub index_entries: u64,
}

impl Database {
    /// Creates a new database file. Fails if it exists.
    pub fn create(path: impl AsRef<Path>) -> Result<Database> {
        Database::create_with_cache(path, DEFAULT_CACHE_PAGES)
    }

    pub fn create_with_cache(path: impl AsRef<Path>, cache_pages: usize) -> Result<Database> {
        Database::create_in(&OsFs, path.as_ref(), cache_pages)
    }

    /// Creates a database on any file system (the crash tests use a simulated disk).
    pub fn create_in(fs: &dyn FileSystem, path: &Path, cache_pages: usize) -> Result<Database> {
        let mut pool = BufferPool::create_in(fs, path, cache_pages)?;
        let catalog = Catalog::load(&mut pool)?;
        Ok(Database::new(pool, catalog))
    }

    pub(crate) fn new(mut pool: BufferPool, catalog: Catalog) -> Database {
        // A change outside a transaction is a bug here: make it an error.
        pool.set_explicit_transactions(true);
        Database {
            pool,
            catalog,
            saved_catalog: None,
            statement_catalog: None,
            watch: Watch::default(),
            pause: None,
            reading: None,
        }
    }

    /// Stands in for a database that was handed on: everything it is asked fails.
    fn hollow() -> Database {
        Database::new(BufferPool::hollow(), Catalog::default())
    }

    /// Whether the statement that had this database lost it while it paused.
    pub fn is_lost(&self) -> bool {
        self.pool.capacity() == 0
    }

    /// Pages put aside for the statement that is running, because others changed them in
    /// its pauses.
    pub fn kept_pages(&self) -> usize {
        self.pool.kept_pages()
    }

    /// How statements inside [`Database::read_committed`] let others go on; `None` for
    /// not at all.
    pub fn set_pause(&mut self, pause: Option<Box<dyn Pause>>) {
        self.pause = pause;
    }

    /// For the loops of statements: fails if the statement must stop, and lets others go
    /// on if it is time to.
    #[inline]
    pub(crate) fn check(&mut self) -> Result<()> {
        if self.watch.looked()? && self.pause.is_some() {
            self.pause_if_due()?;
        }
        Ok(())
    }

    #[inline(never)]
    fn pause_if_due(&mut self) -> Result<()> {
        if self.reading.is_none() || self.pool.kept_pages() >= MAX_KEPT_PAGES {
            return Ok(());
        }
        let Some(mut pause) = self.pause.take() else {
            return Ok(());
        };
        if !pause.due() {
            self.pause = Some(pause);
            return Ok(());
        }
        // Leave everything as if this statement were not there.
        let mut watch = std::mem::take(&mut self.watch);
        let (catalog, view) = match self.reading.take() {
            Some(Reading::View(others)) => {
                let own = std::mem::replace(&mut self.catalog, others);
                (own, self.pool.set_view(None))
            }
            Some(Reading::LastCommit(Some(working))) => {
                let committed = std::mem::replace(&mut self.catalog, working);
                self.saved_catalog = Some(committed.clone());
                (committed, Some(self.pool.open_view()))
            }
            _ => (self.catalog.clone(), Some(self.pool.open_view())),
        };
        self.pool.set_committed_view(false);
        let started = std::time::Instant::now();
        let mut db = pause.pause(std::mem::replace(self, Database::hollow()))?;
        watch.extend(started.elapsed());
        let others = std::mem::replace(&mut db.catalog, catalog);
        db.reading = Some(Reading::View(others));
        db.pool.set_view(view);
        db.pool.set_committed_view(true);
        db.watch = watch;
        db.pause = Some(pause);
        *self = db;
        Ok(())
    }

    /// The file format version of the open file.
    pub fn format_version(&self) -> u32 {
        self.pool.header().format_version
    }

    /// Opens an existing database file and reads its catalog.
    pub fn open(path: impl AsRef<Path>) -> Result<Database> {
        Database::open_with_cache(path, DEFAULT_CACHE_PAGES)
    }

    pub fn open_with_cache(path: impl AsRef<Path>, cache_pages: usize) -> Result<Database> {
        Database::open_in(&OsFs, path.as_ref(), cache_pages)
    }

    /// Opens a database on any file system, recovering it from its log if needed.
    pub fn open_in(fs: &dyn FileSystem, path: &Path, cache_pages: usize) -> Result<Database> {
        let mut pool = BufferPool::open_in(fs, path, cache_pages)?;
        let catalog = Catalog::load(&mut pool)?;
        let db = Database::new(pool, catalog);
        db.check_primary_indexes()?;
        Ok(db)
    }

    /// Opens a database without writing anything to it or its log (decision D8):
    /// committed transactions still in the log are applied in memory only. Files of
    /// older formats open too. Every change is refused.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Database> {
        Database::open_read_only_in(&OsFs, path.as_ref(), DEFAULT_CACHE_PAGES)
    }

    pub fn open_read_only_in(
        fs: &dyn FileSystem,
        path: &Path,
        cache_pages: usize,
    ) -> Result<Database> {
        let mut pool = BufferPool::open_read_only_in(fs, path, cache_pages)?;
        let catalog = Catalog::load(&mut pool)?;
        let db = Database::new(pool, catalog);
        db.check_primary_indexes()?;
        Ok(db)
    }

    /// Starts a transaction: the changes of every call until [`Database::commit`] are
    /// kept or lost together. One transaction at a time.
    pub fn begin(&mut self) -> Result<()> {
        self.pool.begin()?;
        self.saved_catalog = Some(self.catalog.clone());
        Ok(())
    }

    /// Commits the open transaction: when this returns `Ok`, its changes survive a
    /// crash. If it fails, the transaction's changes are gone.
    pub fn commit(&mut self) -> Result<()> {
        if self.pool.in_committed_view() {
            return Err(committed_view_error());
        }
        self.statement_catalog = None;
        let saved = self.saved_catalog.take();
        if let Err(e) = self.pool.commit() {
            if let Some(catalog) = saved {
                self.catalog = catalog;
            }
            return Err(e);
        }
        Ok(())
    }

    /// Drops the open transaction's changes, if one is open.
    pub fn rollback(&mut self) {
        if self.pool.in_committed_view() {
            return;
        }
        self.pool.rollback();
        self.statement_catalog = None;
        if let Some(catalog) = self.saved_catalog.take() {
            self.catalog = catalog;
        }
    }

    /// Whether a transaction is open.
    pub fn in_transaction(&self) -> bool {
        self.pool.in_transaction()
    }

    /// Runs `f` as one statement: inside the open transaction, where a failure undoes
    /// what `f` changed and leaves the transaction open (Phase 7 §6), or as a
    /// transaction of its own. Calls nested inside `f` join its statement.
    pub fn atomic<R>(&mut self, f: impl FnOnce(&mut Database) -> Result<R>) -> Result<R> {
        if self.pool.in_committed_view() {
            return Err(committed_view_error());
        }
        if self.pool.in_transaction() {
            if self.pool.statement_marked() {
                return f(self);
            }
            self.pool.mark_statement()?;
            self.statement_catalog = Some(self.catalog.clone());
            return match f(self) {
                Ok(r) => {
                    self.pool.release_statement();
                    self.statement_catalog = None;
                    Ok(r)
                }
                Err(e) => {
                    self.pool.undo_statement();
                    if let Some(catalog) = self.statement_catalog.take() {
                        self.catalog = catalog;
                    }
                    Err(e)
                }
            };
        }
        self.begin()?;
        match f(self) {
            Ok(r) => {
                self.commit()?;
                Ok(r)
            }
            Err(e) => {
                self.rollback();
                Err(e)
            }
        }
    }

    /// Runs `f` seeing only committed data: the pages, page 0 and catalog as the last
    /// commit left them, as if no transaction were open. Every change inside `f` is
    /// refused, with or without an open transaction. This is how a session that is
    /// not the writer reads while another session's transaction is open (Phase 7 §3).
    pub fn read_committed<R>(&mut self, f: impl FnOnce(&mut Database) -> R) -> R {
        if self.pool.in_committed_view() {
            return f(self);
        }
        let working = self.pool.in_transaction().then(|| {
            let committed = self
                .saved_catalog
                .take()
                .expect("an open transaction keeps the committed catalog");
            std::mem::replace(&mut self.catalog, committed)
        });
        self.reading = Some(Reading::LastCommit(working));
        self.pool.set_committed_view(true);
        let result = f(self);
        self.pool.set_committed_view(false);
        match self.reading.take() {
            Some(Reading::LastCommit(Some(working))) => {
                let committed = std::mem::replace(&mut self.catalog, working);
                self.saved_catalog = Some(committed);
            }
            Some(Reading::View(others)) => {
                self.catalog = others;
                self.pool.set_view(None);
            }
            // No transaction was open; or the database was lost in a pause.
            _ => {}
        }
        result
    }

    /// What the calls from now on look at to know whether they must stop; the default
    /// watch never stops them. A stopped call fails with [`Error::Stopped`] and is
    /// undone like any failed one. COMMIT and ROLLBACK do not look at it.
    pub fn set_watch(&mut self, watch: Watch) {
        self.watch = watch;
    }

    /// Fails if the running statement must stop. For loops that do not read rows from
    /// the database: scans and changes check by themselves.
    #[inline]
    pub fn check_stop(&mut self) -> Result<()> {
        self.check()
    }

    /// Changes the most pages one transaction may change (default 16,384, 64 MiB).
    pub fn set_max_transaction_pages(&mut self, pages: usize) {
        self.pool.set_max_transaction_pages(pages);
    }

    /// What the log held when the file was opened (transactions replayed, bytes of
    /// an unfinished transaction ignored).
    pub fn log_report(&self) -> &LogReport {
        self.pool.log_report()
    }

    /// The database header: page count, free list, catalog root, database id.
    pub fn header(&self) -> &DatabaseHeader {
        self.pool.header()
    }

    /// Creates a table. A table with a PRIMARY KEY also gets its PRIMARY KEY index,
    /// named `<table>_pkey`.
    pub fn create_table(&mut self, name: &str, columns: Vec<Column>) -> Result<TableId> {
        self.atomic(|db| db.create_table_now(name, columns))
    }

    fn create_table_now(&mut self, name: &str, columns: Vec<Column>) -> Result<TableId> {
        let has_pk = columns.iter().any(|c| c.primary_key);
        if let (true, Ok(table)) = (has_pk, normalize_name(name, "table")) {
            let pk_name = primary_key_index_name(&table);
            if self.catalog.index(&pk_name).is_ok() {
                return Err(Error::InvalidInput(format!(
                    "cannot create table {table}: its PRIMARY KEY index would be named \
                     {pk_name}, and an index of that name exists"
                )));
            }
        }
        let id = self.catalog.create_table(&mut self.pool, name, columns)?;
        let info = self
            .catalog
            .tables()
            .find(|t| t.schema.id == id)
            .cloned()
            .expect("just created");
        if let Some(pk) = info.schema.primary_key() {
            let pk_name = primary_key_index_name(&info.schema.name);
            if let Err(e) = self.add_index(pk_name, &info, vec![pk], IndexKind::PRIMARY) {
                self.catalog.drop_table(&mut self.pool, &info.schema.name)?;
                return Err(e);
            }
        }
        Ok(id)
    }

    /// Drops a table with its indexes and frees all their pages.
    pub fn drop_table(&mut self, name: &str) -> Result<()> {
        self.atomic(|db| db.drop_table_now(name))
    }

    fn drop_table_now(&mut self, name: &str) -> Result<()> {
        let id = self.catalog.get(name)?.schema.id;
        self.drop_indexes_of(id)?;
        self.catalog.drop_table(&mut self.pool, name)
    }

    /// Adds a nullable column at the end of a table. Existing rows read it as NULL;
    /// new rows must give a value (or NULL) for it. NOT NULL and PRIMARY KEY columns
    /// cannot be added yet (they need DEFAULT values, a later phase).
    pub fn add_column(&mut self, table: &str, column: Column) -> Result<()> {
        self.atomic(|db| db.add_column_now(table, column))
    }

    fn add_column_now(&mut self, table: &str, column: Column) -> Result<()> {
        self.catalog.add_column(&mut self.pool, table, column)
    }

    pub fn table(&self, name: &str) -> Result<&TableSchema> {
        Ok(&self.catalog.get(name)?.schema)
    }

    /// All tables, sorted by name.
    pub fn tables(&self) -> Vec<&TableSchema> {
        self.catalog.tables().map(|t| &t.schema).collect()
    }

    /// Adds a row and returns its row id. Every index of the table gets the row's
    /// entry; a unique index (the PRIMARY KEY's among them) refuses a key another row
    /// has, before anything is written.
    pub fn insert(&mut self, table: &str, values: Vec<Value>) -> Result<RowId> {
        self.atomic(|db| db.insert_now(table, values))
    }

    fn insert_now(&mut self, table: &str, values: Vec<Value>) -> Result<RowId> {
        self.watch.check()?;
        let info = self.catalog.get(table)?.clone();
        info.schema.check_row(&values)?;
        let rec = encode_row(&values)?;
        let indexes = self.catalog.table_indexes(info.schema.id);
        let keys = self.keys_for(&indexes, &values, true)?;
        self.check_unique(&info, &indexes, &keys, &values, None, None)?;
        let chain = Chain::table(info.schema.id);
        let (rid, new_last) = chain.insert(&mut self.pool, info.last_page, &rec)?;
        if new_last != info.last_page {
            self.catalog
                .set_last_page(&mut self.pool, &info.schema.name, new_last)?;
        }
        for (index, keys) in indexes.iter().zip(&keys) {
            self.add_entries(index, keys, rid)?;
        }
        Ok(rid)
    }

    /// The row at `rid`, or `None` if there is no such row: it was deleted, or its slot
    /// now holds a newer row (the generation in `rid` no longer matches).
    pub fn get(&mut self, table: &str, rid: RowId) -> Result<Option<Row>> {
        let info = self.catalog.get(table)?;
        let (id, types) = (info.schema.id, info.schema.column_types());
        match Chain::table(id).get(&mut self.pool, rid)? {
            Some(bytes) => Ok(Some(decode_row(&bytes, &types)?)),
            None => Ok(None),
        }
    }

    /// Replaces the row at `rid`. Returns the row's id afterwards, which differs from
    /// `rid` if the row had to move to another page (decision D2: use the returned id
    /// from now on; `rid` then finds nothing). Returns `None` if there is no such row.
    pub fn update(&mut self, table: &str, rid: RowId, values: Vec<Value>) -> Result<Option<RowId>> {
        self.atomic(|db| db.update_now(table, rid, values))
    }

    fn update_now(&mut self, table: &str, rid: RowId, values: Vec<Value>) -> Result<Option<RowId>> {
        let info = self.catalog.get(table)?.clone();
        info.schema.check_row(&values)?;
        let rec = encode_row(&values)?;
        let chain = Chain::table(info.schema.id);
        let Some(old) = chain.get(&mut self.pool, rid)? else {
            return Ok(None);
        };
        let old_row = decode_row(&old, &info.schema.column_types())?;
        let indexes = self.catalog.table_indexes(info.schema.id);
        let old_keys = self.keys_for(&indexes, &old_row, false)?;
        let new_keys = self.keys_for(&indexes, &values, true)?;
        self.check_unique(
            &info,
            &indexes,
            &new_keys,
            &values,
            Some(rid),
            Some(&old_keys),
        )?;
        let Some((new_rid, new_last)) = chain.update(&mut self.pool, info.last_page, rid, &rec)?
        else {
            return Ok(None);
        };
        if new_last != info.last_page {
            self.catalog
                .set_last_page(&mut self.pool, &info.schema.name, new_last)?;
        }
        // An entry changes when the key changes, or when the row moved (new row id).
        for (i, index) in indexes.iter().enumerate() {
            let keys = (&old_keys[i][..], &new_keys[i][..]);
            self.remove_old_entries(&info, index, keys, rid)?;
            self.add_new_entries(&info, index, keys, (rid, new_rid))?;
        }
        Ok(Some(new_rid))
    }

    /// Replaces several rows of `table` as one statement. Unique keys are checked
    /// against the rows as they are after the whole change, so keys may move between
    /// the rows (`SET id = id + 1`, or a swap; Phase 7 D7): first the index entries
    /// whose key changes are removed for every row, then each row is written and its
    /// new entries added, each new unique key checked at that point. Returns each
    /// row's id afterwards (see [`Database::update`]), or `None` for a row that does
    /// not exist. Each row id may appear once.
    pub fn update_rows(
        &mut self,
        table: &str,
        rows: Vec<(RowId, Vec<Value>)>,
    ) -> Result<Vec<Option<RowId>>> {
        self.atomic(|db| db.update_rows_now(table, rows))
    }

    fn update_rows_now(
        &mut self,
        table: &str,
        rows: Vec<(RowId, Vec<Value>)>,
    ) -> Result<Vec<Option<RowId>>> {
        let info = self.catalog.get(table)?.clone();
        let chain = Chain::table(info.schema.id);
        let indexes = self.catalog.table_indexes(info.schema.id);
        let mut seen = HashSet::new();
        // 1. Read every old row; remove the entries whose key changes.
        let mut work = Vec::with_capacity(rows.len());
        for (rid, values) in rows {
            self.watch.check()?;
            if !seen.insert(rid) {
                return Err(Error::InvalidInput(format!("row {rid} is given twice")));
            }
            info.schema.check_row(&values)?;
            let Some(old) = chain.get(&mut self.pool, rid)? else {
                work.push(None);
                continue;
            };
            let old_row = decode_row(&old, &info.schema.column_types())?;
            let old_keys = self.keys_for(&indexes, &old_row, false)?;
            let new_keys = self.keys_for(&indexes, &values, true)?;
            for (i, index) in indexes.iter().enumerate() {
                self.remove_old_entries(&info, index, (&old_keys[i], &new_keys[i]), rid)?;
            }
            work.push(Some((rid, values, old_keys, new_keys)));
        }
        // 2. Write each row and add its entries.
        let mut results = Vec::with_capacity(work.len());
        for item in work {
            self.watch.check()?;
            let Some((rid, values, old_keys, new_keys)) = item else {
                results.push(None);
                continue;
            };
            self.check_unique(
                &info,
                &indexes,
                &new_keys,
                &values,
                Some(rid),
                Some(&old_keys),
            )?;
            let last_page = self.catalog.get(table)?.last_page;
            let rec = encode_row(&values)?;
            let Some((new_rid, new_last)) = chain.update(&mut self.pool, last_page, rid, &rec)?
            else {
                return Err(Error::Corrupt(format!(
                    "row {rid} of {table} disappeared during the update"
                )));
            };
            if new_last != last_page {
                self.catalog
                    .set_last_page(&mut self.pool, &info.schema.name, new_last)?;
            }
            for (i, index) in indexes.iter().enumerate() {
                let keys = (&old_keys[i][..], &new_keys[i][..]);
                self.add_new_entries(&info, index, keys, (rid, new_rid))?;
            }
            results.push(Some(new_rid));
        }
        Ok(results)
    }

    /// Deletes the row at `rid` and its index entries. Returns `false` if there was no
    /// such row.
    pub fn delete(&mut self, table: &str, rid: RowId) -> Result<bool> {
        self.atomic(|db| db.delete_now(table, rid))
    }

    fn delete_now(&mut self, table: &str, rid: RowId) -> Result<bool> {
        self.watch.check()?;
        let info = self.catalog.get(table)?.clone();
        let chain = Chain::table(info.schema.id);
        let Some(old) = chain.get(&mut self.pool, rid)? else {
            return Ok(false);
        };
        let old_row = decode_row(&old, &info.schema.column_types())?;
        let indexes = self.catalog.table_indexes(info.schema.id);
        let keys = self.keys_for(&indexes, &old_row, false)?;
        if !chain.delete(&mut self.pool, rid)? {
            return Ok(false);
        }
        for (index, keys) in indexes.iter().zip(&keys) {
            self.remove_entries(&info, index, keys, rid)?;
        }
        Ok(true)
    }

    /// The row id of the row whose primary key is `key`, if any: one lookup in the
    /// PRIMARY KEY index.
    pub fn find_by_primary_key(&mut self, table: &str, key: &Value) -> Result<Option<RowId>> {
        let info = self.catalog.get(table)?.clone();
        let pk = info.schema.primary_key().ok_or_else(|| {
            Error::InvalidInput(format!("table {} has no PRIMARY KEY", info.schema.name))
        })?;
        if key.data_type() != Some(info.schema.columns[pk].data_type) {
            return Ok(None); // NULL, or another type: no row has it.
        }
        let index = self
            .catalog
            .table_indexes(info.schema.id)
            .into_iter()
            .find(|i| i.primary)
            .ok_or_else(|| {
                Error::Corrupt(format!(
                    "table {} has no PRIMARY KEY index",
                    info.schema.name
                ))
            })?;
        self.find_key_owner(&index, &encode_key(std::slice::from_ref(key)), None)
    }

    /// Starts a scan over all rows of a table. Call [`TableScan::next`] repeatedly.
    pub fn scan(&self, table: &str) -> Result<TableScan> {
        let info: &TableInfo = self.catalog.get(table)?;
        Ok(TableScan {
            table: info.schema.name.clone(),
            id: info.schema.id,
            cursor: Cursor::new(Chain::table(info.schema.id), info.first_page),
        })
    }

    /// Pages, rows and space of one table, counted by walking its pages.
    pub fn table_stats(&mut self, table: &str) -> Result<TableStats> {
        let info = self.catalog.get(table)?.clone();
        let mut stats = TableStats::default();
        Chain::table(info.schema.id).walk(&mut self.pool, info.first_page, |_, h, _| {
            stats.pages += 1;
            stats.rows += h.live_records as u64;
            stats.row_bytes += h.live_bytes as u64;
            stats.free_bytes += h.total_free() as u64;
            Ok(true)
        })?;
        Ok(stats)
    }

    /// Checks every table thoroughly: each chain (page types, owners, slotted-page
    /// structure, no loops, no page in two chains, the catalog's last page is the real
    /// end), every row (decodes against the schema, NOT NULL, unique primary keys),
    /// every index (tree structure, entries equal to the table's rows, uniqueness),
    /// and counts table, catalog and index pages nothing reaches. Returns `Corrupt`
    /// at the first problem.
    pub fn check_tables(&mut self) -> Result<TablesReport> {
        let mut report = TablesReport::default();
        let mut used: HashSet<u32> = HashSet::new();
        let mut claim = |page: u32, what: &str| -> Result<()> {
            if used.insert(page) {
                Ok(())
            } else {
                Err(Error::Corrupt(format!(
                    "page {page} of {what} also belongs to another chain"
                )))
            }
        };
        if let Some(root) = self.pool.header().catalog_root {
            for page in Chain::CATALOG.pages(&mut self.pool, root)? {
                claim(page.0, "the catalog")?;
            }
        }
        let tables: Vec<TableInfo> = self.catalog.tables().cloned().collect();
        for info in &tables {
            let name = &info.schema.name;
            let corrupt = |msg: String| Error::Corrupt(format!("table {name}: {msg}"));
            let chain = Chain::table(info.schema.id);
            let pages = chain.pages(&mut self.pool, info.first_page)?;
            if pages.last() != Some(&info.last_page) {
                return Err(corrupt(format!(
                    "the catalog says the last page is {}, but the chain ends at {}",
                    info.last_page,
                    pages.last().map_or(0, |p| p.0)
                )));
            }
            for page in &pages {
                claim(page.0, name)?;
            }
            let types = info.schema.column_types();
            let pk = info.schema.primary_key();
            let mut keys = HashSet::new();
            let mut rows = 0u64;
            chain.for_each_record(&mut self.pool, info.first_page, |rid, rec| {
                rows += 1;
                let row =
                    decode_row(rec, &types).map_err(|e| corrupt(format!("row {rid}: {e}")))?;
                info.schema
                    .check_row(&row)
                    .map_err(|e| corrupt(format!("row {rid}: {e}")))?;
                if let Some(pk) = pk {
                    if !keys.insert(key_bytes(&row[pk])) {
                        return Err(corrupt(format!(
                            "row {rid}: duplicate PRIMARY KEY {}",
                            row[pk]
                        )));
                    }
                }
                Ok(true)
            })?;
            report.tables += 1;
            report.rows += rows;
        }
        let indexes: Vec<IndexInfo> = self.catalog.indexes().cloned().collect();
        for index in &indexes {
            let info = tables
                .iter()
                .find(|t| t.schema.id == index.table)
                .ok_or_else(|| Error::Corrupt(format!("index {} has no table", index.name)))?;
            let (pages, entries) = self.check_index(index, info)?;
            for page in pages {
                claim(page.0, &format!("index {}", index.name))?;
            }
            report.indexes += 1;
            report.index_entries += entries;
        }
        report.pages_in_use = used.len() as u32;
        let storage = self.pool.verify()?;
        let count = |t| storage.pages_by_type.get(&t).copied().unwrap_or(0);
        let chain_pages =
            count(PageType::Table) + count(PageType::Metadata) + count(PageType::Index);
        report.unreachable_pages = chain_pages.saturating_sub(report.pages_in_use);
        Ok(report)
    }

    /// Sizes and counters, for an administrator.
    pub fn facts(&self) -> Facts {
        Facts {
            file_bytes: u64::from(self.pool.committed_page_count()) * PAGE_SIZE as u64,
            log_bytes: self.pool.log_bytes(),
            cache: self.pool.stats(),
            kind: self.header().kind,
            history_id: self.header().history_id,
            last_lsn: self.pool.last_lsn(),
        }
    }

    /// Checks every page of the file (Phase 2 `verify`).
    pub fn verify(&mut self) -> Result<StorageReport> {
        self.pool.verify()
    }

    /// Writes all changes and closes the file, reporting any error. An open
    /// transaction is rolled back.
    pub fn close(self) -> Result<()> {
        self.pool.close()
    }
}

/// A key value as bytes, for duplicate detection in a `HashSet` (`Value` is not
/// `Hash`). Distinct values of one type give distinct bytes.
fn key_bytes(value: &Value) -> Vec<u8> {
    encode_row(std::slice::from_ref(value)).unwrap_or_default()
}

/// A scan over one table. It holds no page between calls, so the database can be used
/// for other work in between. It has no snapshot of its own; what a
/// scan sees of changes made while it runs is documented on [`Cursor`] (in short:
/// the rows of a page are those it had when the scan reached it, and a row moved by an
/// update can be returned twice). Code that updates rows while
/// scanning should first collect the row ids, then update.
///
/// After the table is dropped, `next` returns an error, also if a new table with the
/// same name was created in between.
pub struct TableScan {
    table: String,
    id: TableId,
    cursor: Cursor,
}

impl TableScan {
    /// The next row, or `None` when the scan is finished.
    pub fn next(&mut self, db: &mut Database) -> Result<Option<(RowId, Row)>> {
        db.check()?;
        // Types are read on every call, so a column added during the scan is included.
        let types: Vec<DataType> = match db.catalog.get(&self.table) {
            Ok(info) if info.schema.id == self.id => info.schema.column_types(),
            _ => {
                return Err(Error::InvalidInput(format!(
                    "table {} was dropped during the scan",
                    self.table
                )))
            }
        };
        match self.cursor.next(&mut db.pool)? {
            Some((rid, bytes)) => Ok(Some((rid, decode_row(&bytes, &types)?))),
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

    fn user(id: i64, name: &str) -> Row {
        vec![id.into(), name.into(), Value::Null]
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
    fn every_call_that_goes_over_rows_can_be_stopped() {
        let dir = TempDir::new();
        let mut db = Database::create(dir.file("a.rdb")).unwrap();
        // No index: nothing but the rows themselves to go over.
        db.create_table("t", vec![Column::new("n", DataType::Integer)])
            .unwrap();
        let ids: Vec<RowId> = (0..100)
            .map(|n| db.insert("t", vec![n.into()]).unwrap())
            .collect();
        let before = all_rows(&mut db, "t");
        let mut stops = |what: &str, call: &mut dyn FnMut(&mut Database) -> Result<()>| {
            db.set_watch(Watch::new(None, Some(std::time::Duration::ZERO)));
            let result = call(&mut db);
            assert!(
                matches!(result, Err(Error::Stopped(_))),
                "{what}: {result:?}"
            );
            db.set_watch(Watch::default());
            assert_eq!(all_rows(&mut db, "t"), before, "{what}");
        };
        stops("insert", &mut |db| db.insert("t", vec![1.into()]).map(drop));
        stops("update", &mut |db| {
            db.update_rows("t", vec![(ids[0], vec![5.into()])])
                .map(drop)
        });
        stops("delete", &mut |db| db.delete("t", ids[0]).map(drop));
        stops("analyze", &mut |db| db.analyze(None).map(drop));
        stops("create index", &mut |db| {
            db.create_index("i", "t", &["n"], false)
        });
        stops("scan", &mut |db| db.scan("t")?.next(db).map(drop));
        db.check_tables().unwrap();
    }

    #[test]
    fn invalid_rows_are_refused_and_change_nothing() {
        let dir = TempDir::new();
        let mut db = Database::create(dir.file("a.rdb")).unwrap();
        db.create_table("users", users_columns()).unwrap();
        let rid = db.insert("users", user(1, "Ada")).unwrap();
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
    fn duplicate_primary_keys_are_refused() {
        // Decision D1, revised 2026-12-06: enforced in Phase 3 by a table scan.
        let dir = TempDir::new();
        let mut db = Database::create(dir.file("a.rdb")).unwrap();
        db.create_table("users", users_columns()).unwrap();
        let a = db.insert("users", user(1, "a")).unwrap();
        let b = db.insert("users", user(2, "b")).unwrap();

        let err = db.insert("users", user(1, "again")).unwrap_err();
        assert!(matches!(err, Error::Constraint(_)), "{err}");
        assert!(
            err.to_string()
                .contains("duplicate PRIMARY KEY users.id = 1"),
            "{err}"
        );
        // Changing b's key to a's is refused; keeping or changing to a free key works.
        let err = db.update("users", b, user(1, "b")).unwrap_err();
        assert!(matches!(err, Error::Constraint(_)), "{err}");
        let b = db.update("users", b, user(2, "b2")).unwrap().unwrap();
        let b = db.update("users", b, user(3, "b3")).unwrap().unwrap();
        assert_eq!(db.find_by_primary_key("users", &3.into()).unwrap(), Some(b));
        assert_eq!(db.find_by_primary_key("users", &2.into()).unwrap(), None);
        // A deleted row's key can be used again.
        assert!(db.delete("users", a).unwrap());
        let a2 = db.insert("users", user(1, "a2")).unwrap();
        assert_eq!(
            db.find_by_primary_key("users", &1.into()).unwrap(),
            Some(a2)
        );
        assert_eq!(all_rows(&mut db, "users").len(), 2);
        // NULL keys are still refused (NOT NULL); tables without a key say so.
        let err = db
            .insert("users", vec![Value::Null, "x".into(), Value::Null])
            .unwrap_err();
        assert!(matches!(err, Error::Constraint(_)), "{err}");
        // A refused change changes nothing.
        assert_eq!(all_rows(&mut db, "users").len(), 2);
        db.create_table("log", vec![Column::new("x", DataType::Integer)])
            .unwrap();
        db.insert("log", vec![1.into()]).unwrap();
        db.insert("log", vec![1.into()]).unwrap();
        assert!(db.find_by_primary_key("log", &1.into()).is_err());
    }

    #[test]
    fn text_primary_keys_are_compared_exactly() {
        let dir = TempDir::new();
        let mut db = Database::create(dir.file("a.rdb")).unwrap();
        db.create_table(
            "tags",
            vec![
                Column::new("name", DataType::Text).primary_key(),
                Column::new("n", DataType::Integer),
            ],
        )
        .unwrap();
        db.insert("tags", vec!["rust".into(), 1.into()]).unwrap();
        db.insert("tags", vec!["Rust".into(), 2.into()]).unwrap();
        db.insert("tags", vec!["rust ".into(), 3.into()]).unwrap();
        assert!(db.insert("tags", vec!["rust".into(), 4.into()]).is_err());
    }

    #[test]
    fn stale_row_ids_find_nothing() {
        let dir = TempDir::new();
        let mut db = Database::create(dir.file("a.rdb")).unwrap();
        db.create_table("users", users_columns()).unwrap();
        let old = db.insert("users", user(1, "a")).unwrap();
        db.delete("users", old).unwrap();
        let new = db.insert("users", user(2, "b")).unwrap();
        assert_eq!((new.page, new.slot), (old.page, old.slot), "slot reused");
        assert_eq!(db.get("users", old).unwrap(), None);
        assert_eq!(db.update("users", old, user(9, "x")).unwrap(), None);
        assert!(!db.delete("users", old).unwrap());
        assert_eq!(db.get("users", new).unwrap(), Some(user(2, "b")));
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
        let cols = || vec![Column::new("x", DataType::Integer)];
        db.create_table("t", cols()).unwrap();
        db.insert("t", vec![1.into()]).unwrap();
        // Dropped, and recreated under the same name.
        let mut scan = db.scan("t").unwrap();
        db.drop_table("t").unwrap();
        db.create_table("t", cols()).unwrap();
        let err = scan.next(&mut db).unwrap_err();
        assert!(err.to_string().contains("dropped during the scan"), "{err}");
        // Dropped and not recreated.
        let mut scan = db.scan("t").unwrap();
        db.drop_table("t").unwrap();
        assert!(scan.next(&mut db).is_err());
    }

    #[test]
    fn scan_during_changes_behaves_as_documented() {
        let dir = TempDir::new();
        let mut db = Database::create_with_cache(dir.file("a.rdb"), 8).unwrap();
        db.create_table(
            "t",
            vec![
                Column::new("n", DataType::Integer),
                Column::new("s", DataType::Text),
            ],
        )
        .unwrap();
        // Two pages of rows.
        let rids: Vec<RowId> = (0..60)
            .map(|n| {
                db.insert("t", vec![n.into(), "x".repeat(100).into()])
                    .unwrap()
            })
            .collect();
        assert_ne!(rids[0].page, rids[59].page);
        let mut scan = db.scan("t").unwrap();
        let (first, _) = scan.next(&mut db).unwrap().unwrap();
        assert_eq!(first, rids[0]);
        // Delete a row of the page being read and one of a page not reached yet;
        // insert a new row; grow row 0 (already seen) so much that it moves to the
        // end of the table.
        db.delete("t", rids[1]).unwrap();
        db.delete("t", rids[59]).unwrap();
        let added = db.insert("t", vec![100.into(), "new".into()]).unwrap();
        let moved = db
            .update("t", rids[0], vec![0.into(), "y".repeat(3000).into()])
            .unwrap()
            .unwrap();
        assert_ne!(moved, rids[0]);
        let mut rest = Vec::new();
        while let Some((rid, _)) = scan.next(&mut db).unwrap() {
            rest.push(rid);
        }
        assert!(
            rest.contains(&rids[1]),
            "its page was read before the delete: returned"
        );
        assert!(
            !rest.contains(&rids[59]),
            "deleted before its page was reached: not returned"
        );
        assert!(rest.contains(&added), "inserted during the scan: returned");
        assert!(
            rest.contains(&moved),
            "moved row: returned again at its new place"
        );
        assert_eq!(rest.len(), 58 + 1 + 1);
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

    #[test]
    fn added_column_reads_as_null_in_old_rows_and_survives_a_restart() {
        let dir = TempDir::new();
        let path = dir.file("a.rdb");
        let (old, new) = {
            let mut db = Database::create(&path).unwrap();
            db.create_table("users", users_columns()).unwrap();
            let old = db.insert("users", user(1, "Ada")).unwrap();
            // A scan started before the change sees the new column too.
            let mut scan = db.scan("users").unwrap();
            db.add_column("users", Column::new("email", DataType::Text))
                .unwrap();
            assert_eq!(scan.next(&mut db).unwrap().unwrap().1.len(), 4);
            assert!(
                db.insert("users", user(2, "Bob")).is_err(),
                "new rows need 4 values"
            );
            let new = db
                .insert(
                    "users",
                    vec![2.into(), "Bob".into(), Value::Null, "b@x".into()],
                )
                .unwrap();
            for (column, expected) in [
                (
                    Column::new("age", DataType::Integer).not_null(),
                    "only nullable",
                ),
                (
                    Column::new("k", DataType::Integer).primary_key(),
                    "only nullable",
                ),
                (Column::new("EMAIL", DataType::Text), "already has a column"),
            ] {
                let err = db.add_column("users", column).unwrap_err();
                assert!(err.to_string().contains(expected), "{err}");
            }
            assert!(db
                .add_column("nope", Column::new("x", DataType::Text))
                .is_err());
            db.close().unwrap();
            (old, new)
        };
        let mut db = Database::open(&path).unwrap();
        assert_eq!(db.table("users").unwrap().columns.len(), 4);
        assert_eq!(
            db.get("users", old).unwrap(),
            Some(vec![1.into(), "Ada".into(), Value::Null, Value::Null])
        );
        assert_eq!(
            db.get("users", new).unwrap().unwrap()[3],
            Value::from("b@x")
        );
        // Updating an old row writes it at full width.
        let old = db
            .update(
                "users",
                old,
                vec![1.into(), "Ada".into(), Value::Null, "a@x".into()],
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            db.get("users", old).unwrap().unwrap()[3],
            Value::from("a@x")
        );
        assert_eq!(db.check_tables().unwrap().rows, 2);
    }

    #[test]
    fn table_stats_count_pages_rows_and_space() {
        let dir = TempDir::new();
        let mut db = Database::create(dir.file("a.rdb")).unwrap();
        db.create_table("t", vec![Column::new("s", DataType::Text)])
            .unwrap();
        let empty = db.table_stats("t").unwrap();
        assert_eq!((empty.pages, empty.rows, empty.row_bytes), (1, 0, 0));
        let mut rids = Vec::new();
        for _ in 0..30 {
            rids.push(db.insert("t", vec!["x".repeat(293).into()]).unwrap());
        }
        // Each row: 2 + 1 + 4 + 293 = 300 bytes; 13 rows (with 8-byte slots) a page.
        let stats = db.table_stats("t").unwrap();
        assert_eq!(stats.rows, 30);
        assert_eq!(stats.row_bytes, 30 * 300);
        assert_eq!(stats.pages, 3);
        db.delete("t", rids[0]).unwrap();
        let after = db.table_stats("t").unwrap();
        assert_eq!(after.rows, 29);
        assert!(after.free_bytes >= stats.free_bytes + 300);
    }

    #[test]
    fn check_tables_passes_on_good_data_and_finds_damage() {
        let dir = TempDir::new();
        let mut db = Database::create(dir.file("a.rdb")).unwrap();
        db.create_table("users", users_columns()).unwrap();
        db.create_table("log", vec![Column::new("s", DataType::Text)])
            .unwrap();
        for i in 0..200 {
            db.insert("users", user(i, "someone")).unwrap();
            db.insert("log", vec!["x".repeat(50).into()]).unwrap();
        }
        let report = db.check_tables().unwrap();
        assert_eq!(report.tables, 2);
        assert_eq!(report.rows, 400);
        assert_eq!(report.unreachable_pages, 0);

        // A page allocated but never linked (what an interrupted insert left before
        // Phase 6) is counted as unreachable, not as damage.
        db.pool.set_explicit_transactions(false);
        Chain::table(99).create_page(&mut db.pool).unwrap();
        assert_eq!(db.check_tables().unwrap().unreachable_pages, 1);

        // Two rows with the same key, written behind the Database API's back.
        let info = db.catalog.get("users").unwrap().clone();
        let rec = encode_row(&user(5, "dup")).unwrap();
        Chain::table(info.schema.id)
            .insert(&mut db.pool, info.last_page, &rec)
            .unwrap();
        let err = db.check_tables().unwrap_err();
        assert!(matches!(err, Error::Corrupt(_)), "{err}");
        assert!(err.to_string().contains("duplicate PRIMARY KEY 5"), "{err}");
    }

    #[test]
    fn check_tables_finds_a_broken_catalog_chain() {
        let dir = TempDir::new();
        let mut db = Database::create(dir.file("a.rdb")).unwrap();
        db.create_table("a", vec![Column::new("x", DataType::Integer)])
            .unwrap();
        let first = db.catalog.get("a").unwrap().first_page;
        // Make the catalog chain run into table a's page.
        db.pool.set_explicit_transactions(false);
        let root = db.pool.header().catalog_root.unwrap();
        db.pool
            .write(root, |p| {
                crate::slotted::set_next(p.content_mut(), Some(first))
            })
            .unwrap();
        let err = db.check_tables().unwrap_err();
        assert!(matches!(err, Error::Corrupt(_)), "{err}");
    }
}
