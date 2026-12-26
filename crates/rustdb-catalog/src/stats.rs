//! Table statistics (docs/phase8/OPTIMIZER_DESIGN.md §3, §4): what `ANALYZE` counts,
//! and the catalog records that keep it (file format 4).
//!
//! Statistics describe a table as it was at its last `ANALYZE`. They only help the
//! planner to guess which plan is fast; no answer depends on them.
//!
//! **Records.** All integers little-endian. Every statistics record starts with the
//! marker `u32::MAX` (a table record starts with its id, which is never that; an index
//! record starts with 0):
//!
//! | kind u8    | owner u32 | then                                                    |
//! |------------|-----------|---------------------------------------------------------|
//! | 1, table   | table id  | rows u64, pages u32                                     |
//! | 2, column  | table id  | column u16, nulls u64, distinct u64, bound size u8, number of bounds u8 (0 or 33), then 33 slots: length u8 + *bound size* bytes, padded with zeros |
//! | 3, index   | index id  | page changes u64, columns u8, then per column u64: different keys of the first 1, 2, ... columns |
//!
//! A record's size depends only on the column's type or the index's columns, so a
//! later `ANALYZE` always replaces it in place and the catalog does not grow.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rustdb_common::{Error, Result};
use rustdb_index::KeyBound;

use crate::catalog::TableInfo;
use crate::database::Database;
use crate::heap::Chain;
use crate::index::{entry_row_id, tree};
use crate::key::{decode_key, encode_key};
use crate::row::decode_row;
use crate::types::{DataType, Row, TableId, Value};

/// A histogram splits a column's values into this many ranges of about equally many
/// rows.
pub const HISTOGRAM_RANGES: usize = 32;
const BOUNDS: usize = HISTOGRAM_RANGES + 1;
/// Histogram bounds are encoded keys ([`crate::key`]) cut to this many bytes.
pub const MAX_BOUND_SIZE: usize = 32;
/// Different values are counted exactly up to this many, and estimated above.
const EXACT_DISTINCT: usize = 1024;
/// Rows a histogram is made from.
const SAMPLE_ROWS: usize = 10_000;

pub(crate) const STATISTICS_MARKER: u32 = u32::MAX;
const KIND_TABLE: u8 = 1;
const KIND_COLUMN: u8 = 2;
const KIND_INDEX: u8 = 3;

/// What `ANALYZE` found out about one table.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TableStatistics {
    pub rows: u64,
    pub pages: u32,
    /// By column position. `None` for a column added since.
    pub columns: Vec<Option<ColumnStatistics>>,
    /// By index id. An index created since has none.
    pub indexes: BTreeMap<u32, IndexStatistics>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnStatistics {
    pub nulls: u64,
    /// Different values, NULL not counted.
    pub distinct: u64,
    /// The histogram: empty if every row is NULL, else [`HISTOGRAM_RANGES`] + 1 encoded
    /// values in order, from the smallest to the largest. About equally many rows lie
    /// between each two neighbours. A frequent value appears several times.
    pub bounds: Vec<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexStatistics {
    /// Reading the rows in index order: how often a row is on another page than the
    /// row before it (the first row counts). Equal to the table's pages when the table
    /// is stored in index order, close to its rows when it is scattered.
    pub page_changes: u64,
    /// Different keys of the index's first 1, 2, ... columns. NULL counts as a value.
    pub distinct: Vec<u64>,
}

/// What [`Database::analyze`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AnalyzeReport {
    pub tables: u32,
    pub rows: u64,
}

impl Database {
    /// Counts the rows of `table`, or of every table, and stores the statistics in the
    /// catalog for the planner. Reads each table and each of its indexes once.
    pub fn analyze(&mut self, table: Option<&str>) -> Result<AnalyzeReport> {
        self.atomic(|db| {
            let tables: Vec<TableInfo> = match table {
                Some(name) => vec![db.catalog.get(name)?.clone()],
                None => db.catalog.tables().cloned().collect(),
            };
            let mut report = AnalyzeReport::default();
            for info in &tables {
                let statistics = db.collect_statistics(info)?;
                report.tables += 1;
                report.rows += statistics.rows;
                db.catalog.set_statistics(&mut db.pool, info, statistics)?;
            }
            Ok(report)
        })
    }

