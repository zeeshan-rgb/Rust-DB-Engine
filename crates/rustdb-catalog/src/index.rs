//! Indexes in the [`Database`] (Phase 5 step 2, docs/phase5/INDEX_DESIGN.md §3, §7,
//! §8, §10).
//!
//! An index entry is the row's key ([`crate::key`]) followed by its row id, so every
//! entry is unique (decision D4). The row id is 10 bytes, big-endian: page u32, slot
//! u16, generation u32.
//!
//! Every insert, update and delete through [`Database`] keeps every index of the table
//! up to date, and checks unique indexes before writing anything. A row and its index
//! entries change in one transaction (Phase 6), so a crash cannot put them out of
//! step. Files damaged otherwise (or by a crash before format 3) are found by
//! `check_tables` and repaired by [`Database::reindex`].

use std::collections::HashSet;
use std::path::Path;

use rustdb_common::{Error, Result, FORMAT_VERSION};
use rustdb_index::{BTree, KeyBound, RangeCursor};
use rustdb_storage::{BufferPool, DiskManager, FileSystem, OsFs, PageId};

use crate::catalog::{primary_key_index_name, Catalog, IndexInfo, TableInfo, MAX_INDEX_COLUMNS};
use crate::database::{Database, DEFAULT_CACHE_PAGES};
use crate::heap::{Chain, RowId};
use crate::key::{check_key_size, encode_key};
use crate::row::decode_row;
use crate::types::{normalize_name, DataType, Row, TableId, Value};
use crate::words::{distinct_words, Term};

const ROW_ID_SIZE: usize = 10;

/// What a new index is for.
#[derive(Clone, Copy)]
pub(crate) struct IndexKind {
    pub unique: bool,
    pub primary: bool,
    pub fulltext: bool,
}

impl IndexKind {
    pub const PRIMARY: IndexKind = IndexKind {
        unique: true,
        primary: true,
        fulltext: false,
    };
}

/// What [`Database::upgrade`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpgradeReport {
    pub from_version: u32,
    pub to_version: u32,
    /// PRIMARY KEY indexes built.
    pub indexes_built: u32,
    /// Rows in the indexed tables.
    pub rows_indexed: u64,
}

pub(crate) fn tree(index: &IndexInfo) -> BTree {
    BTree::open(index.id, index.root)
}

fn key_values(index: &IndexInfo, row: &[Value]) -> Vec<Value> {
    index
        .columns
        .iter()
        .map(|&c| row.get(c).cloned().unwrap_or(Value::Null))
        .collect()
}

/// The row's key in `index`, which is not a full-text index.
pub(crate) fn key_of(index: &IndexInfo, row: &[Value]) -> Vec<u8> {
    encode_key(&key_values(index, row))
}

/// The row's keys in `index`: one, or in a full-text index one for each different word.
/// In order, without repetition.
pub(crate) fn keys_of(index: &IndexInfo, row: &[Value]) -> Vec<Vec<u8>> {
    if !index.fulltext {
        return vec![key_of(index, row)];
    }
    match row.get(index.columns[0]) {
        Some(Value::Text(text)) => distinct_words(text)
            .into_iter()
            .map(|word| encode_key(&[Value::Text(word)]))
            .collect(),
        _ => Vec::new(),
    }
}

/// The keys in `a` that are not in `b`.
fn without(a: &[Vec<u8>], b: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let kept = a.iter().filter(|key| !b.contains(key));
    kept.cloned().collect()
}

fn has_null(index: &IndexInfo, row: &[Value]) -> bool {
    index
        .columns
        .iter()
        .any(|&c| row.get(c).is_none_or(Value::is_null))
}

/// An index entry: the key, then the row id.
pub(crate) fn entry(key: &[u8], rid: RowId) -> Vec<u8> {
    let mut e = Vec::with_capacity(key.len() + ROW_ID_SIZE);
    e.extend_from_slice(key);
    e.extend_from_slice(&rid.page.0.to_be_bytes());
    e.extend_from_slice(&rid.slot.to_be_bytes());
    e.extend_from_slice(&rid.generation.to_be_bytes());
    e
}

/// The row id at the end of an index entry.
pub(crate) fn entry_row_id(index: &str, e: &[u8]) -> Result<RowId> {
    if e.len() <= ROW_ID_SIZE {
        return Err(Error::Corrupt(format!(
            "index {index}: an entry of {} bytes has no room for a key and a row id",
            e.len()
        )));
    }
    let r = &e[e.len() - ROW_ID_SIZE..];
    Ok(RowId {
        page: PageId(u32::from_be_bytes([r[0], r[1], r[2], r[3]])),
        slot: u16::from_be_bytes([r[4], r[5]]),
        generation: u32::from_be_bytes([r[6], r[7], r[8], r[9]]),
    })
}

