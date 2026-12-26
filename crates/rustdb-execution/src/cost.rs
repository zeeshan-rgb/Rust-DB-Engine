//! Estimates: how many rows a condition keeps, and what a step costs
//! (docs/phase8/OPTIMIZER_DESIGN.md §7).
//!
//! Nothing here can change an answer. A wrong estimate can only make a query slower.
//!
//! **Cost unit:** one row read and decoded by a table scan (about 0.7 microseconds
//! where the constants were measured). The constants come from `examples/plan_bench.rs`
//! (docs/phase8/BENCHMARKS.md §2); only their relations matter, not the machine.
//!
//! **Rows** follow the textbook rules: `=` keeps one row in as many as there are
//! different values, or a frequent literal's share of the histogram; ranges read the
//! histogram; a value unknown when planning uses averages; conditions joined by AND
//! are taken as independent, except that an index knows how many different keys its
//! first columns have together.

use std::sync::Arc;

use rustdb_catalog::{
    histogram_key, ColumnStatistics, IndexInfo, TableStatistics, Value, DEFAULT_CACHE_PAGES,
    HISTOGRAM_RANGES,
};
use rustdb_sql::BinaryOp;

use crate::expr::BoundExpr;
use crate::functions::Builtin;
use crate::planner::IndexRange;

/// Reading one page of a table scan from the file, on top of its rows. A table that fits
/// in the cache is taken to be there already.
const SCAN_PAGE: f64 = 34.0;
/// Reading and decoding one row in a table scan: the unit.
const SCAN_ROW: f64 = 1.0;
/// Finding a key in an index, from the root to the leaf.
const LOOKUP: f64 = 44.0;
/// Reading one row an index points to, when its page is the one read before.
const INDEX_ROW: f64 = 4.0;
/// More for a row on another page than the row before, when the page is in memory.
const PAGE_IN_MEMORY: f64 = 0.3;
/// More again when the page has to be read from the file.
const PAGE_FROM_FILE: f64 = 50.0;
/// Testing a condition on a row.
const TEST: f64 = 0.05;
/// Putting a row in a hash join's table.
const HASH_BUILD: f64 = 1.1;
/// Looking a row's key up in it.
const HASH_PROBE: f64 = 0.7;
/// Making one joined row and testing ON on it.
const PAIR: f64 = 0.55;
/// Adding a row to its group.
const GROUP: f64 = 0.7;
/// Sorting: per row, times the binary logarithm of the rows.
const SORT: f64 = 0.07;
/// Offering a row to a TopN.
const TOP: f64 = 0.2;
/// Making an output row.
const PROJECT: f64 = 0.3;

/// The share of rows kept by a condition nothing is known about.
const UNKNOWN: f64 = 1.0 / 3.0;

/// The share of rows taken to have a word that is searched for: no statistics are kept.
const WORD: f64 = 0.02;

/// What a step is expected to do.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Estimate {
    /// Rows it returns.
    pub rows: f64,
    /// Cost of all its rows, the steps below it included.
    pub cost: f64,
    /// The part of the cost spent before the first row: all of it for a Sort, nothing
    /// for a Scan. LIMIT saves only the rest.
    pub startup: f64,
}

impl Estimate {
    /// The cost of the first `rows` rows.
    pub fn cost_of(&self, rows: f64) -> f64 {
        let share = if self.rows > 0.0 {
            (rows / self.rows).min(1.0)
        } else {
            1.0
        };
        self.startup + (self.cost - self.startup) * share
    }

    fn then(self, rows: f64, more: f64) -> Estimate {
        Estimate {
            rows,
            cost: self.cost + more,
            startup: self.startup,
        }
    }

    pub fn filter(self, share: f64) -> Estimate {
        self.then(at_least_one(self.rows * share), self.rows * TEST)
    }

    pub fn aggregate(self, groups: f64) -> Estimate {
        let cost = self.cost + self.rows * GROUP;
        Estimate {
            rows: groups,
            cost,
            startup: cost,
        }
    }