    /// What the last `ANALYZE` of the table found; `None` if there was none.
    pub fn statistics(&self, table: &str) -> Result<Option<Arc<TableStatistics>>> {
        let id = self.catalog.get(table)?.schema.id;
        Ok(self.catalog.statistics(id))
    }

    fn collect_statistics(&mut self, info: &TableInfo) -> Result<TableStatistics> {
        let types = info.schema.column_types();
        let chain = Chain::table(info.schema.id);
        let pages = chain.pages(&mut self.pool, info.first_page)?.len() as u32;
        let mut rows = Collector::new(types.len());
        let watch = &mut self.watch;
        chain.for_each_record(&mut self.pool, info.first_page, |_, record| {
            watch.check()?;
            rows.add(&decode_row(record, &types)?);
            Ok(true)
        })?;
        let mut statistics = rows.finish(pages);
        let indexes = self.catalog.table_indexes(info.schema.id);
        // A full-text index has an entry for each word: these counts do not fit it.
        for index in indexes.into_iter().filter(|i| !i.fulltext) {
            let mut entries =
                IndexCollector::new(index.columns.iter().map(|&c| types[c]).collect());
            let mut cursor = tree(&index).range(KeyBound::Unbounded, KeyBound::Unbounded);
            while let Some(entry) = cursor.next(&mut self.pool)? {
                self.watch.check()?;
                entries.add(&entry, entry_row_id(&index.name, &entry)?.page.0)?;
            }
            statistics.indexes.insert(index.id, entries.finish());
        }
        Ok(statistics)
    }
}

/// Which statistics record: kind, owner id, column.
pub(crate) type RecordKey = (u8, u32, u16);

pub(crate) fn table_key(table: TableId) -> RecordKey {
    (KIND_TABLE, table, 0)
}

pub(crate) fn index_key(index: u32) -> RecordKey {
    (KIND_INDEX, index, 0)
}

fn column_key(table: TableId, column: usize) -> RecordKey {
    (KIND_COLUMN, table, column as u16)
}

/// Whether a record belongs to the statistics of `table` itself (not of its indexes).
pub(crate) fn is_of_table(key: &RecordKey, table: TableId) -> bool {
    key.0 != KIND_INDEX && key.1 == table
}

/// Encoded values of this type are at most this long in a histogram.
fn bound_size(data_type: DataType) -> usize {
    match data_type {
        DataType::Boolean => 2,
        DataType::Integer | DataType::Real => 9,
        DataType::Text | DataType::Json => MAX_BOUND_SIZE,
        DataType::Vector(n) => MAX_BOUND_SIZE.min(1 + usize::from(n) * 4),
    }
}

/// The encoded value as histograms hold it.
pub fn histogram_key(value: &Value) -> Vec<u8> {
    let mut key = encode_key(std::slice::from_ref(value));
    key.truncate(MAX_BOUND_SIZE);
    key
}

fn start_record(kind: u8, owner: u32) -> Vec<u8> {
    let mut r = STATISTICS_MARKER.to_le_bytes().to_vec();
    r.push(kind);
    r.extend_from_slice(&owner.to_le_bytes());
    r
}