/// `(name, city) = ('ada', 'oslo')`, or `name = 'ada'` for one column.
fn describe(index: &IndexInfo, info: &TableInfo, row: &[Value]) -> String {
    let names: Vec<&str> = index
        .columns
        .iter()
        .map(|&c| info.schema.columns[c].name.as_str())
        .collect();
    let values: Vec<String> = key_values(index, row)
        .iter()
        .map(Value::to_string)
        .collect();
    if names.len() == 1 {
        format!("{} = {}", names[0], values[0])
    } else {
        format!("({}) = ({})", names.join(", "), values.join(", "))
    }
}

fn duplicate(index: &IndexInfo, info: &TableInfo, row: &[Value], why: &str) -> Error {
    if index.primary {
        let pk = index.columns[0];
        Error::Constraint(format!(
            "duplicate PRIMARY KEY {}.{} = {}: {why}",
            info.schema.name, info.schema.columns[pk].name, row[pk]
        ))
    } else {
        Error::Constraint(format!(
            "duplicate key in unique index {}: {}: {why}",
            index.name,
            describe(index, info, row)
        ))
    }
}

impl IndexInfo {
    /// The key of `row` (a whole row, in table column order) in this index, or `None`
    /// if a key column is NULL: such a key never clashes in a unique index (D5).
    pub fn unique_key(&self, row: &[Value]) -> Option<Vec<u8>> {
        if has_null(self, row) {
            None
        } else {
            Some(key_of(self, row))
        }
    }
}

impl Database {
    /// Refuses `row` if its key in any index of `table` is over the size limit
    /// (D6). Statements check every row with this before they write any.
    pub fn check_index_keys(&self, table: &str, row: &[Value]) -> Result<()> {
        let id = self.catalog.get(table)?.schema.id;
        let indexes = self.catalog.table_indexes(id);
        self.keys_for(&indexes, row, true).map(|_| ())
    }

    /// The row, other than `except`, that has the same key as `row` in the unique
    /// index `index`; `None` if there is none or the key holds a NULL.
    pub fn unique_key_owner(
        &mut self,
        index: &IndexInfo,
        row: &[Value],
        except: Option<RowId>,
    ) -> Result<Option<RowId>> {
        match index.unique_key(row) {
            Some(key) => self.find_key_owner(index, &key, except),
            None => Ok(None),
        }
    }

    /// The error for a key of `row` that `index` already holds, ending with `why`:
    /// "duplicate PRIMARY KEY t.c = v: why" or "duplicate key in unique index x:
    /// c = v: why".
    pub fn duplicate_key_error(&self, index: &IndexInfo, row: &[Value], why: &str) -> Error {
        match self.catalog.tables().find(|t| t.schema.id == index.table) {
            Some(info) => duplicate(index, info, row, why),
            None => Error::Corrupt(format!("index {} has no table", index.name)),
        }
    }

    /// The keys of `row` in each of `indexes` (see [`keys_of`]). With `check`, a key over the size
    /// limit is refused (decision D6).
    pub(crate) fn keys_for(
        &self,
        indexes: &[IndexInfo],
        row: &[Value],
        check: bool,
    ) -> Result<Vec<Vec<Vec<u8>>>> {
        let mut all = Vec::with_capacity(indexes.len());
        for index in indexes {
            let keys = keys_of(index, row);
            if check {
                for key in &keys {
                    check_key_size(key, &format!("index {}", index.name))?;
                }
            }
            all.push(keys);
        }
        Ok(all)
    }

    /// The row, other than `except`, whose key in `index` is `key`.
    pub(crate) fn find_key_owner(
        &mut self,
        index: &IndexInfo,
        key: &[u8],
        except: Option<RowId>,
    ) -> Result<Option<RowId>> {
        let mut cursor = tree(index).range(
            KeyBound::Included(key.to_vec()),
            KeyBound::Included(key.to_vec()),
        );
        while let Some(e) = cursor.next(&mut self.pool)? {
            let rid = entry_row_id(&index.name, &e)?;
            if Some(rid) != except {
                return Ok(Some(rid));
            }
        }
        Ok(None)
    }