    pub fn sort(self) -> Estimate {
        let cost = self.cost + self.rows * SORT * (self.rows + 2.0).log2();
        Estimate {
            rows: self.rows,
            cost,
            startup: cost,
        }
    }

    pub fn top(self, limit: u64) -> Estimate {
        let rows = self.rows.min(limit as f64);
        let cost = self.cost + self.rows * TOP + rows * SORT * (rows + 2.0).log2();
        Estimate {
            rows,
            cost,
            startup: cost,
        }
    }

    pub fn limit(self, limit: u64) -> Estimate {
        let rows = self.rows.min(limit as f64);
        Estimate {
            rows,
            cost: self.cost_of(limit as f64),
            startup: self.startup,
        }
    }

    pub fn project(self) -> Estimate {
        self.then(self.rows, self.rows * PROJECT)
    }

    /// `self` joined with `right`, whose rows are read into memory first. `share` is
    /// the part of all pairs ON keeps. With `keys`, only that part of the pairs is
    /// tried (hash join).
    pub fn join(self, right: Estimate, share: f64, keys: Option<f64>, left_join: bool) -> Estimate {
        let (build, probe, tried) = match keys {
            Some(keys) => (HASH_BUILD, HASH_PROBE, keys),
            None => (0.0, 0.0, 1.0),
        };
        let before = right.cost + right.rows * build;
        let pairs = self.rows * right.rows;
        Estimate {
            rows: joined_rows(self.rows, pairs * share, left_join),
            cost: self.cost + before + self.rows * probe + pairs * tried * PAIR,
            startup: self.startup + before,
        }
    }

    /// `self` joined with a table read through an index once per row: `found` is one
    /// lookup, `table_rows` what is left of the table after its own conditions.
    pub fn index_join(self, found: Estimate, table_rows: f64, share: f64, left: bool) -> Estimate {
        Estimate {
            rows: joined_rows(self.rows, self.rows * table_rows * share, left),
            cost: self.cost + self.rows * (found.cost + found.rows * PAIR),
            startup: self.startup,
        }
    }
}

fn joined_rows(left: f64, pairs: f64, left_join: bool) -> f64 {
    at_least_one(if left_join { pairs.max(left) } else { pairs })
}

/// An estimate below one row is never trusted: many plans look free with no rows.
fn at_least_one(rows: f64) -> f64 {
    rows.max(1.0)
}

/// The statistics behind one position of a row; `None` where nothing is known.
pub type Col = Option<(Arc<TableStatistics>, usize)>;

/// The statistics behind each of a table's columns.
pub fn columns_of(statistics: Option<&Arc<TableStatistics>>, width: usize) -> Vec<Col> {
    (0..width)
        .map(|c| statistics.map(|s| (Arc::clone(s), c)))
        .collect()
}

fn column(cols: &[Col], position: usize) -> Option<(&TableStatistics, &ColumnStatistics)> {
    let (table, c) = cols.get(position)?.as_ref()?;
    Some((table, table.columns.get(*c)?.as_ref()?))
}

/// The number of different values at `position`, NULL counted as one.
pub fn different_values(cols: &[Col], position: usize) -> Option<f64> {
    column(cols, position).map(|(_, c)| c.distinct as f64 + f64::from(u8::from(c.nulls > 0)))
}

/// The conditions joined by AND at the top of `expr`, in order, each with a bare column
/// on its left if it has one, so that `7 = id` and `id = 7` are the same condition.
pub fn conditions_of(expr: &BoundExpr) -> Vec<BoundExpr> {
    let mut out = Vec::new();
    split(expr, &mut |e| out.push(normal(e)));
    out
}

/// Calls `f` with each condition joined by AND at the top of `expr`.
pub fn split<'e>(expr: &'e BoundExpr, f: &mut impl FnMut(&'e BoundExpr)) {
    match expr {
        BoundExpr::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => {
            split(left, f);
            split(right, f);
        }
        _ => f(expr),
    }
}