/// The records of a table's statistics. `types` are its column types.
pub(crate) fn encode(
    table: TableId,
    statistics: &TableStatistics,
    types: &[DataType],
) -> Vec<(RecordKey, Vec<u8>)> {
    let mut out = Vec::new();
    let mut r = start_record(KIND_TABLE, table);
    r.extend_from_slice(&statistics.rows.to_le_bytes());
    r.extend_from_slice(&statistics.pages.to_le_bytes());
    out.push((table_key(table), r));
    for (c, column) in statistics.columns.iter().enumerate() {
        let Some(column) = column else { continue };
        let size = bound_size(types[c]);
        let mut r = start_record(KIND_COLUMN, table);
        r.extend_from_slice(&(c as u16).to_le_bytes());
        r.extend_from_slice(&column.nulls.to_le_bytes());
        r.extend_from_slice(&column.distinct.to_le_bytes());
        r.push(size as u8);
        r.push(column.bounds.len() as u8);
        for i in 0..BOUNDS {
            let bound = column.bounds.get(i).map_or(&[][..], |b| b);
            r.push(bound.len() as u8);
            r.extend_from_slice(bound);
            r.resize(r.len() + size - bound.len(), 0);
        }
        out.push((column_key(table, c), r));
    }
    for (&id, index) in &statistics.indexes {
        let mut r = start_record(KIND_INDEX, id);
        r.extend_from_slice(&index.page_changes.to_le_bytes());
        r.push(index.distinct.len() as u8);
        for d in &index.distinct {
            r.extend_from_slice(&d.to_le_bytes());
        }
        out.push((index_key(id), r));
    }
    out
}

/// One statistics record, read back.
pub(crate) enum Record {
    Table { rows: u64, pages: u32 },
    Column(ColumnStatistics, usize),
    Index(IndexStatistics),
}

/// Reads a record's fields one after another.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.0.len() < n {
            return Err(bad("it is too short"));
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().expect("2")))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().expect("4")))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().expect("8")))
    }
}

fn bad(why: &str) -> Error {
    Error::Corrupt(format!("statistics record: {why}"))
}

pub(crate) fn decode(bytes: &[u8]) -> Result<(RecordKey, Record)> {
    let mut r = Reader(bytes);
    if r.u32()? != STATISTICS_MARKER {
        return Err(bad("wrong marker"));
    }
    let kind = r.u8()?;
    let owner = r.u32()?;
    let (column, record) = match kind {
        KIND_TABLE => {
            let (rows, pages) = (r.u64()?, r.u32()?);
            (0, Record::Table { rows, pages })
        }
        KIND_COLUMN => {
            let column = r.u16()?;
            let (nulls, distinct) = (r.u64()?, r.u64()?);
            let size = r.u8()? as usize;
            let count = r.u8()? as usize;
            if count != 0 && count != BOUNDS {
                return Err(bad("wrong number of histogram bounds"));
            }
            let mut bounds = Vec::with_capacity(count);
            for i in 0..BOUNDS {
                let len = r.u8()? as usize;
                let slot = r.take(size)?;
                if len > size || (len == 0) != (i >= count) {
                    return Err(bad("wrong histogram bound size"));
                }
                if slot[len..].iter().any(|&b| b != 0) {
                    return Err(bad("histogram padding is not zero"));
                }
                if i < count {
                    bounds.push(slot[..len].to_vec());
                }
            }
            if bounds.windows(2).any(|w| w[0] > w[1]) {
                return Err(bad("histogram bounds are not in order"));
            }
            let column_statistics = ColumnStatistics {
                nulls,
                distinct,
                bounds,
            };
            (column, Record::Column(column_statistics, size))
        }
        KIND_INDEX => {
            let page_changes = r.u64()?;
            let count = r.u8()?;
            let distinct = (0..count).map(|_| r.u64()).collect::<Result<Vec<_>>>()?;
            if distinct.windows(2).any(|w| w[0] > w[1]) {
                return Err(bad("counts of different keys go down"));
            }
            let index = IndexStatistics {
                page_changes,
                distinct,
            };
            (0, Record::Index(index))
        }
        _ => return Err(bad("unknown kind")),
    };
    if !r.0.is_empty() {
        return Err(bad("it has extra bytes"));
    }
    Ok(((kind, owner, column), record))
}