    /// Refuses `row` if a unique index already holds its key for another row. With
    /// `old_keys` (an update), only indexes whose key changes are checked.
    pub(crate) fn check_unique(
        &mut self,
        info: &TableInfo,
        indexes: &[IndexInfo],
        keys: &[Vec<Vec<u8>>],
        row: &[Value],
        except: Option<RowId>,
        old_keys: Option<&[Vec<Vec<u8>>]>,
    ) -> Result<()> {
        for (i, index) in indexes.iter().enumerate() {
            if !index.unique || has_null(index, row) {
                continue; // A key with a NULL never conflicts (decision D5).
            }
            if old_keys.is_some_and(|old| old[i] == keys[i]) {
                continue;
            }
            if let Some(other) = self.find_key_owner(index, &keys[i][0], except)? {
                return Err(duplicate(
                    index,
                    info,
                    row,
                    &format!("row {other} already has it"),
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn add_entries(
        &mut self,
        index: &IndexInfo,
        keys: &[Vec<u8>],
        rid: RowId,
    ) -> Result<()> {
        for key in keys {
            if !tree(index).insert(&mut self.pool, &entry(key, rid))? {
                return Err(Error::Corrupt(format!(
                    "index {} already has an entry for row {rid}",
                    index.name
                )));
            }
        }
        Ok(())
    }

    pub(crate) fn remove_entries(
        &mut self,
        info: &TableInfo,
        index: &IndexInfo,
        keys: &[Vec<u8>],
        rid: RowId,
    ) -> Result<()> {
        for key in keys {
            if !tree(index).delete(&mut self.pool, &entry(key, rid))? {
                return Err(Error::Corrupt(format!(
                    "index {} has no entry for row {rid}; run REINDEX {}",
                    index.name, info.schema.name
                )));
            }
        }
        Ok(())
    }

    /// Removes the entries whose key the changed row no longer has.
    pub(crate) fn remove_old_entries(
        &mut self,
        info: &TableInfo,
        index: &IndexInfo,
        (old, new): (&[Vec<u8>], &[Vec<u8>]),
        rid: RowId,
    ) -> Result<()> {
        if old == new {
            return Ok(());
        }
        self.remove_entries(info, index, &without(old, new), rid)
    }

    /// After [`Database::remove_old_entries`] and writing the row: adds the entries of
    /// its new keys, and replaces those it keeps if it moved to another row id.
    pub(crate) fn add_new_entries(
        &mut self,
        info: &TableInfo,
        index: &IndexInfo,
        (old, new): (&[Vec<u8>], &[Vec<u8>]),
        (rid, new_rid): (RowId, RowId),
    ) -> Result<()> {
        if new_rid != rid {
            let kept: Vec<_> = old.iter().filter(|k| new.contains(k)).cloned().collect();
            self.remove_entries(info, index, &kept, rid)?;
            return self.add_entries(index, new, new_rid);
        }
        if old == new {
            return Ok(());
        }
        self.add_entries(index, &without(new, old), new_rid)
    }

    /// All indexes, sorted by name.
    pub fn indexes(&self) -> Vec<&IndexInfo> {
        self.catalog.indexes().collect()
    }

    pub fn index(&self, name: &str) -> Result<&IndexInfo> {
        self.catalog.index(name)
    }

    /// The indexes of one table, sorted by name.
    pub fn table_indexes(&self, table: &str) -> Result<Vec<IndexInfo>> {
        let id = self.catalog.get(table)?.schema.id;
        Ok(self.catalog.table_indexes(id))
    }

    /// Creates an index on `columns` of `table` and fills it from the table's rows. A
    /// unique index is refused if two rows already share a key (rows whose key holds
    /// a NULL never do). If it is refused, nothing is left behind.
    pub fn create_index(
        &mut self,
        name: &str,
        table: &str,
        columns: &[&str],
        unique: bool,
    ) -> Result<()> {
        self.atomic(|db| db.create_index_now(name, table, columns, unique, false))
    }

    /// Creates a full-text index on one TEXT column (docs/phase13/ADVANCED_DESIGN.md §4).
    pub fn create_fulltext_index(&mut self, name: &str, table: &str, column: &str) -> Result<()> {
        self.atomic(|db| db.create_index_now(name, table, &[column], false, true))
    }

    fn create_index_now(
        &mut self,
        name: &str,
        table: &str,
        columns: &[&str],
        unique: bool,
        fulltext: bool,
    ) -> Result<()> {
        let name = normalize_name(name, "index")?;
        if self.catalog.index(&name).is_ok() {
            return Err(Error::InvalidInput(format!("index {name} already exists")));
        }
        let info = self.catalog.get(table)?.clone();
        if columns.is_empty() || columns.len() > MAX_INDEX_COLUMNS {
            return Err(Error::InvalidInput(format!(
                "an index has 1 to {MAX_INDEX_COLUMNS} columns, not {}",
                columns.len()
            )));
        }
        let mut positions = Vec::with_capacity(columns.len());
        for column in columns {
            let c = info.schema.column_index(column).ok_or_else(|| {
                Error::InvalidInput(format!(
                    "table {} has no column named {column}",
                    info.schema.name
                ))
            })?;
            if positions.contains(&c) {
                return Err(Error::InvalidInput(format!(
                    "column {} is listed twice in index {name}",
                    info.schema.columns[c].name
                )));
            }
            let c_type = info.schema.columns[c].data_type;
            if fulltext && c_type != DataType::Text {
                return Err(Error::InvalidInput(format!(
                    "a FULLTEXT index needs a TEXT column, but {column} is {c_type}"
                )));
            }
            if !c_type.is_comparable() {
                return Err(Error::InvalidInput(format!(
                    "column {column} cannot be indexed: a {c_type} has no order"
                )));
            }
            positions.push(c);
        }
        let kind = IndexKind {
            unique,
            fulltext,
            primary: false,
        };
        self.add_index(name, &info, positions, kind)
    }

    /// Builds an index's tree from the table's rows, then writes its catalog record.
    pub(crate) fn add_index(
        &mut self,
        name: String,
        info: &TableInfo,
        columns: Vec<usize>,
        kind: IndexKind,
    ) -> Result<()> {
        let mut index = IndexInfo {
            id: self.catalog.take_id()?,
            name,
            table: info.schema.id,
            root: PageId(0),
            unique: kind.unique,
            primary: kind.primary,
            fulltext: kind.fulltext,
            columns,
            catalog_rid: RowId {
                page: PageId(0),
                slot: 0,
                generation: 0,
            },
        };
        let built = self.build_tree(&index, info, "create")?;
        index.root = built.root();
        if let Err(e) = self.catalog.add_index(&mut self.pool, index) {
            built.free_all(&mut self.pool)?;
            return Err(e);
        }
        Ok(())
    }

    /// Reads every row of the table and builds a new tree for `index` (decision D3:
    /// sorted entries, then [`BTree::build`]). Checks key sizes and, for a unique
    /// index, that no two rows share a key. `doing` names the operation for messages.
    fn build_tree(&mut self, index: &IndexInfo, info: &TableInfo, doing: &str) -> Result<BTree> {
        let rows = self.read_rows(info)?;
        let mut keyed = Vec::with_capacity(rows.len());
        for (rid, row) in &rows {
            self.watch.check()?;
            for key in keys_of(index, row) {
                check_key_size(&key, &format!("index {} (row {rid})", index.name)).map_err(
                    |e| Error::InvalidInput(format!("cannot {doing} index {}: {e}", index.name)),
                )?;
                keyed.push((key, *rid, has_null(index, row), row));
            }
        }
        keyed.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        if index.unique {
            for pair in keyed.windows(2) {
                let (a, b) = (&pair[0], &pair[1]);
                if a.0 == b.0 && !a.2 {
                    return Err(Error::Constraint(format!(
                        "cannot {doing} unique index {}: rows {} and {} both have {}",
                        index.name,
                        a.1,
                        b.1,
                        describe(index, info, a.3)
                    )));
                }
            }
        }
        let entries = keyed.iter().map(|(k, rid, _, _)| entry(k, *rid)).collect();
        BTree::build(&mut self.pool, index.id, entries)
    }

    /// Every row of a table with its row id.
    fn read_rows(&mut self, info: &TableInfo) -> Result<Vec<(RowId, Row)>> {
        let types = info.schema.column_types();
        let mut rows = Vec::new();
        let watch = &mut self.watch;
        Chain::table(info.schema.id).for_each_record(
            &mut self.pool,
            info.first_page,
            |rid, rec| {
                watch.check()?;
                rows.push((rid, decode_row(rec, &types)?));
                Ok(true)
            },
        )?;
        Ok(rows)
    }

    /// Drops an index and frees its pages. A PRIMARY KEY index is dropped only with
    /// its table.
    pub fn drop_index(&mut self, name: &str) -> Result<()> {
        self.atomic(|db| db.drop_index_now(name))
    }

    fn drop_index_now(&mut self, name: &str) -> Result<()> {
        let index = self.catalog.index(name)?.clone();
        if index.primary {
            return Err(Error::InvalidInput(format!(
                "index {} belongs to the PRIMARY KEY of its table and is dropped with the table",
                index.name
            )));
        }
        // Record first, then the pages (one transaction).
        self.catalog.remove_index(&mut self.pool, &index.name)?;
        tree(&index).free_all(&mut self.pool)
    }

    /// Drops every index of a table, the PRIMARY KEY index included (DROP TABLE).
    pub(crate) fn drop_indexes_of(&mut self, table: TableId) -> Result<()> {
        for index in self.catalog.table_indexes(table) {
            self.catalog.remove_index(&mut self.pool, &index.name)?;
            tree(&index).free_all(&mut self.pool)?;
        }
        Ok(())
    }

    /// Builds every index of the table again from its rows (decision D11), then frees
    /// the old trees. If the rows break a unique index, it says which rows and
    /// changes nothing.
    pub fn reindex(&mut self, table: &str) -> Result<()> {
        self.atomic(|db| db.reindex_now(table))
    }

    fn reindex_now(&mut self, table: &str) -> Result<()> {
        let info = self.catalog.get(table)?.clone();
        let indexes = self.catalog.table_indexes(info.schema.id);
        let mut built: Vec<BTree> = Vec::with_capacity(indexes.len());
        for index in &indexes {
            match self.build_tree(index, &info, "rebuild") {
                Ok(t) => built.push(t),
                Err(e) => {
                    for t in built {
                        t.free_all(&mut self.pool)?;
                    }
                    return Err(e);
                }
            }
        }
        for (index, new) in indexes.iter().zip(built) {
            self.catalog
                .set_index_root(&mut self.pool, &index.name, new.root())?;
            // The old tree may be damaged (the reason for REINDEX): free what can be
            // found, and leave the rest as unreachable pages.
            let _ = tree(index).free_all(&mut self.pool);
        }
        Ok(())
    }

    /// Starts a scan over the rows whose key in `index` lies between two bounds,
    /// in key order. Bounds are encoded keys ([`crate::key::encode_key`]) of the
    /// index's first columns, compared with the start of each key.
    pub fn index_scan(&self, index: &str, lower: KeyBound, upper: KeyBound) -> Result<IndexScan> {
        let index = self.catalog.index(index)?;
        let table = self
            .catalog
            .tables()
            .find(|t| t.schema.id == index.table)
            .ok_or_else(|| Error::Corrupt(format!("index {} has no table", index.name)))?;
        Ok(IndexScan {
            table: table.schema.name.clone(),
            table_id: table.schema.id,
            index: index.name.clone(),
            index_id: index.id,
            cursor: tree(index).range(lower, upper),
            seen: None,
        })
    }

    /// Starts a scan over the rows that hold a word, by a full-text index. Each row comes
    /// once, in no useful order.
    pub fn word_scan(&self, index: &str, term: &Term) -> Result<IndexScan> {
        let mut key = encode_key(&[Value::from(term.word.as_str())]);
        if term.prefix {
            key.truncate(key.len() - 2); // without the end mark
        }
        let mut scan = self.index_scan(
            index,
            KeyBound::Included(key.clone()),
            KeyBound::Included(key),
        )?;
        // A row can have several words that start alike.
        scan.seen = term.prefix.then(HashSet::new);
        Ok(scan)
    }

    /// Checks one index against its table (part of `check_tables`): the tree's
    /// structure, that its entries are exactly the table's rows, and uniqueness.
    /// Returns the tree's pages and its number of entries.
    pub(crate) fn check_index(
        &mut self,
        index: &IndexInfo,
        info: &TableInfo,
    ) -> Result<(Vec<PageId>, u64)> {
        let t = tree(index);
        let pages = t.pages(&mut self.pool)?;
        let stats = t.check(&mut self.pool)?;
        let rows = self.read_rows(info)?;
        let mut expected: Vec<Vec<u8>> = rows
            .iter()
            .flat_map(|(rid, row)| {
                let keys = keys_of(index, row).into_iter();
                keys.map(|key| entry(&key, *rid))
            })
            .collect();
        expected.sort();
        let mut actual = Vec::with_capacity(expected.len());
        let mut cursor = t.range(KeyBound::Unbounded, KeyBound::Unbounded);
        while let Some(e) = cursor.next(&mut self.pool)? {
            actual.push(e);
        }
        let mismatch = |why: String| {
            Error::Corrupt(format!(
                "index {} does not match table {}: {why}; run REINDEX {}",
                index.name, info.schema.name, info.schema.name
            ))
        };
        let (mut i, mut j) = (0, 0);
        while i < expected.len() || j < actual.len() {
            match (expected.get(i), actual.get(j)) {
                (Some(a), Some(b)) if a == b => {
                    i += 1;
                    j += 1;
                }
                (Some(a), b) if b.is_none_or(|b| a < b) => {
                    let rid = entry_row_id(&index.name, a)?;
                    return Err(mismatch(format!("row {rid} has no entry")));
                }
                (_, Some(b)) => {
                    let rid = entry_row_id(&index.name, b)?;
                    return Err(mismatch(format!(
                        "it has an entry for row {rid} that the table does not have"
                    )));
                }
                (None, None) => unreachable!("loop condition"),
                (Some(_), None) => unreachable!("handled above"),
            }
        }
        if index.unique {
            let mut keyed: Vec<(Vec<u8>, RowId, bool)> = rows
                .iter()
                .map(|(rid, row)| (key_of(index, row), *rid, has_null(index, row)))
                .collect();
            keyed.sort();
            for pair in keyed.windows(2) {
                if pair[0].0 == pair[1].0 && !pair[0].2 {
                    return Err(Error::Corrupt(format!(
                        "unique index {}: rows {} and {} have the same key",
                        index.name, pair[0].1, pair[1].1
                    )));
                }
            }
        }
        Ok((pages, stats.entries))
    }

    /// Refuses a file in which a PRIMARY KEY table has no PRIMARY KEY index (only a
    /// format 1 file, before its upgrade, may lack them).
    pub(crate) fn check_primary_indexes(&self) -> Result<()> {
        if self.pool.header().format_version < crate::catalog::FIRST_FORMAT_WITH_INDEXES {
            return Ok(());
        }
        for info in self.catalog.tables() {
            if info.schema.primary_key().is_some()
                && !self
                    .catalog
                    .indexes()
                    .any(|i| i.primary && i.table == info.schema.id)
            {
                return Err(Error::Corrupt(format!(
                    "table {} has a PRIMARY KEY but no PRIMARY KEY index",
                    info.schema.name
                )));
            }
        }
        Ok(())
    }

    /// Converts a file of an older format to the current one (Phase 5 decision D10,
    /// Phase 6 decision D9). It checks the whole file first and writes the new version
    /// number last.
    ///
    /// From formats 3 to 5 (Phase 8 decision D3) nothing else changes: the log is replayed if
    /// needed, and the new version number is one logged transaction, so a crash leaves
    /// the old file or the upgraded one.
    ///
    /// From formats 1 and 2 it builds every missing PRIMARY KEY index (format 1),
    /// writes every page and creates the write-ahead log with a new database id. If it
    /// fails with an error, nothing it did reaches the file (each index is built in a
    /// transaction). This upgrade is not logged, so it is not crash safe: if the
    /// process dies part way, the old file may be left with pages it cannot read;
    /// restore the backup made before (the command's help says to make one).
    pub fn upgrade(path: impl AsRef<Path>) -> Result<UpgradeReport> {
        Database::upgrade_in(&OsFs, path.as_ref())
    }

    pub fn upgrade_in(fs: &dyn FileSystem, path: &Path) -> Result<UpgradeReport> {
        let from_version = DiskManager::open_any_version(fs, path)?
            .header()
            .format_version;
        if from_version == FORMAT_VERSION {
            return Err(Error::InvalidInput(format!(
                "{} already uses file format {FORMAT_VERSION}; there is nothing to upgrade",
                path.display()
            )));
        }
        let mut pool = BufferPool::open_for_upgrade_in(fs, path, DEFAULT_CACHE_PAGES)?;
        let catalog = Catalog::load(&mut pool)?;
        let mut db = Database::new(pool, catalog);
        db.check_tables()?;
        let mut report = UpgradeReport {
            from_version,
            to_version: FORMAT_VERSION,
            indexes_built: 0,
            rows_indexed: 0,
        };
        let tables: Vec<TableInfo> = db.catalog.tables().cloned().collect();
        for info in tables {
            let Some(pk) = info.schema.primary_key() else {
                continue;
            };
            if db
                .catalog
                .indexes()
                .any(|i| i.primary && i.table == info.schema.id)
            {
                continue; // format 2 has them already
            }
            let name = primary_key_index_name(&info.schema.name);
            db.atomic(|db| db.add_index(name, &info, vec![pk], IndexKind::PRIMARY))?;
            report.indexes_built += 1;
            report.rows_indexed += db.table_stats(&info.schema.name)?.rows;
        }
        // An earlier upgrade can have crashed with its last step only in the log, which
        // opening the file just replayed.
        if db.format_version() != FORMAT_VERSION {
            db.pool.finish_upgrade(fs)?;
        }
        db.close()?;
        Ok(report)
    }
}

/// A scan in key order over the rows an index finds (from [`Database::index_scan`]).
/// Like [`crate::TableScan`] it holds no page between calls and has no snapshot of
/// its own; a row deleted after the cursor read its entry is skipped.
pub struct IndexScan {
    table: String,
    table_id: TableId,
    index: String,
    index_id: u32,
    cursor: RangeCursor,
    /// The rows returned so far, if one could come again.
    seen: Option<HashSet<RowId>>,
}

impl IndexScan {
    /// The same rows from the last key to the first. For a scan not yet used.
    pub fn backwards(mut self) -> IndexScan {
        self.cursor = self.cursor.backwards();
        self
    }

    /// The next row, or `None` when the scan is finished.
    pub fn next(&mut self, db: &mut Database) -> Result<Option<(RowId, Row)>> {
        db.check()?;
        let types = match (db.catalog.get(&self.table), db.catalog.index(&self.index)) {
            (Ok(t), Ok(i)) if t.schema.id == self.table_id && i.id == self.index_id => {
                t.schema.column_types()
            }
            _ => {
                return Err(Error::InvalidInput(format!(
                    "table {} or index {} was dropped during the scan",
                    self.table, self.index
                )))
            }
        };
        while let Some(e) = self.cursor.next(&mut db.pool)? {
            let rid = entry_row_id(&self.index, &e)?;
            if self.seen.as_mut().is_some_and(|seen| !seen.insert(rid)) {
                continue;
            }
            if let Some(bytes) = Chain::table(self.table_id).get(&mut db.pool, rid)? {
                return Ok(Some((rid, decode_row(&bytes, &types)?)));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::row::encode_row;
    use crate::testutil::TempDir;
    use crate::types::{Column, DataType};

    fn setup(dir: &TempDir) -> (PathBuf, Database) {
        let path = dir.file("a.rdb");
        let mut db = Database::create(&path).unwrap();
        db.create_table(
            "people",
            vec![
                Column::new("id", DataType::Integer).primary_key(),
                Column::new("email", DataType::Text),
            ],
        )
        .unwrap();
        db.create_index("by_email", "people", &["email"], true)
            .unwrap();
        // The tests damage pages behind the Database API's back, with no transaction.
        db.pool.set_explicit_transactions(false);
        for i in 0..300 {
            db.insert("people", vec![i.into(), format!("e{i}").into()])
                .unwrap();
        }
        (path, db)
    }

    fn check_error(db: &mut Database) -> String {
        match db.check_tables() {
            Ok(_) => panic!("check found nothing"),
            Err(e) => e.to_string(),
        }
    }

    fn open_error(path: &Path) -> String {
        match Database::open(path) {
            Ok(_) => panic!("the file was opened"),
            Err(e) => {
                assert!(matches!(e, Error::Corrupt(_)), "{e}");
                e.to_string()
            }
        }
    }

    #[test]
    fn a_missing_entry_is_found_and_reindex_repairs_it() {
        let dir = TempDir::new();
        let (_, mut db) = setup(&dir);
        let index = db.index("by_email").unwrap().clone();
        let rid = db
            .find_by_primary_key("people", &5.into())
            .unwrap()
            .unwrap();
        let row: Row = vec![5.into(), "e5".into()];
        assert!(tree(&index)
            .delete(&mut db.pool, &entry(&key_of(&index, &row), rid))
            .unwrap());
        let err = check_error(&mut db);
        assert!(err.contains(&format!("row {rid} has no entry")), "{err}");
        assert!(err.contains("run REINDEX people"), "{err}");
        db.reindex("people").unwrap();
        db.check_tables().unwrap();
        // Repaired: the key is taken again.
        assert!(db.insert("people", vec![900.into(), "e5".into()]).is_err());
    }

    #[test]
    fn a_stray_entry_is_found_and_reindex_repairs_it() {
        let dir = TempDir::new();
        let (_, mut db) = setup(&dir);
        let index = db.index("people_pkey").unwrap().clone();
        let ghost = RowId {
            page: PageId(2),
            slot: 999,
            generation: 1,
        };
        let row: Row = vec![77_777.into(), Value::Null];
        assert!(tree(&index)
            .insert(&mut db.pool, &entry(&key_of(&index, &row), ghost))
            .unwrap());
        let err = check_error(&mut db);
        assert!(
            err.contains(&format!(
                "an entry for row {ghost} that the table does not have"
            )),
            "{err}"
        );
        // A lookup finds the entry but no row.
        assert_eq!(
            db.find_by_primary_key("people", &77_777.into()).unwrap(),
            Some(ghost)
        );
        db.reindex("people").unwrap();
        db.check_tables().unwrap();
        assert_eq!(
            db.find_by_primary_key("people", &77_777.into()).unwrap(),
            None
        );
    }

    #[test]
    fn deleting_a_row_whose_entry_is_missing_reports_it() {
        let dir = TempDir::new();
        let (_, mut db) = setup(&dir);
        let index = db.index("by_email").unwrap().clone();
        let rid = db
            .find_by_primary_key("people", &9.into())
            .unwrap()
            .unwrap();
        let row: Row = vec![9.into(), "e9".into()];
        tree(&index)
            .delete(&mut db.pool, &entry(&key_of(&index, &row), rid))
            .unwrap();
        let err = db.delete("people", rid).unwrap_err();
        assert!(matches!(err, Error::Corrupt(_)), "{err}");
        assert!(err.to_string().contains("run REINDEX people"), "{err}");
        db.reindex("people").unwrap();
        db.check_tables().unwrap();
    }

    #[test]
    fn duplicate_keys_written_around_the_checks_are_found() {
        let dir = TempDir::new();
        let (_, mut db) = setup(&dir);
        // A row with a taken email, written with its entries but without the checks.
        let info = db.catalog.get("people").unwrap().clone();
        let row: Row = vec![1_000.into(), "e7".into()];
        let (rid, last) = Chain::table(info.schema.id)
            .insert(&mut db.pool, info.last_page, &encode_row(&row).unwrap())
            .unwrap();
        db.catalog
            .set_last_page(&mut db.pool, "people", last)
            .unwrap();
        let indexes = db.catalog.table_indexes(info.schema.id);
        let keys = db.keys_for(&indexes, &row, true).unwrap();
        for (index, keys) in indexes.iter().zip(&keys) {
            db.add_entries(index, keys, rid).unwrap();
        }
        let err = check_error(&mut db);
        assert!(err.contains("unique index by_email"), "{err}");
        assert!(err.contains("have the same key"), "{err}");
        // REINDEX refuses, names both rows, and changes nothing.
        let before = db.verify().unwrap();
        let err = db.reindex("people").unwrap_err().to_string();
        assert!(
            err.contains("cannot rebuild unique index by_email"),
            "{err}"
        );
        assert!(err.contains(&rid.to_string()), "{err}");
        assert!(err.contains("email = 'e7'"), "{err}");
        let after = db.verify().unwrap();
        assert_eq!(after.pages_by_type, before.pages_by_type);
        assert_eq!(after.free_list_length, before.free_list_length);
    }

    #[test]
    fn damaged_index_records_are_refused_on_open() {
        type Change = fn(&mut IndexInfo);
        let cases: [(&str, Change, &str); 9] = [
            (
                "column past the end",
                |i| i.columns = vec![9],
                "column position 9",
            ),
            ("column twice", |i| i.columns = vec![1, 1], "listed twice"),
            (
                "root outside",
                |i| i.root = PageId(5_000),
                "outside the file",
            ),
            ("no table", |i| i.table = 999, "(id 999) does not exist"),
            ("false PK", |i| i.primary = true, "does not match its key"),
            (
                "same name",
                |i| i.name = "people_pkey".into(),
                "two entries for index",
            ),
            ("same id as a table", |i| i.id = 1, "two entries for index"),
            (
                "name case",
                |i| i.name = "By_Email".into(),
                "normalized form",
            ),
            ("root 0", |i| i.root = PageId(0), "outside the file"),
        ];
        for (case, change, expected) in cases {
            let dir = TempDir::new();
            let (path, mut db) = setup(&dir);
            let table_id = db.catalog.get("people").unwrap().schema.id;
            assert_eq!(table_id, 1, "the 'same id' case expects table id 1");
            db.catalog
                .rewrite_index_record(&mut db.pool, "by_email", change)
                .unwrap();
            db.close().unwrap();
            let err = open_error(&path);
            assert!(err.contains(expected), "{case}: {err}");
        }
    }

    #[test]
    fn a_primary_key_table_without_its_index_is_refused() {
        let dir = TempDir::new();
        let (path, mut db) = setup(&dir);
        db.catalog
            .remove_index(&mut db.pool, "people_pkey")
            .unwrap();
        db.close().unwrap();
        let err = open_error(&path);
        assert!(
            err.contains("table people has a PRIMARY KEY but no PRIMARY KEY index"),
            "{err}"
        );
    }

    #[test]
    fn an_index_record_in_a_format_1_file_is_refused() {
        let dir = TempDir::new();
        let (path, db) = setup(&dir);
        db.close().unwrap();
        // Page 0 says format 1 (with a correct checksum).
        let mut file = std::fs::read(&path).unwrap();
        let page = &mut file[..rustdb_common::PAGE_SIZE];
        page[32..36].copy_from_slice(&1u32.to_le_bytes());
        page[52..88].fill(0); // format 1 has no database id, checkpoint LSN or history
        page[0..4].fill(0);
        let sum = rustdb_storage::crc32::checksum(page);
        page[0..4].copy_from_slice(&sum.to_le_bytes());
        std::fs::write(&path, &file).unwrap();
        let err = Database::upgrade(&path).unwrap_err().to_string();
        assert!(
            err.contains("is an index, but the file uses format 1"),
            "{err}"
        );
    }

    #[test]
    fn a_damaged_index_page_is_found_by_the_check() {
        let dir = TempDir::new();
        let (path, db) = setup(&dir);
        let root = db.index("by_email").unwrap().root;
        db.close().unwrap();
        let mut file = std::fs::read(&path).unwrap();
        let at = root.0 as usize * rustdb_common::PAGE_SIZE + 200;
        file[at] ^= 0x55;
        std::fs::write(&path, &file).unwrap();
        // Opening reads no index page; the check reads them all.
        let mut db = Database::open(&path).unwrap();
        check_error(&mut db);
    }
}