fn normal(expr: &BoundExpr) -> BoundExpr {
    let BoundExpr::Binary { op, left, right } = expr else {
        return expr.clone();
    };
    let flipped = match op {
        BinaryOp::Eq | BinaryOp::NotEq => *op,
        BinaryOp::Lt => BinaryOp::Gt,
        BinaryOp::LtEq => BinaryOp::GtEq,
        BinaryOp::Gt => BinaryOp::Lt,
        BinaryOp::GtEq => BinaryOp::LtEq,
        _ => return expr.clone(),
    };
    let turn = match (left.as_ref(), right.as_ref()) {
        (BoundExpr::Column(a), BoundExpr::Column(b)) => a > b,
        (_, BoundExpr::Column(_)) => true,
        _ => false,
    };
    if !turn {
        return expr.clone();
    }
    BoundExpr::Binary {
        op: flipped,
        left: right.clone(),
        right: left.clone(),
    }
}

/// The share of rows that `conditions`, joined by AND, keep. Two limits on one column
/// (`x > 5 AND x < 9`) are read from the histogram together.
pub fn share_of_all(conditions: &[BoundExpr], cols: &[Col]) -> f64 {
    let mut share = 1.0;
    let mut limits: Vec<(usize, Ends)> = Vec::new();
    for condition in conditions {
        match as_limit(condition) {
            Some((c, op, value)) => {
                let ends = match limits.iter_mut().find(|(col, _)| *col == c) {
                    Some((_, ends)) => ends,
                    None => {
                        limits.push((c, [None, None]));
                        &mut limits.last_mut().expect("just added").1
                    }
                };
                match op {
                    BinaryOp::Gt => ends[0] = Some((value, false)),
                    BinaryOp::GtEq => ends[0] = Some((value, true)),
                    BinaryOp::Lt => ends[1] = Some((value, false)),
                    _ => ends[1] = Some((value, true)),
                }
            }
            None => share *= share_of(condition, cols),
        }
    }
    for (c, ends) in limits {
        share *= share_between(c, ends, cols);
    }
    share
}

/// The lower and the upper limit, each with whether it is inclusive.
type Ends<'a> = [Option<(&'a BoundExpr, bool)>; 2];

fn as_limit(expr: &BoundExpr) -> Option<(usize, BinaryOp, &BoundExpr)> {
    let BoundExpr::Binary { op, left, right } = expr else {
        return None;
    };
    match (op, left.as_ref()) {
        (BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq, BoundExpr::Column(c))
            if !matches!(right.as_ref(), BoundExpr::Column(_)) =>
        {
            Some((*c, *op, right))
        }
        _ => None,
    }
}

/// The share of rows one condition keeps.
fn share_of(expr: &BoundExpr, cols: &[Col]) -> f64 {
    let share = match expr {
        BoundExpr::Literal(v) => f64::from(u8::from(*v == Value::Boolean(true))),
        BoundExpr::Column(c) => share_equal(*c, &BoundExpr::Literal(true.into()), cols),
        BoundExpr::Not(e) => 1.0 - share_of(e, cols),
        BoundExpr::IsNull { expr, negated } => {
            let nulls = match expr.as_ref() {
                BoundExpr::Column(c) => {
                    column(cols, *c).map_or(0.1, |(t, c)| c.nulls as f64 / t.rows as f64)
                }
                _ => 0.1,
            };
            if *negated {
                1.0 - nulls
            } else {
                nulls
            }
        }
        BoundExpr::InList {
            expr,
            list,
            negated,
        } => {
            let found = match expr.as_ref() {
                BoundExpr::Column(c) => list.iter().map(|v| share_equal(*c, v, cols)).sum(),
                _ => UNKNOWN,
            };
            let found = found.min(1.0);
            if *negated {
                1.0 - found
            } else {
                found
            }
        }
        BoundExpr::Binary { op, left, right } => match (op, left.as_ref()) {
            (BinaryOp::And, _) => share_of_all(&conditions_of(expr), cols),
            (BinaryOp::Or, _) => {
                let (a, b) = (share_of(left, cols), share_of(right, cols));
                a + b - a * b
            }
            (BinaryOp::Eq, BoundExpr::Column(c)) => share_equal(*c, right, cols),
            (BinaryOp::NotEq, BoundExpr::Column(c)) => 1.0 - share_equal(*c, right, cols),
            _ => match as_limit(expr) {
                Some(_) => share_of_all(std::slice::from_ref(expr), cols),
                None => UNKNOWN,
            },
        },
        BoundExpr::Call {
            function: Builtin::Match,
            ..
        } => WORD,
        _ => UNKNOWN,
    };
    share.clamp(0.0, 1.0)
}