/// Puts the records of one table together, checking them against its definition.
/// `indexes` gives each index's id and number of columns.
pub(crate) fn assemble(
    types: &[DataType],
    indexes: &[(u32, usize)],
    records: Vec<(RecordKey, Record)>,
) -> Result<TableStatistics> {
    let mut out = TableStatistics {
        columns: vec![None; types.len()],
        ..TableStatistics::default()
    };
    let mut has_table = false;
    for (key, record) in records {
        match record {
            Record::Table { rows, pages } => {
                has_table = true;
                (out.rows, out.pages) = (rows, pages);
            }
            Record::Column(column, size) => {
                let c = key.2 as usize;
                match types.get(c) {
                    Some(&t) if bound_size(t) == size => out.columns[c] = Some(column),
                    _ => return Err(bad("it does not match the table's columns")),
                }
            }
            Record::Index(index) => {
                if !indexes.contains(&(key.1, index.distinct.len())) {
                    return Err(bad("it does not match the index's columns"));
                }
                out.indexes.insert(key.1, index);
            }
        }
    }
    if !has_table {
        return Err(bad("the table's own record is missing"));
    }
    let too_many = |n: u64| n > out.rows;
    if out.columns.iter().flatten().any(|c| {
        too_many(c.nulls)
            || c.distinct > out.rows - c.nulls
            || c.bounds.is_empty() != (c.nulls == out.rows)
    }) || out
        .indexes
        .values()
        .any(|i| too_many(i.page_changes) || i.distinct.iter().any(|&d| too_many(d)))
    {
        return Err(bad("it counts more than the table's rows"));
    }
    Ok(out)
}

// ----- Collecting -----