/// The share of rows whose column `c` equals `value`.
pub fn share_equal(c: usize, value: &BoundExpr, cols: &[Col]) -> f64 {
    let Some((table, stats)) = column(cols, c) else {
        return UNKNOWN * UNKNOWN;
    };
    let filled = (table.rows - stats.nulls) as f64 / table.rows as f64;
    let distinct = (stats.distinct as f64).max(1.0);
    match value {
        // Each value of the side with fewer finds its match on the other side.
        BoundExpr::Column(other) => match column(cols, *other) {
            Some((t, s)) => {
                let filled = filled * (t.rows - s.nulls) as f64 / t.rows as f64;
                filled / distinct.max(s.distinct as f64)
            }
            None => filled / distinct,
        },
        BoundExpr::Literal(Value::Null) => 0.0,
        BoundExpr::Literal(v) => filled * literal_share(stats, &histogram_key(v)),
        _ => filled / distinct,
    }
}

/// The share of the column's non-NULL values that equal the one with this key.
fn literal_share(stats: &ColumnStatistics, key: &[u8]) -> f64 {
    let bounds = &stats.bounds;
    let outside = bounds.first().is_none_or(|b| key < b.as_slice())
        || bounds.last().is_none_or(|b| key > b.as_slice());
    if outside {
        return 0.0;
    }
    // A value on n neighbouring bounds fills the n - 1 ranges between them.
    let (mut frequent, mut frequent_share, mut own) = (0.0, 0.0, 0);
    for run in bounds.chunk_by(|a, b| a == b) {
        if run.len() > 1 {
            frequent += 1.0;
            frequent_share += (run.len() - 1) as f64 / HISTOGRAM_RANGES as f64;
        }
        if run[0] == key {
            own = run.len();
        }
    }
    if own > 1 {
        return (own - 1) as f64 / HISTOGRAM_RANGES as f64;
    }
    (1.0 - frequent_share) / (stats.distinct as f64 - frequent).max(1.0)
}

fn share_between(c: usize, ends: Ends, cols: &[Col]) -> f64 {
    let Some((table, stats)) = column(cols, c) else {
        return ends.iter().flatten().map(|_| UNKNOWN).product();
    };
    let filled = (table.rows - stats.nulls) as f64 / table.rows as f64;
    // Where each end cuts the sorted values, as a share of them.
    let cut = |end: Option<(&BoundExpr, bool)>, upper: bool| match end {
        None => Some(if upper { 1.0 } else { 0.0 }),
        Some((BoundExpr::Literal(Value::Null), _)) => Some(if upper { 0.0 } else { 1.0 }),
        Some((BoundExpr::Literal(v), inclusive)) => {
            let key = histogram_key(v);
            let equal = if inclusive == upper {
                literal_share(stats, &key)
            } else {
                0.0
            };
            Some(share_below(stats, &key) + equal)
        }
        Some(_) => None,
    };
    let kept = match (cut(ends[0], false), cut(ends[1], true)) {
        (Some(from), Some(to)) => to - from,
        (Some(from), None) => (1.0 - from) * UNKNOWN,
        (None, Some(to)) => to * UNKNOWN,
        (None, None) => UNKNOWN * UNKNOWN,
    };
    filled * kept.clamp(0.0, 1.0)
}

/// The share of the column's non-NULL values that sort before this key.
fn share_below(stats: &ColumnStatistics, key: &[u8]) -> f64 {
    let bounds = &stats.bounds;
    let n = bounds.partition_point(|b| b.as_slice() < key);
    if n == 0 {
        return 0.0;
    }
    if n == bounds.len() {
        return 1.0;
    }
    let (from, to) = (&bounds[n - 1], &bounds[n]);
    let part = match (integer(from), integer(key), integer(to)) {
        (Some(from), Some(x), Some(to)) => {
            // Subtracted as integers: as f64, neighbours this large would be equal.
            (x - from) as f64 / (to - from) as f64
        }
        _ if to.as_slice() == key => 1.0,
        _ => 0.5,
    };
    ((n - 1) as f64 + part) / HISTOGRAM_RANGES as f64
}

/// The number in the key of an INTEGER.
fn integer(key: &[u8]) -> Option<u64> {
    let raw: [u8; 8] = key.get(1..)?.try_into().ok()?;
    Some(u64::from_be_bytes(raw))
}

/// Reading a whole table.
pub fn scan(table: &TableStatistics) -> Estimate {
    // A scan reads its pages in the same order every time, so with fewer cache pages than
    // that, each one is gone again before its turn comes.
    let page = if table.pages as usize <= DEFAULT_CACHE_PAGES {
        PAGE_IN_MEMORY
    } else {
        SCAN_PAGE
    };
    Estimate {
        rows: table.rows as f64,
        cost: f64::from(table.pages) * page + table.rows as f64 * SCAN_ROW,
        startup: 0.0,
    }
}

/// Reading the rows that have a word, through a full-text index.
pub fn text_search(table: &TableStatistics) -> Estimate {
    let rows = at_least_one(table.rows as f64 * WORD);
    let from_file = (1.0 - DEFAULT_CACHE_PAGES as f64 / f64::from(table.pages.max(1))).max(0.0);
    Estimate {
        rows,
        cost: LOOKUP + rows * (INDEX_ROW + PAGE_IN_MEMORY + from_file * PAGE_FROM_FILE),
        startup: 0.0,
    }
}

/// Reading the part of a table an index range finds. `cols` are the table's columns.
pub fn index_read(
    table: &Arc<TableStatistics>,
    index: Option<&IndexInfo>,
    range: &IndexRange,
) -> Estimate {
    let cols = columns_of(Some(table), table.columns.len());
    let all = table.rows as f64;
    let found = index.and_then(|i| table.indexes.get(&i.id));
    let mut equal: f64 = range
        .equal
        .iter()
        .map(|(c, value)| share_equal(*c, plain(value), &cols))
        .product();
    if let (2.., Some(found)) = (range.equal.len(), found) {
        // Columns that go together, such as city and country, are not independent.
        equal = equal.max(1.0 / (found.distinct[range.equal.len() - 1] as f64).max(1.0));
    }
    let rest = share_of_all(&range.rest_conditions(), &cols);
    let mut rows = at_least_one(all * equal * rest);
    if index.is_some_and(|i| i.unique && i.columns.len() == range.equal.len()) {
        rows = 1.0;
    }
    let lookups = range
        .list
        .as_ref()
        .map_or(1.0, |(_, list)| list.len() as f64);
    // How scattered the rows are; an index made since the last ANALYZE is taken to be
    // completely scattered.
    let changes = found.map_or(1.0, |f| f.page_changes as f64 / all);
    let pages = f64::from(table.pages);
    let from_file = (1.0 - DEFAULT_CACHE_PAGES as f64 / pages).max(0.0);
    let page = PAGE_IN_MEMORY + from_file * PAGE_FROM_FILE;
    Estimate {
        rows,
        cost: lookups * LOOKUP + rows * INDEX_ROW + (rows * changes).max(1.0) * page,
        startup: 0.0,
    }
}

/// In an index join the value is a column of the *other* table: nothing is known about
/// it, and its position must not be read as one of this table's.
fn plain(value: &BoundExpr) -> &BoundExpr {
    const NOTHING: &BoundExpr = &BoundExpr::Outer {
        level: 1,
        column: 0,
    };
    match value {
        BoundExpr::Literal(_) => value,
        _ => NOTHING,
    }
}

/// Reading one end of an index.
pub fn index_ends(ends: usize) -> Estimate {
    let cost = ends as f64 * (LOOKUP + INDEX_ROW + PAGE_IN_MEMORY + PAGE_FROM_FILE);
    Estimate {
        rows: 1.0,
        cost,
        startup: cost,
    }
}