/// A 64-bit hash of `bytes`: FNV-1a, then mixed so that all bits are equally random.
fn hash(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64;
    for &b in bytes {
        h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

/// Counts different values in bounded memory by keeping the smallest hashes. If the
/// 1,024th smallest of all hashes lies at a fraction f of the hash range, there are
/// about 1,024 / f different values.
#[derive(Default)]
struct Distinct {
    smallest: BTreeSet<u64>,
    dropped: bool,
}

impl Distinct {
    fn add(&mut self, bytes: &[u8]) {
        self.smallest.insert(hash(bytes));
        if self.smallest.len() > EXACT_DISTINCT {
            self.smallest.pop_last();
            self.dropped = true;
        }
    }

    fn count(&self) -> u64 {
        let kept = self.smallest.len() as u64;
        match self.smallest.last() {
            Some(&largest) if self.dropped => {
                let fraction = (largest as f64 + 1.0) / (u64::MAX as f64);
                ((kept - 1) as f64 / fraction) as u64
            }
            _ => kept,
        }
    }
}

/// Collects one column's statistics while the table is read once.
#[derive(Default)]
struct ColumnCollector {
    nulls: u64,
    values: u64,
    distinct: Distinct,
    min: Option<Vec<u8>>,
    max: Option<Vec<u8>>,
    sample: Vec<Vec<u8>>,
}

pub(crate) struct Collector {
    rows: u64,
    columns: Vec<ColumnCollector>,
    /// Random numbers for the sample; a fixed start, so equal tables give equal
    /// statistics.
    random: u64,
}

impl Collector {
    pub fn new(columns: usize) -> Collector {
        Collector {
            rows: 0,
            columns: (0..columns).map(|_| ColumnCollector::default()).collect(),
            random: 0x9E37_79B9_7F4A_7C15,
        }
    }

    pub fn add(&mut self, row: &Row) {
        self.rows += 1;
        for (column, value) in self.columns.iter_mut().zip(row) {
            if value.is_null() {
                column.nulls += 1;
                continue;
            }
            let mut key = encode_key(std::slice::from_ref(value));
            column.distinct.add(&key);
            key.truncate(MAX_BOUND_SIZE);
            if column.min.as_ref().is_none_or(|m| key < *m) {
                column.min = Some(key.clone());
            }
            if column.max.as_ref().is_none_or(|m| key > *m) {
                column.max = Some(key.clone());
            }
            column.values += 1;
            // Reservoir sampling: every value has the same chance to stay.
            if column.sample.len() < SAMPLE_ROWS {
                column.sample.push(key);
            } else {
                self.random ^= self.random << 13;
                self.random ^= self.random >> 7;
                self.random ^= self.random << 17;
                let at = (self.random % column.values) as usize;
                if at < SAMPLE_ROWS {
                    column.sample[at] = key;
                }
            }
        }
    }

    pub fn finish(self, pages: u32) -> TableStatistics {
        let columns = self
            .columns
            .into_iter()
            .map(|mut c| {
                c.sample.sort_unstable();
                let mut bounds = Vec::new();
                if let (Some(min), Some(max)) = (c.min, c.max) {
                    let last = c.sample.len() - 1;
                    bounds
                        .extend((0..BOUNDS).map(|i| c.sample[i * last / HISTOGRAM_RANGES].clone()));
                    // The sample may miss the ends.
                    bounds[0] = min;
                    bounds[HISTOGRAM_RANGES] = max;
                }
                Some(ColumnStatistics {
                    nulls: c.nulls,
                    distinct: c.distinct.count().min(c.values),
                    bounds,
                })
            })
            .collect();
        TableStatistics {
            rows: self.rows,
            pages,
            columns,
            indexes: BTreeMap::new(),
        }
    }
}

/// Collects one index's statistics from its entries, read in order.
pub(crate) struct IndexCollector {
    types: Vec<DataType>,
    previous: Vec<u8>,
    page: Option<u32>,
    found: IndexStatistics,
}

impl IndexCollector {
    /// `types` are those of the index's columns.
    pub fn new(types: Vec<DataType>) -> IndexCollector {
        IndexCollector {
            found: IndexStatistics {
                page_changes: 0,
                distinct: vec![0; types.len()],
            },
            types,
            previous: Vec::new(),
            page: None,
        }
    }

    /// Takes the next entry, whose row is on `page`.
    pub fn add(&mut self, entry: &[u8], page: u32) -> Result<()> {
        if self.page != Some(page) {
            self.found.page_changes += 1;
            self.page = Some(page);
        }
        let mut end = 0;
        for (i, t) in self.types.iter().enumerate() {
            end += decode_key(&entry[end..], std::slice::from_ref(t))?.1;
            // Every encoding shows where it ends, so equal bytes are equal values.
            if self.previous.get(..end) != Some(&entry[..end]) {
                self.found.distinct[i] += 1;
            }
        }
        self.previous.clear();
        self.previous.extend_from_slice(entry);
        Ok(())
    }

    pub fn finish(self) -> IndexStatistics {
        self.found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(rows: impl Iterator<Item = Row>, columns: usize) -> TableStatistics {
        let mut c = Collector::new(columns);
        for row in rows {
            c.add(&row);
        }
        c.finish(7)
    }

    #[test]
    fn small_tables_are_counted_exactly() {
        let s = collect(
            (0..1000i64).map(|n| {
                let null_every_4 = if n % 4 == 0 {
                    Value::Null
                } else {
                    (n % 10).into()
                };
                vec![n.into(), null_every_4, "same".into(), Value::Null]
            }),
            4,
        );
        assert_eq!((s.rows, s.pages), (1000, 7));
        let get = |c: usize| s.columns[c].clone().unwrap();
        assert_eq!((get(0).nulls, get(0).distinct), (0, 1000));
        assert_eq!((get(1).nulls, get(1).distinct), (250, 10));
        assert_eq!((get(2).nulls, get(2).distinct), (0, 1));
        assert_eq!((get(3).nulls, get(3).distinct), (1000, 0));
        assert!(get(3).bounds.is_empty());
        let bounds = get(0).bounds;
        assert_eq!(bounds.len(), 33);
        assert_eq!(bounds[0], histogram_key(&0.into()));
        assert_eq!(bounds[16], histogram_key(&499.into()));
        assert_eq!(bounds[32], histogram_key(&999.into()));
        assert!(get(2)
            .bounds
            .iter()
            .all(|b| *b == histogram_key(&"same".into())));
    }

    #[test]
    fn large_counts_and_histograms_are_close() {
        let s = collect((0..60_000i64).map(|n| vec![(n * 7919 % 50_000).into()]), 1);
        let c = s.columns[0].clone().unwrap();
        let error = (c.distinct as f64 - 50_000.0).abs() / 50_000.0;
        assert!(error < 0.10, "{} different values", c.distinct);
        for (i, bound) in c.bounds.iter().enumerate() {
            let (values, _) = decode_key(bound, &[DataType::Integer]).unwrap();
            let Value::Integer(v) = values[0] else {
                panic!()
            };
            let expected = i as f64 / 32.0 * 50_000.0;
            assert!((v as f64 - expected).abs() < 1_500.0, "bound {i} is {v}");
        }
        // The same rows give the same statistics.
        let again = collect((0..60_000i64).map(|n| vec![(n * 7919 % 50_000).into()]), 1);
        assert_eq!(s, again);
    }

    #[test]
    fn index_statistics_count_key_prefixes_and_page_changes() {
        let mut c = IndexCollector::new(vec![DataType::Text, DataType::Integer]);
        for (text, n, page) in [
            ("a", 1, 1),
            ("a", 1, 1),
            ("a", 2, 2),
            ("b", 2, 2),
            ("bb", 2, 1),
        ] {
            let mut entry = encode_key(&[text.into(), n.into()]);
            entry.extend_from_slice(&[9; 10]);
            c.add(&entry, page).unwrap();
        }
        let s = c.finish();
        assert_eq!((s.page_changes, s.distinct), (3, vec![3, 4]));
    }

    #[test]
    fn records_are_read_back_and_keep_their_size() {
        let types = [DataType::Integer, DataType::Text, DataType::Boolean];
        let make = |n: i64| {
            let mut s = collect(
                (0..n).map(|i| vec![i.into(), "t".repeat(i as usize).into(), (i > 3).into()]),
                3,
            );
            s.indexes.insert(
                9,
                IndexStatistics {
                    page_changes: n as u64,
                    distinct: vec![0, n as u64],
                },
            );
            s
        };
        let sizes = |s: &TableStatistics| -> Vec<usize> {
            encode(5, s, &types).iter().map(|r| r.1.len()).collect()
        };
        for n in [0, 1, 2, 100] {
            let s = make(n);
            let records = encode(5, &s, &types);
            assert_eq!(records.len(), 5);
            let back: Vec<_> = records
                .iter()
                .map(|(key, bytes)| {
                    let (k, r) = decode(bytes).unwrap();
                    assert_eq!(k, *key);
                    (k, r)
                })
                .collect();
            assert_eq!(assemble(&types, &[(9, 2)], back).unwrap(), s);
            assert_eq!(sizes(&s), sizes(&make(50)));
            // Any cut-off record is refused, not misread.
            for (_, bytes) in &records {
                for cut in [0, 3, 8, bytes.len() - 1] {
                    assert!(decode(&bytes[..cut]).is_err());
                }
                let mut longer = bytes.clone();
                longer.push(0);
                assert!(decode(&longer).is_err());
            }
        }
    }

    #[test]
    fn records_that_do_not_fit_the_table_are_refused() {
        let types = [DataType::Integer];
        let mut s = collect((0..10i64).map(|n| vec![n.into()]), 1);
        let read = |s: &TableStatistics, types: &[DataType], indexes: &[(u32, usize)]| {
            let records = encode(5, s, &[DataType::Integer])
                .iter()
                .map(|(_, b)| decode(b).unwrap())
                .collect();
            assemble(types, indexes, records)
        };
        assert!(read(&s, &types, &[]).is_ok());
        assert!(read(&s, &[DataType::Text], &[]).is_err());
        assert!(read(&s, &[], &[]).is_err());
        s.columns[0].as_mut().unwrap().distinct = 11;
        assert!(read(&s, &types, &[]).is_err());
        s.columns[0].as_mut().unwrap().distinct = 10;
        let index = IndexStatistics {
            page_changes: 1,
            distinct: vec![10],
        };
        s.indexes.insert(6, index);
        assert!(read(&s, &types, &[(6, 1)]).is_ok());
        assert!(read(&s, &types, &[(6, 2)]).is_err());
        assert!(read(&s, &types, &[(7, 1)]).is_err());
    }
}
