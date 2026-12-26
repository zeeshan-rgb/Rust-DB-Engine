//! Executor: runs plans and statements against a [`Database`] (design note §9).
//!
//! **Pull-based (decision D3, "Volcano").** Each plan step is an [`Operator`] that,
//! when asked for its next row, asks the step below as often as it needs to. Rows
//! stream one at a time; only Sort holds them all. Limit stops asking once it has
//! enough, so `LIMIT 10` reads only as much of the table as it takes to find ten rows.
//! Every table row travels with the row id it came from, which UPDATE and DELETE
//! need. Rows Aggregate makes (group rows) and joined rows have no row id.
//!
//! **Check first, then write (decision D1).** INSERT, UPDATE and DELETE work out every
//! new row and check it (types, NOT NULL, key sizes, unique keys through the unique
//! indexes, the PRIMARY KEY's among them, also against each other) before changing
//! anything. A statement refused by those checks changes nothing.
//! A failure while writing (a disk error) undoes the whole statement: it runs inside a
//! transaction (Phase 6), or inside a statement mark when `BEGIN` is open (Phase 7).
//!
//! **Triggers (Phase 13).** When all rows of an INSERT, UPDATE or DELETE are written, the
//! table's triggers run: row by row, for each row in the order of their names. What they
//! do belongs to the statement: if a trigger fails, all of it is undone.
//!
//! **Subqueries (Phase 4b part 3, design note §6).** An expression that holds a
//! subquery runs the subquery's plan from inside the operator evaluating it, with the
//! row being evaluated pushed on the environment's stack of outer rows. A subquery
//! that is not correlated runs once per statement, the first time it is needed, and
//! its answer is kept; a correlated one runs again for each row. EXISTS and a scalar
//! subquery stop pulling rows as soon as the answer is known. Subqueries only read,
//! and UPDATE, DELETE and INSERT ... SELECT run them all before writing anything, so
//! they see the tables as they were before the statement.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::time::Instant;

use rustdb_catalog::words::terms;
use rustdb_catalog::{
    encode_key, Database, DefinitionKind, IndexInfo, IndexScan, KeyBound, Row, RowId, TableScan,
    Value,
};
use rustdb_common::{Error, Result};
use rustdb_sql::{BinaryOp, Statement, TriggerEvent};

use crate::binder::{
    bind_trigger, parse_definition, Aggregate, AggregateFunction, BoundAction, BoundStatement,
    BoundTrigger, JoinKind, SortKey,
};
use crate::expr::{compare, in_result, BoundExpr, BoundSubquery, Env, SubqueryKind};
use crate::names::Names;
use crate::planner::{
    explain_rows, explain_select, plan_select_with, rows, Actuals, IndexEnd, IndexRange,
    JoinMethod, Optimizer, Plan,
};

/// What a statement produced.
#[derive(Debug, Clone, PartialEq)]
pub enum StatementResult {
    /// SELECT: the column names and the rows.
    Rows {
        columns: Vec<String>,
        rows: Vec<Row>,
    },
    /// INSERT, UPDATE, DELETE: how many rows were changed.
    Affected { count: u64 },
    /// CREATE TABLE, DROP TABLE, CREATE DATABASE, and the index statements.
    Done { message: String },
    /// EXPLAIN: the plan, one step per line, each line ending in a newline.
    Explain { plan: String },
}

/// A row and the id of the stored row it came from; `None` for a group row, which
/// no stored row stands behind.
pub type Tuple = (Option<RowId>, Row);

/// One running plan step.
pub trait Operator {
    /// The next row, or `None` when there are no more. `env` holds the database, and
    /// is passed on to every expression the step evaluates.
    fn next(&mut self, env: &mut Env) -> Result<Option<Tuple>>;
}

/// Builds the operators for `plan`. Nothing is read until the first `next`.
pub fn start(plan: &Plan, db: &Database) -> Result<Box<dyn Operator>> {
    build(plan, db, None, &mut 0)
}

/// Builds the plan of subquery `id` (0: the main query), measuring every step if this
/// is an EXPLAIN ANALYZE.
fn start_measured(plan: &Plan, env: &mut Env, id: usize) -> Result<Box<dyn Operator>> {
    let meter = env.meter.clone();
    build(plan, env.db()?, meter.as_ref().map(|m| (m, id)), &mut 0)
}

/// `step` counts the steps built so far, in the order EXPLAIN prints them: a step, then
/// its left side, then its right side.
fn build(
    plan: &Plan,
    db: &Database,
    meter: Option<(&Rc<RefCell<Actuals>>, usize)>,
    step: &mut usize,
) -> Result<Box<dyn Operator>> {
    let number = *step;
    *step += 1;
    let mut input = |plan: &Plan| build(plan, db, meter, step);
    let operator: Box<dyn Operator> = match plan {
        Plan::Scan { table } => Box::new(Scan(db.scan(table)?)),
        Plan::IndexScan {
            table,
            range,
            backwards,
        } => Box::new(IndexReader {
            table: table.clone(),
            range: range.clone(),
            backwards: *backwards,
            state: ReaderState::New,
        }),
        Plan::TextSearch { index, query, .. } => Box::new(WordReader {
            index: index.clone(),
            query: query.clone(),
            scan: None,
        }),
        Plan::View { plan, .. } => Box::new(ViewReader(input(plan)?)),
        Plan::IndexEnds { ends, .. } => Box::new(EndsReader(Some(ends.clone()))),
        Plan::Filter {
            input: from,
            predicate,
        } => Box::new(Filter {
            input: input(from)?,
            predicate: predicate.clone(),
        }),
        Plan::Aggregate {
            input: from,
            keys,
            aggregates,
        } => Box::new(Grouper {
            input: input(from)?,
            keys: keys.clone(),
            aggregates: aggregates.clone(),
            groups: None,
        }),
        Plan::Sort { input: from, keys } => Box::new(Sort {
            input: input(from)?,
            keys: keys.clone(),
            limit: None,
            sorted: None,
        }),
        Plan::TopN {
            input: from,
            keys,
            limit,
        } => Box::new(Sort {
            input: input(from)?,
            keys: keys.clone(),
            limit: Some(*limit),
            sorted: None,
        }),
        Plan::Limit { input: from, limit } => Box::new(Limit {
            input: input(from)?,
            left: *limit,
        }),
        Plan::Project {
            input: from,
            columns,
        } => Box::new(Project {
            input: input(from)?,
            columns: columns.clone(),
        }),
        Plan::Join {
            left,
            left_offset,
            kind,
            on,
            offset,
            width,
            method,
        } => {
            let left = input(left)?;
            let layout = Layout {
                left_offset: *left_offset,
                offset: *offset,
                width: *width,
            };
            match method {
                JoinMethod::Index { lookup, filter, .. } => Box::new(IndexJoin {
                    left,
                    layout,
                    kind: *kind,
                    on: on.clone(),
                    lookup: lookup.as_ref().clone(),
                    filter: filter.clone(),
                    current: None,
                }),
                JoinMethod::NestedLoop { right } => Box::new(Join {
                    left,
                    right_input: input(right)?,
                    layout,
                    kind: *kind,
                    on: on.clone(),
                    keys: None,
                    right: None,
                    current: None,
                }),
                JoinMethod::Hash { right, keys } => Box::new(Join {
                    left,
                    right_input: input(right)?,
                    layout,
                    kind: *kind,
                    on: on.clone(),
                    keys: Some(HashKeys {
                        left: keys.iter().map(|&(l, _)| l).collect(),
                        right: keys.iter().map(|&(_, r)| r - offset).collect(),
                        map: HashMap::new(),
                    }),
                    right: None,
                    current: None,
                }),
            }
        }
    };
    Ok(match meter {
        None => operator,
        Some((meter, id)) => Box::new(Measured {
            inner: operator,
            meter: Rc::clone(meter),
            key: (id, number),
            started: false,
        }),
    })
}

/// Counts a step's rows and time for EXPLAIN ANALYZE.
struct Measured {
    inner: Box<dyn Operator>,
    meter: Rc<RefCell<Actuals>>,
    key: (usize, usize),
    started: bool,
}

impl Operator for Measured {
    fn next(&mut self, env: &mut Env) -> Result<Option<Tuple>> {
        let begin = Instant::now();
        let result = self.inner.next(env);
        let mut meter = self.meter.borrow_mut();
        let actual = meter.entry(self.key).or_default();
        actual.time += begin.elapsed();
        actual.runs += u64::from(!self.started);
        actual.rows += u64::from(matches!(result, Ok(Some(_))));
        self.started = true;
        result
    }
}

struct Scan(TableScan);

impl Operator for Scan {
    fn next(&mut self, env: &mut Env) -> Result<Option<Tuple>> {
        Ok(self.0.next(env.db()?)?.map(|(rid, row)| (Some(rid), row)))
    }
}

/// The IndexScan step. The range's values are worked out on the first `next`: once per
/// statement, or once per outer row in a correlated subquery, which starts its plan
/// again for each.
struct IndexReader {
    table: String,
    range: IndexRange,
    backwards: bool,
    state: ReaderState,
}

enum ReaderState {
    New,
    /// The scan running now, and the parts of the index to read after it: one per value
    /// of an IN list.
    Index(IndexScan, VecDeque<(KeyBound, KeyBound)>),
    /// A value of the range failed (`id = 1 / 0`), so read every row and let the
    /// Filter above fail as it would without the index: at the first row that gets
    /// that far, and not at all in an empty table.
    Table(TableScan),
    Empty,
}

impl IndexReader {
    fn start(&self, env: &mut Env) -> Result<ReaderState> {
        Ok(match index_bounds(&self.range, &[], env) {
            Ok(bounds) => {
                let mut bounds = VecDeque::from(bounds);
                match bounds.pop_front() {
                    Some(first) => ReaderState::Index(self.scan(first, env)?, bounds),
                    None => ReaderState::Empty,
                }
            }
            Err(Error::InvalidInput(_)) => ReaderState::Table(env.db()?.scan(&self.table)?),
            Err(e) => return Err(e),
        })
    }

    fn scan(&self, (lower, upper): (KeyBound, KeyBound), env: &mut Env) -> Result<IndexScan> {
        let scan = env.db()?.index_scan(&self.range.index, lower, upper)?;
        Ok(if self.backwards {
            scan.backwards()
        } else {
            scan
        })
    }
}

impl Operator for IndexReader {
    fn next(&mut self, env: &mut Env) -> Result<Option<Tuple>> {
        if matches!(self.state, ReaderState::New) {
            self.state = self.start(env)?;
        }
        let found = loop {
            let next = match &mut self.state {
                ReaderState::Index(scan, rest) => match scan.next(env.db()?)? {
                    Some(found) => break Some(found),
                    None => rest.pop_front(),
                },
                ReaderState::Table(scan) => break scan.next(env.db()?)?,
                ReaderState::New | ReaderState::Empty => break None,
            };
            let Some(bounds) = next else { break None };
            let scan = self.scan(bounds, env)?;
            if let ReaderState::Index(old, _) = &mut self.state {
                *old = scan;
            }
        };
        Ok(found.map(|(rid, row)| (Some(rid), row)))
    }
}

/// The TextSearch step. Of the words to look for it reads the longest one: most likely the
/// rarest. One written `word*` stands for many, so it is the last choice.
struct WordReader {
    index: String,
    query: BoundExpr,
    /// `Some(None)`: there is nothing to look for, so nothing is found.
    scan: Option<Option<IndexScan>>,
}

impl Operator for WordReader {
    fn next(&mut self, env: &mut Env) -> Result<Option<Tuple>> {
        if self.scan.is_none() {
            let term = match self.query.eval(&[], env)? {
                Value::Text(query) => terms(&query)
                    .into_iter()
                    .max_by_key(|t| (!t.prefix, t.word.len())),
                _ => None,
            };
            self.scan = Some(match term {
                Some(term) => Some(env.db()?.word_scan(&self.index, &term)?),
                None => None,
            });
        }
        let Some(Some(scan)) = &mut self.scan else {
            return Ok(None);
        };
        let found = scan.next(env.db()?)?;
        Ok(found.map(|(rid, row)| (Some(rid), row)))
    }
}

/// The View step. Its rows are not stored rows.
struct ViewReader(Box<dyn Operator>);

impl Operator for ViewReader {
    fn next(&mut self, env: &mut Env) -> Result<Option<Tuple>> {
        Ok(self.0.next(env)?.map(|(_, row)| (None, row)))
    }
}

/// The IndexEnds step: one row of MINs and MAXs. NULLs sort first in an index and are
/// skipped by both, so MIN reads the first entry after them, and MAX the last entry.
struct EndsReader(Option<Vec<IndexEnd>>);

impl Operator for EndsReader {
    fn next(&mut self, env: &mut Env) -> Result<Option<Tuple>> {
        let Some(ends) = self.0.take() else {
            return Ok(None);
        };
        let mut row = Row::with_capacity(ends.len());
        for end in ends {
            let db = env.db()?;
            let after_nulls = KeyBound::Excluded(encode_key(&[Value::Null]));
            let mut scan = db.index_scan(&end.index, after_nulls, KeyBound::Unbounded)?;
            if end.function == AggregateFunction::Max {
                scan = scan.backwards();
            }
            let found = scan.next(db)?.and_then(|(_, r)| r.get(end.column).cloned());
            row.push(found.unwrap_or(Value::Null));
        }
        Ok(Some((None, row)))
    }
}

/// The parts of an index that a range covers, as first and last keys: one, or one per
/// different value of an IN list, in key order. A NULL value finds nothing: a comparison
/// with NULL is never TRUE. `row` is the left row of an index join.
fn index_bounds(
    range: &IndexRange,
    row: &[Value],
    env: &mut Env,
) -> Result<Vec<(KeyBound, KeyBound)>> {
    let mut prefix = Vec::new();
    for (_, value) in &range.equal {
        let value = value.eval(row, env)?;
        if value.is_null() {
            return Ok(Vec::new());
        }
        prefix.extend(encode_key(&[value]));
    }
    if let Some((_, list)) = &range.list {
        let mut keys = BTreeSet::new();
        for value in list {
            let value = value.eval(row, env)?;
            if !value.is_null() {
                let mut key = prefix.clone();
                key.extend(encode_key(&[value]));
                keys.insert(key);
            }
        }
        let both = |key: Vec<u8>| (KeyBound::Included(key.clone()), KeyBound::Included(key));
        return Ok(keys.into_iter().map(both).collect());
    }
    // A bound covers every key that starts with it, so the equal columns alone are
    // both ends when the next column has no range on that side.
    let whole = if range.equal.is_empty() {
        KeyBound::Unbounded
    } else {
        KeyBound::Included(prefix.clone())
    };
    let mut ends = [whole.clone(), whole];
    for (end, limit) in ends.iter_mut().zip([&range.lower, &range.upper]) {
        let Some(limit) = limit else { continue };
        let value = limit.value.eval(row, env)?;
        if value.is_null() {
            return Ok(Vec::new());
        }
        let mut key = prefix.clone();
        key.extend(encode_key(&[value]));
        *end = if limit.inclusive {
            KeyBound::Included(key)
        } else {
            KeyBound::Excluded(key)
        };
    }
    if range.lower.is_none() && range.upper.is_some() {
        // NULLs sort first and `column < value` is never TRUE for them: skip them.
        prefix.extend(encode_key(&[Value::Null]));
        ends[0] = KeyBound::Excluded(prefix);
    }
    let [lower, upper] = ends;
    Ok(vec![(lower, upper)])
}

/// Where a join puts its two sides in the joined row. Every column keeps the position
/// it has with the tables in the order written, whatever order they are joined in;
/// places of tables not joined yet hold NULL.
#[derive(Clone, Copy)]
struct Layout {
    left_offset: usize,
    offset: usize,
    width: usize,
}

impl Layout {
    /// A left row, moved to its place, with NULLs for the table.
    fn left(&self, mut row: Row) -> Row {
        if self.left_offset > 0 {
            row.splice(0..0, std::iter::repeat_n(Value::Null, self.left_offset));
        }
        row.resize(row.len().max(self.offset + self.width), Value::Null);
        row
    }

    /// `left` (from [`Layout::left`]) with the table's row in its place.
    fn joined(&self, left: &[Value], right: &[Value]) -> Row {
        let mut row = Vec::with_capacity(left.len());
        row.extend_from_slice(&left[..self.offset]);
        row.extend_from_slice(right);
        row.extend_from_slice(&left[self.offset + self.width..]);
        row
    }
}

/// Whether a row or a pair is kept: only TRUE keeps it, not FALSE and not NULL; no
/// condition keeps all. Of conditions joined by AND, those after the first that is not
/// TRUE are not worked out: the planner relies on that (`safe_first` in `planner.rs`).
fn is_true(condition: Option<&BoundExpr>, row: &[Value], env: &mut Env) -> Result<bool> {
    match condition {
        None => Ok(true),
        Some(BoundExpr::Binary {
            op: BinaryOp::And,
            left,
            right,
        }) => Ok(is_true(Some(left), row, env)? && is_true(Some(right), row, env)?),
        Some(c) => Ok(c.eval(row, env)? == Value::Boolean(true)),
    }
}

/// The IndexJoin step (Phase 8): looks each left row's matches up in an index of the
/// joined table. Gives the rows in left-row order; the matches of one left row come in
/// index order.
struct IndexJoin {
    left: Box<dyn Operator>,
    layout: Layout,
    kind: JoinKind,
    on: Option<BoundExpr>,
    lookup: IndexRange,
    filter: Option<BoundExpr>,
    /// The left row in its place, its lookup (`None` for a NULL key), and whether
    /// anything has matched yet.
    current: Option<(Row, Option<IndexScan>, bool)>,
}

impl Operator for IndexJoin {
    fn next(&mut self, env: &mut Env) -> Result<Option<Tuple>> {
        loop {
            if self.current.is_none() {
                let Some((_, row)) = self.left.next(env)? else {
                    return Ok(None);
                };
                let row = self.layout.left(row);
                let mut scan = None;
                if let Some((lower, upper)) = index_bounds(&self.lookup, &row, env)?.pop() {
                    scan = Some(env.db()?.index_scan(&self.lookup.index, lower, upper)?);
                }
                self.current = Some((row, scan, false));
            }
            let Some((left, scan, matched)) = &mut self.current else {
                continue;
            };
            while let Some((_, right)) = match scan {
                Some(scan) => scan.next(env.db()?)?,
                None => None,
            } {
                if !is_true(self.filter.as_ref(), &right, env)? {
                    continue;
                }
                let joined = self.layout.joined(left, &right);
                if is_true(self.on.as_ref(), &joined, env)? {
                    *matched = true;
                    return Ok(Some((None, joined)));
                }
            }
            if let Some((left, _, matched)) = self.current.take() {
                if self.kind == JoinKind::Left && !matched {
                    return Ok(Some((None, left)));
                }
            }
        }
    }
}

/// The NestedLoopJoin and HashJoin steps (Phase 4b part 2 design note §6). Reads the
/// joined table into memory on the first `next`, then streams the left rows: for
/// each, it walks the table rows it has to try, in scan order, and hands out every
/// pair that ON keeps, one at a time.
///
/// The two algorithms differ only in which table rows are tried for a left row:
/// nested loops try all of them; a hash join only those with the left row's key
/// values, found in a hash map. Everything else (ON, padding, order) is shared, so
/// both give the same rows in the same order.
struct Join {
    left: Box<dyn Operator>,
    /// The joined table's rows, already without those an early condition drops.
    right_input: Box<dyn Operator>,
    layout: Layout,
    kind: JoinKind,
    on: Option<BoundExpr>,
    /// Hash join only.
    keys: Option<HashKeys>,
    /// The table's rows, read on the first `next`.
    right: Option<Vec<Row>>,
    current: Option<Current>,
}

/// A hash join's key columns and its map from key values to table rows.
struct HashKeys {
    /// Positions in the left row.
    left: Vec<usize>,
    /// Positions in the table's row, paired with `left`.
    right: Vec<usize>,
    /// Key values → the table rows that have them, as positions in `Join::right`,
    /// in scan order. Rows with a NULL in a key column are not in it.
    map: HashMap<Vec<String>, Vec<usize>>,
}

/// The key values of `row` at `columns`, or `None` if one is NULL (`=` with NULL is
/// never TRUE, so such a row matches nothing). The same text key as GROUP BY and the
/// primary key check, so `1` and `'1'` never meet.
fn hash_key(row: &[Value], columns: &[usize]) -> Option<Vec<String>> {
    columns
        .iter()
        .map(|&c| match &row[c] {
            Value::Null => None,
            value => Some(key_of(value)),
        })
        .collect()
}

/// The left row being joined, the table rows to try for it, and how far along.
struct Current {
    row: Row,
    /// `None`: every table row (nested loops). `Some`: these, in scan order.
    tries: Option<Vec<usize>>,
    /// The next entry of `tries` (or the next table row) to try.
    at: usize,
    /// Whether any table row has matched it yet.
    matched: bool,
}

impl Join {
    fn read_table(&mut self, env: &mut Env) -> Result<()> {
        // Read before the first left row, so no two scans are open at once.
        let mut rows = Vec::new();
        while let Some((_, row)) = self.right_input.next(env)? {
            if let Some(keys) = &mut self.keys {
                if let Some(key) = hash_key(&row, &keys.right) {
                    keys.map.entry(key).or_default().push(rows.len());
                }
            }
            env.keep(&row)?;
            rows.push(row);
        }
        self.right = Some(rows);
        Ok(())
    }
}

impl Operator for Join {
    fn next(&mut self, env: &mut Env) -> Result<Option<Tuple>> {
        if self.right.is_none() {
            self.read_table(env)?;
        }
        let right = self.right.as_deref().unwrap_or(&[]);
        loop {
            if self.current.is_none() {
                let Some((_, row)) = self.left.next(env)? else {
                    return Ok(None);
                };
                let row = self.layout.left(row);
                let tries = self.keys.as_ref().map(|keys| {
                    hash_key(&row, &keys.left)
                        .and_then(|key| keys.map.get(&key).cloned())
                        .unwrap_or_default()
                });
                self.current = Some(Current {
                    row,
                    tries,
                    at: 0,
                    matched: false,
                });
            }
            let Some(current) = self.current.as_mut() else {
                continue;
            };
            loop {
                let next = match &current.tries {
                    None => Some(current.at).filter(|&i| i < right.len()),
                    Some(tries) => tries.get(current.at).copied(),
                };
                let Some(i) = next else { break };
                current.at += 1;
                // The pairs of two tables in memory: no scan checks for these.
                env.db()?.check_stop()?;
                let joined = self.layout.joined(&current.row, &right[i]);
                if is_true(self.on.as_ref(), &joined, env)? {
                    current.matched = true;
                    return Ok(Some((None, joined)));
                }
            }
            // Every candidate tried. LEFT keeps an unmatched left row, padded.
            if let Some(Current { row, matched, .. }) = self.current.take() {
                if self.kind == JoinKind::Left && !matched {
                    return Ok(Some((None, row)));
                }
            }
        }
    }
}

struct Filter {
    input: Box<dyn Operator>,
    predicate: BoundExpr,
}

impl Operator for Filter {
    fn next(&mut self, env: &mut Env) -> Result<Option<Tuple>> {
        while let Some((rid, row)) = self.input.next(env)? {
            if is_true(Some(&self.predicate), &row, env)? {
                return Ok(Some((rid, row)));
            }
        }
        Ok(None)
    }
}

/// The Aggregate step (decision D5: hash aggregation). Reads all its input on the
/// first `next`, keeping one set of running values per group, then hands out one
/// group row per group in the order the groups were first seen.
struct Grouper {
    input: Box<dyn Operator>,
    keys: Vec<usize>,
    aggregates: Vec<Aggregate>,
    /// Filled on the first `next`.
    groups: Option<std::vec::IntoIter<Row>>,
}

impl Grouper {
    fn group_all(&mut self, env: &mut Env) -> Result<Vec<Row>> {
        // Each group: its key values and one running value per aggregate. `index`
        // finds a group by its key; NULL keys are all one group.
        let mut groups: Vec<(Row, Vec<Running>)> = Vec::new();
        let mut index: HashMap<Vec<String>, usize> = HashMap::new();
        let fresh = |aggregates: &[Aggregate]| -> Vec<Running> {
            aggregates.iter().map(Running::new).collect()
        };
        while let Some((_, row)) = self.input.next(env)? {
            let key: Vec<String> = self.keys.iter().map(|&k| key_of(&row[k])).collect();
            let g = match index.get(&key) {
                Some(&g) => g,
                None => {
                    let values: Row = self.keys.iter().map(|&k| row[k].clone()).collect();
                    env.keep(&values)?;
                    groups.push((values, fresh(&self.aggregates)));
                    index.insert(key, groups.len() - 1);
                    groups.len() - 1
                }
            };
            for (running, aggregate) in groups[g].1.iter_mut().zip(&self.aggregates) {
                let value = match &aggregate.arg {
                    None => None, // COUNT(*): counts the row itself.
                    Some(arg) => Some(arg.eval(&row, env)?),
                };
                running.add(value, aggregate)?;
            }
        }
        // Without GROUP BY the whole input is one group, even when it is empty.
        if self.keys.is_empty() && groups.is_empty() {
            groups.push((Vec::new(), fresh(&self.aggregates)));
        }
        let whole = |(mut row, running): (Row, Vec<Running>)| {
            for running in running {
                row.push(running.finish()?);
            }
            Ok(row)
        };
        groups.into_iter().map(whole).collect()
    }
}

impl Operator for Grouper {
    fn next(&mut self, env: &mut Env) -> Result<Option<Tuple>> {
        if self.groups.is_none() {
            self.groups = Some(self.group_all(env)?.into_iter());
        }
        Ok(self
            .groups
            .as_mut()
            .and_then(Iterator::next)
            .map(|row| (None, row)))
    }
}

/// The running value of one aggregate over one group. NULL inputs are skipped by
/// all of them; only `COUNT(*)` (no argument) counts every row.
enum Running {
    Count(i64),
    /// `None` until the first non-NULL value; INTEGER or REAL.
    Sum(Option<Value>),
    /// The sum of the INTEGERs, which is exact, that of the REALs, and how many values.
    Avg(i128, f64, u64),
    Min(Option<Value>),
    Max(Option<Value>),
}

impl Running {
    fn new(aggregate: &Aggregate) -> Running {
        match aggregate.function {
            AggregateFunction::Count => Running::Count(0),
            AggregateFunction::Sum => Running::Sum(None),
            AggregateFunction::Avg => Running::Avg(0, 0.0, 0),
            AggregateFunction::Min => Running::Min(None),
            AggregateFunction::Max => Running::Max(None),
        }
    }

    /// Takes in one row's value of the argument (`None` for `COUNT(*)`).
    fn add(&mut self, value: Option<Value>, aggregate: &Aggregate) -> Result<()> {
        let value = match value {
            None => {
                if let Running::Count(n) = self {
                    *n += 1;
                }
                return Ok(());
            }
            Some(Value::Null) => return Ok(()),
            Some(v) => v,
        };
        match self {
            Running::Count(n) => *n += 1,
            Running::Sum(sum) => {
                *sum = Some(match (sum.take(), value) {
                    (None, value @ (Value::Integer(_) | Value::Real(_))) => value,
                    (Some(Value::Integer(a)), Value::Integer(b)) => {
                        Value::Integer(a.checked_add(b).ok_or_else(|| {
                            Error::InvalidInput(format!("integer overflow in {}", aggregate.text))
                        })?)
                    }
                    (Some(Value::Real(a)), Value::Real(b)) => Value::real(a + b).map_err(|_| {
                        Error::InvalidInput(format!("REAL overflow in {}", aggregate.text))
                    })?,
                    (_, value) => return Err(not_a_number(&value, aggregate)),
                });
            }
            Running::Avg(whole, real, n) => {
                match value {
                    Value::Integer(v) => *whole += i128::from(v),
                    Value::Real(v) => *real += v,
                    value => return Err(not_a_number(&value, aggregate)),
                }
                *n += 1;
            }
            Running::Min(best) | Running::Max(best) => {
                let want = if matches!(aggregate.function, AggregateFunction::Min) {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
                let better = match best {
                    None => true,
                    Some(b) => compare(&value, b)? == want,
                };
                if better {
                    *best = Some(value);
                }
            }
        }
        Ok(())
    }

    /// The aggregate's value: that of no values is NULL, but COUNT is 0.
    fn finish(self) -> Result<Value> {
        Ok(match self {
            Running::Count(n) => Value::Integer(n),
            Running::Avg(_, _, 0) => Value::Null,
            Running::Avg(whole, real, n) => {
                return Value::real((whole as f64 + real) / n as f64)
                    .map_err(|_| Error::InvalidInput("REAL overflow in AVG".into()))
            }
            Running::Sum(v) | Running::Min(v) | Running::Max(v) => v.unwrap_or(Value::Null),
        })
    }
}

fn not_a_number(value: &Value, aggregate: &Aggregate) -> Error {
    Error::InvalidInput(format!("internal error: {} got {value}", aggregate.text))
}

/// The Sort step; with `limit`, the TopN step, which gives the first `limit` rows of the
/// same order. It keeps at most about twice that many rows: whenever that is reached, it
/// sorts them and drops the rest.
struct Sort {
    input: Box<dyn Operator>,
    keys: Vec<SortKey>,
    limit: Option<u64>,
    /// Filled on the first `next`: every input row, sorted.
    sorted: Option<std::vec::IntoIter<Tuple>>,
}

impl Operator for Sort {
    fn next(&mut self, env: &mut Env) -> Result<Option<Tuple>> {
        if self.limit == Some(0) {
            return Ok(None); // As Limit does: the input is not asked at all.
        }
        if self.sorted.is_none() {
            let limit = self
                .limit
                .map_or(usize::MAX, |n| usize::try_from(n).unwrap_or(usize::MAX));
            let most = limit.saturating_mul(2).max(256);
            // The last row that can still be among the first `limit`, once known.
            let mut worst: Option<Vec<Value>> = None;
            // Each row's key values are computed once (a key can be an expression,
            // through an alias), then the rows are sorted on them.
            let mut all: Vec<(Vec<Value>, Tuple)> = Vec::new();
            let mut held = 0;
            while let Some(tuple) = self.input.next(env)? {
                let key = self
                    .keys
                    .iter()
                    .map(|k| k.expr.eval(&tuple.1, env))
                    .collect::<Result<Vec<Value>>>()?;
                // A row that ties with the worst one comes after it, so it is out too.
                if let Some(worst) = &worst {
                    if sort_order(&self.keys, &key, worst) != Ordering::Less {
                        continue;
                    }
                }
                held += env.keep(&tuple.1)?;
                all.push((key, tuple));
                if all.len() >= most {
                    all.sort_by(|(a, _), (b, _)| sort_order(&self.keys, a, b));
                    all.truncate(limit);
                    worst = all.last().map(|(key, _)| key.clone());
                    env.give_back(held);
                    held = 0;
                    for (_, (_, row)) in &all {
                        held += env.keep(row)?;
                    }
                }
            }
            // `sort_by` is stable: rows with equal keys keep their scan order.
            all.sort_by(|(a, _), (b, _)| sort_order(&self.keys, a, b));
            all.truncate(limit);
            let sorted: Vec<Tuple> = all.into_iter().map(|(_, tuple)| tuple).collect();
            self.sorted = Some(sorted.into_iter());
        }
        Ok(self.sorted.as_mut().and_then(Iterator::next))
    }
}

/// Orders two rows by their key values (`a[i]` is the value of `keys[i]`). NULL is
/// the smallest value, so NULLs come first in ASC and last in DESC.
fn sort_order(keys: &[SortKey], a: &[Value], b: &[Value]) -> Ordering {
    for (i, key) in keys.iter().enumerate() {
        let (x, y) = (&a[i], &b[i]);
        let ord = match (x.is_null(), y.is_null()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            // One column holds one type, so this cannot fail; treat a failure as equal
            // rather than panic inside the sort.
            (false, false) => compare(x, y).unwrap_or(Ordering::Equal),
        };
        let ord = if key.descending { ord.reverse() } else { ord };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

struct Limit {
    input: Box<dyn Operator>,
    left: u64,
}

impl Operator for Limit {
    fn next(&mut self, env: &mut Env) -> Result<Option<Tuple>> {
        if self.left == 0 {
            return Ok(None); // Enough: the input is not asked again.
        }
        let next = self.input.next(env)?;
        if next.is_some() {
            self.left -= 1;
        }
        Ok(next)
    }
}

struct Project {
    input: Box<dyn Operator>,
    columns: Vec<BoundExpr>,
}

impl Operator for Project {
    fn next(&mut self, env: &mut Env) -> Result<Option<Tuple>> {
        let Some((rid, row)) = self.input.next(env)? else {
            return Ok(None);
        };
        let out = self
            .columns
            .iter()
            .map(|c| c.eval(&row, env))
            .collect::<Result<Row>>()?;
        Ok(Some((rid, out)))
    }
}

/// A subquery's plan, and once known the answer of one that is not correlated.
pub(crate) struct SubqueryState {
    plan: Rc<Plan>,
    answer: Option<Rc<Answer>>,
}

/// What running a subquery found.
enum Answer {
    /// A scalar subquery's value (NULL for no rows).
    Value(Value),
    /// Whether EXISTS found a row.
    Exists(bool),
    /// All the values of an IN subquery, as keys (one type per column, so the text
    /// key of GROUP BY and the primary key check), kept for one that is not correlated.
    Set {
        keys: HashSet<String>,
        has_null: bool,
        empty: bool,
    },
    /// A correlated IN subquery, run for one `x`: whether it found `x`.
    Member {
        found: bool,
        has_null: bool,
        empty: bool,
    },
}

impl Answer {
    /// The subquery's value; `x` is the IN operand's value.
    fn value(&self, kind: &SubqueryKind, x: Option<&Value>) -> Value {
        let negated = matches!(kind, SubqueryKind::In { negated: true, .. });
        let x_null = x.is_none_or(Value::is_null);
        match self {
            Answer::Value(v) => v.clone(),
            Answer::Exists(found) => Value::Boolean(*found),
            Answer::Set {
                keys,
                has_null,
                empty,
            } => {
                let found = x.is_some_and(|x| !x.is_null() && keys.contains(&key_of(x)));
                in_result(found, x_null, *has_null, *empty, negated)
            }
            Answer::Member {
                found,
                has_null,
                empty,
            } => in_result(*found, x_null, *has_null, *empty, negated),
        }
    }
}

/// The value of a subquery in the row `row` of the query around it.
#[inline(never)]
pub(crate) fn subquery(sub: &BoundSubquery, row: &[Value], env: &mut Env) -> Result<Value> {
    // The IN operand reads the row around the subquery, not the subquery's rows.
    let x = match &sub.kind {
        SubqueryKind::In { expr, .. } => Some(expr.eval(row, env)?),
        _ => None,
    };
    let optimizer = env.optimizer.clone();
    let state = env
        .subqueries
        .entry(sub.id)
        .or_insert_with(|| SubqueryState {
            plan: Rc::new(plan_select_with(&sub.select, &optimizer)),
            answer: None,
        });
    if let Some(answer) = &state.answer {
        return Ok(answer.value(&sub.kind, x.as_ref()));
    }
    let plan = Rc::clone(&state.plan);
    *env.runs.entry(sub.id).or_insert(0) += 1;
    env.outer.push(row.to_vec());
    // What a run keeps in memory is dropped when it ends.
    let memory = env.memory;
    let answer = run_subquery(sub, &plan, x.as_ref(), env);
    env.memory = memory;
    env.outer.pop();
    let answer = answer?;
    let value = answer.value(&sub.kind, x.as_ref());
    if !sub.correlated {
        if let Some(state) = env.subqueries.get_mut(&sub.id) {
            state.answer = Some(Rc::new(answer));
        }
    }
    Ok(value)
}

/// Runs a subquery's plan, pulling only as many rows as its use needs.
fn run_subquery(
    sub: &BoundSubquery,
    plan: &Plan,
    x: Option<&Value>,
    env: &mut Env,
) -> Result<Answer> {
    let mut op = start_measured(plan, env, sub.id)?;
    match &sub.kind {
        SubqueryKind::Exists => Ok(Answer::Exists(op.next(env)?.is_some())),
        SubqueryKind::Scalar => {
            let Some((_, first)) = op.next(env)? else {
                return Ok(Answer::Value(Value::Null));
            };
            if op.next(env)?.is_some() {
                return Err(Error::InvalidInput(
                    "a subquery used as a value returned more than one row".into(),
                ));
            }
            Ok(Answer::Value(
                first.into_iter().next().unwrap_or(Value::Null),
            ))
        }
        SubqueryKind::In { .. } if !sub.correlated => {
            let (mut keys, mut has_null, mut empty) = (HashSet::new(), false, true);
            while let Some((_, row)) = op.next(env)? {
                empty = false;
                match row.first() {
                    None | Some(Value::Null) => has_null = true,
                    Some(v) => {
                        if keys.insert(key_of(v)) {
                            env.keep(&row)?;
                        }
                    }
                }
            }
            Ok(Answer::Set {
                keys,
                has_null,
                empty,
            })
        }
        SubqueryKind::In { .. } => {
            // Correlated: runs for this x only, and stops at a match. A NULL x matches
            // nothing; only whether the set is empty matters then.
            let (mut found, mut has_null, mut empty) = (false, false, true);
            while let Some((_, row)) = op.next(env)? {
                empty = false;
                let Some(x) = x.filter(|x| !x.is_null()) else {
                    break;
                };
                match row.first() {
                    None | Some(Value::Null) => has_null = true,
                    Some(v) => {
                        if compare(x, v)? == Ordering::Equal {
                            found = true;
                            break;
                        }
                    }
                }
            }
            Ok(Answer::Member {
                found,
                has_null,
                empty,
            })
        }
    }
}

/// Runs a plan to the end and returns every row.
pub fn collect(plan: &Plan, env: &mut Env) -> Result<Vec<Tuple>> {
    let mut op = start_measured(plan, env, 0)?;
    let mut out = Vec::new();
    while let Some(tuple) = op.next(env)? {
        env.keep(&tuple.1)?;
        out.push(tuple);
    }
    Ok(out)
}

/// Runs a plan over stored rows to the end and returns every row with its row id.
/// UPDATE, DELETE and the key checks use this; their plans never group, so every row
/// has an id.
fn collect_stored(plan: &Plan, env: &mut Env) -> Result<Vec<(RowId, Row)>> {
    collect(plan, env)?
        .into_iter()
        .map(|(rid, row)| match rid {
            Some(rid) => Ok((rid, row)),
            None => Err(Error::InvalidInput(
                "internal error: a row without a row id reached UPDATE or DELETE".into(),
            )),
        })
        .collect()
}

/// Runs a bound statement. CREATE DATABASE is not handled here: it makes a new file,
/// which is the session's job.
///
/// A statement that changes the database runs as one transaction (Phase 6 decision
/// D2): if it fails, or the process dies before it returns, none of its changes stay.
/// When it returns `Ok`, they survive a crash. Inside a transaction opened with
/// `BEGIN` (Phase 7) it joins that transaction instead: if it fails, its changes are
/// undone and the transaction stays open (Phase 7 §6).
///
/// `BEGIN`, `COMMIT` and `ROLLBACK` act on the database's one transaction. Sessions
/// sharing a database (Phase 7 §3) handle them before they reach this function.
pub fn execute(statement: &BoundStatement, db: &mut Database) -> Result<StatementResult> {
    execute_with(statement, db, &Limits::default())
}

/// How a statement runs.
#[derive(Clone, Default)]
pub struct Limits {
    /// How plans are chosen (EXPLAIN always shows and runs the plans of `Auto`).
    pub optimizer: Optimizer,
    /// The most memory, roughly, that its rows may take; `None` for no limit.
    pub max_memory: Option<usize>,
}

/// [`execute`], as `limits` say.
pub fn execute_with(
    statement: &BoundStatement,
    db: &mut Database,
    limits: &Limits,
) -> Result<StatementResult> {
    match statement {
        BoundStatement::Select(_)
        | BoundStatement::Explain(_)
        | BoundStatement::ExplainAnalyze(_) => run_statement(statement, db, limits),
        BoundStatement::Begin => {
            if db.in_transaction() {
                return Err(Error::InvalidInput(
                    "a transaction is already open: COMMIT or ROLLBACK it first".into(),
                ));
            }
            db.begin()?;
            done("started a transaction")
        }
        BoundStatement::Commit => {
            no_transaction(db)?;
            db.commit()?;
            done("committed")
        }
        BoundStatement::Rollback => {
            no_transaction(db)?;
            db.rollback();
            done("rolled back")
        }
        _ => db.atomic(|db| run_statement(statement, db, limits)),
    }
}

fn no_transaction(db: &Database) -> Result<()> {
    if db.in_transaction() {
        Ok(())
    } else {
        Err(Error::InvalidInput("no transaction is open".into()))
    }
}

fn done(message: &str) -> Result<StatementResult> {
    Ok(StatementResult::Done {
        message: message.into(),
    })
}

fn run_statement(
    statement: &BoundStatement,
    db: &mut Database,
    limits: &Limits,
) -> Result<StatementResult> {
    let env = &mut Env::new(db);
    env.optimizer = limits.optimizer.clone();
    env.memory = limits.max_memory;
    run(statement, env)
}

/// Runs a statement; in a trigger, `env.outer` holds the trigger's row.
fn run(statement: &BoundStatement, env: &mut Env) -> Result<StatementResult> {
    match statement {
        BoundStatement::CreateDatabase { .. } => Err(Error::InvalidInput(
            "CREATE DATABASE is run by the session, not the executor".into(),
        )),
        BoundStatement::Begin | BoundStatement::Commit | BoundStatement::Rollback => {
            Err(Error::InvalidInput(
                "internal error: transaction statements are handled by execute".into(),
            ))
        }
        BoundStatement::CreateTable { name, columns } => {
            env.db()?.create_table(name, columns.clone())?;
            Ok(StatementResult::Done {
                message: format!("created table {}", name.to_ascii_lowercase()),
            })
        }
        BoundStatement::DropTable { name } => {
            let db = env.db()?;
            let own = Some(db.table(name)?.id);
            refuse_if_used(db, "table", name, own, |names| {
                names.tables.contains_key(name)
            })?;
            db.drop_table(name)?;
            Ok(StatementResult::Done {
                message: format!("dropped table {name}"),
            })
        }
        BoundStatement::Select(select) => {
            let plan = plan_select_with(select, &env.optimizer);
            let rows = collect(&plan, env)?
                .into_iter()
                .map(|(_, row)| row)
                .collect();
            Ok(StatementResult::Rows {
                columns: select.columns.iter().map(|c| c.name.clone()).collect(),
                rows,
            })
        }
        BoundStatement::Insert { table, rows } => {
            // 1. Work out every row.
            let mut new_rows = Vec::with_capacity(rows.len());
            for exprs in rows {
                let row = exprs
                    .iter()
                    .map(|e| e.eval(&[], env))
                    .collect::<Result<Row>>()?;
                new_rows.push(row);
            }
            insert(env, table, new_rows)
        }
        BoundStatement::InsertSelect {
            table,
            targets,
            select,
        } => {
            // 1. Read every row of the SELECT before writing any (decision D7), so an
            //    INSERT from the table itself adds each row once.
            let width = env.db()?.table(table)?.columns.len();
            let mut new_rows = Vec::new();
            for (_, got) in collect(&plan_select_with(select, &env.optimizer), env)? {
                let mut row = vec![Value::Null; width];
                for (value, &i) in got.into_iter().zip(targets) {
                    row[i] = value;
                }
                new_rows.push(row);
            }
            insert(env, table, new_rows)
        }
        BoundStatement::Update {
            table,
            assignments,
            filter,
            facts,
        } => update(
            env,
            table,
            assignments,
            &rows(table, filter.as_ref(), facts, &env.optimizer.clone()),
        ),
        BoundStatement::CreateIndex {
            name,
            table,
            columns,
            unique,
        } => {
            let columns: Vec<&str> = columns.iter().map(String::as_str).collect();
            env.db()?.create_index(name, table, &columns, *unique)?;
            let unique = if *unique { "unique " } else { "" };
            Ok(StatementResult::Done {
                message: format!("created {unique}index {}", name.to_ascii_lowercase()),
            })
        }
        BoundStatement::CreateFulltextIndex {
            name,
            table,
            column,
        } => {
            env.db()?.create_fulltext_index(name, table, column)?;
            Ok(StatementResult::Done {
                message: format!("created full-text index {}", name.to_ascii_lowercase()),
            })
        }
        BoundStatement::CreateDefinition {
            kind,
            name,
            table,
            sql,
        } => {
            env.db()?
                .create_definition(*kind, name, table.as_deref(), sql)?;
            Ok(StatementResult::Done {
                message: format!("created {} {name}", kind.as_str()),
            })
        }
        BoundStatement::DropDefinition { kind, name } => {
            let db = env.db()?;
            let what = kind.as_str();
            match kind {
                _ if db.definitions().get(*kind, name).is_none() => {} // The drop says so.
                DefinitionKind::View => refuse_if_used(db, what, name, None, |names| {
                    names.tables.contains_key(name)
                })?,
                DefinitionKind::Function => {
                    refuse_if_used(db, what, name, None, |names| names.functions.contains(name))?
                }
                DefinitionKind::Trigger => {}
            }
            db.drop_definition(*kind, name)?;
            Ok(StatementResult::Done {
                message: format!("dropped {what} {name}"),
            })
        }
        BoundStatement::DropIndex { name } => {
            env.db()?.drop_index(name)?;
            Ok(StatementResult::Done {
                message: format!("dropped index {}", name.to_ascii_lowercase()),
            })
        }
        BoundStatement::Reindex { table } => {
            let db = env.db()?;
            let count = db.table_indexes(table)?.len();
            db.reindex(table)?;
            let s = if count == 1 { "" } else { "es" };
            Ok(StatementResult::Done {
                message: format!("rebuilt {count} index{s} of table {table}"),
            })
        }
        BoundStatement::Analyze { table } => {
            let report = env.db()?.analyze(table.as_deref())?;
            let what = match table {
                Some(table) => format!("table {table}"),
                None if report.tables == 1 => "1 table".into(),
                None => format!("{} tables", report.tables),
            };
            let s = if report.rows == 1 { "" } else { "s" };
            Ok(StatementResult::Done {
                message: format!("analyzed {what}: {} row{s}", report.rows),
            })
        }
        BoundStatement::Explain(statement) => Ok(StatementResult::Explain {
            plan: explain(statement)?,
        }),
        BoundStatement::ExplainAnalyze(select) => {
            let meter = Rc::new(RefCell::new(Actuals::new()));
            env.meter = Some(Rc::clone(&meter));
            let rows = collect(&plan_select_with(select, &Optimizer::Auto), env)?.len();
            let mut plan = explain_select(select, Some(&meter.borrow()));
            let s = if rows == 1 { "" } else { "s" };
            plan.push_str(&format!("{rows} row{s}\n"));
            Ok(StatementResult::Explain { plan })
        }
        BoundStatement::Delete {
            table,
            filter,
            facts,
        } => {
            // Collect first, then delete: never change a table while scanning it.
            let doomed = rows(table, filter.as_ref(), facts, &env.optimizer);
            let doomed = collect_stored(&doomed, env)?;
            for (rid, _) in &doomed {
                env.db()?.delete(table, *rid)?;
            }
            let count = doomed.len() as u64;
            let triggers = triggers(env, table, TriggerEvent::Delete)?;
            fire(env, &triggers, doomed.into_iter().map(|(_, old)| old))?;
            Ok(StatementResult::Affected { count })
        }
    }
}

// ----- Triggers and other definitions (Phase 13) -----

/// How deep triggers may run each other.
const MAX_TRIGGER_DEPTH: usize = 16;

/// The bound triggers of a table for an event, as far as a statement needed them. No
/// statement that runs triggers changes a definition, so they stay as they are.
pub(crate) type Triggers = HashMap<(String, TriggerEvent), Rc<Vec<BoundTrigger>>>;

fn triggers(env: &mut Env, table: &str, event: TriggerEvent) -> Result<Rc<Vec<BoundTrigger>>> {
    let db = env.db()?;
    if db.definitions().is_empty() {
        return Ok(Rc::default());
    }
    let key = (table.to_string(), event);
    if let Some(known) = env.triggers.get(&key) {
        return Ok(Rc::clone(known));
    }
    let db = env.db()?;
    let id = db.table(table)?.id;
    let mut found = Vec::new();
    for definition in db.definitions().of_kind(DefinitionKind::Trigger) {
        if definition.table != id {
            continue;
        }
        let Statement::CreateTrigger(trigger) = parse_definition(definition)? else {
            return Err(Error::Corrupt(format!(
                "the text of trigger {} says something else",
                definition.name
            )));
        };
        if trigger.event == event {
            found.push(bind_trigger(&trigger, &*db)?);
        }
    }
    let found = Rc::new(found);
    env.triggers.insert(key, Rc::clone(&found));
    Ok(found)
}

/// Runs `triggers` for each of `rows`: the new row, the old one, or both side by side.
fn fire(
    env: &mut Env,
    triggers: &[BoundTrigger],
    rows: impl IntoIterator<Item = Row>,
) -> Result<()> {
    if triggers.is_empty() {
        return Ok(());
    }
    env.trigger_depth += 1;
    // What the statement around was doing comes back afterwards.
    let outer = std::mem::take(&mut env.outer);
    let subqueries = std::mem::take(&mut env.subqueries);
    let mut result = Ok(());
    'rows: for row in rows {
        for trigger in triggers {
            result = run_trigger(env, trigger, &row);
            if result.is_err() {
                break 'rows;
            }
        }
    }
    env.outer = outer;
    env.subqueries = subqueries;
    env.trigger_depth -= 1;
    result
}

fn run_trigger(env: &mut Env, trigger: &BoundTrigger, row: &Row) -> Result<()> {
    env.db()?.check_stop()?;
    let memory = env.memory;
    env.outer.clear();
    env.subqueries.clear();
    let result = match is_true(trigger.when.as_ref(), row, env) {
        Ok(false) => Ok(()),
        Err(e) => Err(e),
        Ok(true) => match &trigger.action {
            _ if env.trigger_depth > MAX_TRIGGER_DEPTH => Err(Error::InvalidInput(format!(
                "triggers run each other more than {MAX_TRIGGER_DEPTH} times deep"
            ))),
            BoundAction::Raise(message) => Err(Error::Constraint(message.clone())),
            BoundAction::Statement(statement) => {
                env.outer.push(row.clone());
                run(statement, env).map(|_| ())
            }
        },
    };
    env.memory = memory;
    // Of triggers that ran each other, the one that failed is named.
    let inside = |why: String| match why.contains("(in trigger ") {
        true => why,
        false => format!("{why} (in trigger {})", trigger.name),
    };
    result.map_err(|e| match e {
        Error::Constraint(why) => Error::Constraint(inside(why)),
        Error::InvalidInput(why) => Error::InvalidInput(inside(why)),
        e => e,
    })
}

/// Refuses to drop what a view, trigger or function needs. The triggers `of` a table are
/// dropped with it, so they do not count.
fn refuse_if_used(
    db: &Database,
    what: &str,
    name: &str,
    of: Option<u32>,
    uses: impl Fn(&Names) -> bool,
) -> Result<()> {
    let kinds = [
        DefinitionKind::View,
        DefinitionKind::Trigger,
        DefinitionKind::Function,
    ];
    for definition in kinds.into_iter().flat_map(|k| db.definitions().of_kind(k)) {
        if definition.kind == DefinitionKind::Trigger && Some(definition.table) == of {
            continue;
        }
        let mut names = Names::default();
        names.add(&parse_definition(definition)?);
        if uses(&names) {
            return Err(Error::InvalidInput(format!(
                "{} {} uses {what} {name}: drop it first",
                definition.kind.as_str(),
                definition.name
            )));
        }
    }
    Ok(())
}

/// A value as a map key (joins, IN). Values compared there have one type, and
/// `Display` (`5`, `'it''s'`, `TRUE`) keeps distinct values distinct.
fn key_of(value: &Value) -> String {
    value.to_string()
}

/// The table's unique indexes (its PRIMARY KEY index first, then by name) whose key
/// uses any of `columns`, or every unique index if `columns` is `None`.
fn unique_indexes(env: &mut Env, table: &str, columns: Option<&[usize]>) -> Result<Vec<IndexInfo>> {
    let mut indexes: Vec<IndexInfo> = env
        .db()?
        .table_indexes(table)?
        .into_iter()
        .filter(|i| i.unique)
        .filter(|i| columns.is_none_or(|cols| i.columns.iter().any(|c| cols.contains(c))))
        .collect();
    indexes.sort_by_key(|i| !i.primary); // Stable: the rest stay sorted by name.
    Ok(indexes)
}

/// Checks and writes the rows of an INSERT, worked out by the caller.
fn insert(env: &mut Env, table: &str, new_rows: Vec<Row>) -> Result<StatementResult> {
    let schema = env.db()?.table(table)?.clone();
    let count = new_rows.len() as u64;
    // 1. Check every row: types, NOT NULL, key sizes.
    for row in &new_rows {
        schema.check_row(row)?;
        env.db()?.check_index_keys(table, row)?;
    }
    // 2. Unique keys (the PRIMARY KEY's among them) must be new, and not repeated
    //    within the statement. Each is one index lookup.
    let indexes = unique_indexes(env, table, None)?;
    let mut given: Vec<HashSet<Vec<u8>>> = vec![HashSet::new(); indexes.len()];
    for row in &new_rows {
        for (index, given) in indexes.iter().zip(given.iter_mut()) {
            let Some(key) = index.unique_key(row) else {
                continue; // A key with a NULL never clashes.
            };
            let db = env.db()?;
            if db.unique_key_owner(index, row, None)?.is_some() {
                return Err(db.duplicate_key_error(index, row, "another row already has it"));
            }
            if !given.insert(key) {
                return Err(db.duplicate_key_error(index, row, "the INSERT gives it twice"));
            }
        }
    }
    // 3. Write.
    let triggers = triggers(env, table, TriggerEvent::Insert)?;
    if triggers.is_empty() {
        for row in new_rows {
            env.db()?.insert(table, row)?;
        }
    } else {
        for row in &new_rows {
            env.db()?.insert(table, row.clone())?;
        }
        fire(env, &triggers, new_rows)?;
    }
    Ok(StatementResult::Affected { count })
}

fn update(
    env: &mut Env,
    table: &str,
    assignments: &[(usize, BoundExpr)],
    source: &Plan,
) -> Result<StatementResult> {
    let schema = env.db()?.table(table)?.clone();
    // 1. Collect the rows to change, before changing any: an updated row can move,
    //    and a scan still running could meet it again (the "Halloween problem").
    let matched = collect_stored(source, env)?;
    // 2. Work out and check every new row. SET expressions read the old row.
    let mut changes = Vec::with_capacity(matched.len());
    for (rid, old) in &matched {
        let mut new = old.clone();
        for (i, expr) in assignments {
            new[*i] = expr.eval(old, env)?;
        }
        schema.check_row(&new)?;
        env.db()?.check_index_keys(table, &new)?;
        changes.push((*rid, old, new));
    }
    // 3. Unique keys, for the unique indexes whose columns the UPDATE sets.
    let set: Vec<usize> = assignments.iter().map(|(i, _)| *i).collect();
    let indexes = unique_indexes(env, table, Some(&set))?;
    let changing: HashSet<RowId> = changes.iter().map(|(rid, _, _)| *rid).collect();
    let mut given: Vec<HashSet<Vec<u8>>> = vec![HashSet::new(); indexes.len()];
    for (rid, _, new) in &changes {
        for (index, given) in indexes.iter().zip(given.iter_mut()) {
            let Some(key) = index.unique_key(new) else {
                continue;
            };
            let db = env.db()?;
            if !given.insert(key) {
                return Err(db.duplicate_key_error(index, new, "the UPDATE gives it to two rows"));
            }
            match db.unique_key_owner(index, new, Some(*rid))? {
                // Row `owner` is changed by this UPDATE too (`SET id = id + 1`, a swap).
                // If it keeps this key, `given` finds the clash when it reaches that
                // row; otherwise it gives the key up, and `update_rows` writes the
                // rows so that no clash happens half way (Phase 7 D7).
                Some(owner) if changing.contains(&owner) => {}
                Some(_) => {
                    return Err(db.duplicate_key_error(index, new, "another row already has it"));
                }
                None => {} // New, or this row's own key.
            }
        }
    }
    // 4. Write, all rows at once: keys may move between them.
    let count = changes.len() as u64;
    let triggers = triggers(env, table, TriggerEvent::Update)?;
    let mut changed: Vec<Row> = Vec::new();
    if !triggers.is_empty() {
        let both = |(_, old, new): &(RowId, &Row, Row)| [new.as_slice(), old.as_slice()].concat();
        changed = changes.iter().map(both).collect();
    }
    let rows: Vec<(RowId, Row)> = changes
        .into_iter()
        .map(|(rid, _, new)| (rid, new))
        .collect();
    let ids: Vec<RowId> = rows.iter().map(|(rid, _)| *rid).collect();
    let written = env.db()?.update_rows(table, rows)?;
    if let Some(at) = written.iter().position(Option::is_none) {
        return Err(Error::InvalidInput(format!(
            "row {} disappeared during the UPDATE",
            ids[at]
        )));
    }
    fire(env, &triggers, changed)?;
    Ok(StatementResult::Affected { count })
}

/// The text EXPLAIN prints: the plan of a statement that reads rows, never run.
fn explain(statement: &BoundStatement) -> Result<String> {
    let under = |head: String, plan: String| {
        let mut text = head;
        for line in plan.lines() {
            text.push_str("\n  ");
            text.push_str(line);
        }
        text.push('\n');
        text
    };
    Ok(match statement {
        BoundStatement::Select(select) => explain_select(select, None),
        BoundStatement::Insert { table, rows } => {
            let s = if rows.len() == 1 { "" } else { "s" };
            format!("Insert {table} ({} row{s})\n", rows.len())
        }
        BoundStatement::InsertSelect { table, select, .. } => {
            under(format!("Insert {table}"), explain_select(select, None))
        }
        BoundStatement::Update {
            table,
            filter,
            facts,
            ..
        } => under(
            format!("Update {table}"),
            explain_rows(table, filter.as_ref(), facts),
        ),
        BoundStatement::Delete {
            table,
            filter,
            facts,
        } => under(
            format!("Delete {table}"),
            explain_rows(table, filter.as_ref(), facts),
        ),
        _ => {
            return Err(Error::InvalidInput(
                "EXPLAIN shows the plan of SELECT, INSERT, UPDATE or DELETE".into(),
            ))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::binder::bind;
    use rustdb_catalog::{Column, DataType};

    /// Wraps an operator and counts how often it is asked for a row.
    struct Counting {
        inner: Box<dyn Operator>,
        asked: std::rc::Rc<std::cell::Cell<u32>>,
    }

    impl Operator for Counting {
        fn next(&mut self, env: &mut Env) -> Result<Option<Tuple>> {
            self.asked.set(self.asked.get() + 1);
            self.inner.next(env)
        }
    }
    #[test]
    fn sort_order_puts_null_first_ascending_and_last_descending() {
        let rows: Vec<Row> = vec![
            vec![2.into()],
            vec![Value::Null],
            vec![1.into()],
            vec![Value::Null],
            vec![3.into()],
        ];
        let sorted = |descending| {
            let mut r = rows.clone();
            let keys = [SortKey {
                expr: BoundExpr::Column(0),
                descending,
            }];
            r.sort_by(|a, b| sort_order(&keys, a, b));
            r.into_iter().map(|r| r[0].to_string()).collect::<Vec<_>>()
        };
        assert_eq!(sorted(false), ["NULL", "NULL", "1", "2", "3"]);
        assert_eq!(sorted(true), ["3", "2", "1", "NULL", "NULL"]);
    }

    #[test]
    fn sort_by_several_keys_is_stable() {
        // (group, tag): sort by group only; tags show the original order is kept.
        let rows: Vec<Row> = [(2, "a"), (1, "b"), (2, "c"), (1, "d"), (2, "e")]
            .into_iter()
            .map(|(g, t)| vec![Value::from(g), Value::from(t)])
            .collect();
        let mut r = rows.clone();
        r.sort_by(|a, b| {
            sort_order(
                &[SortKey {
                    expr: BoundExpr::Column(0),
                    descending: false,
                }],
                a,
                b,
            )
        });
        let tags: String = r
            .iter()
            .map(|r| r[1].to_string().replace('\'', ""))
            .collect();
        assert_eq!(tags, "bdace");
        let mut r = rows;
        let keys = [
            SortKey {
                expr: BoundExpr::Column(0),
                descending: true,
            },
            SortKey {
                expr: BoundExpr::Column(1),
                descending: true,
            },
        ];
        r.sort_by(|a, b| sort_order(&keys, a, b));
        let tags: String = r
            .iter()
            .map(|r| r[1].to_string().replace('\'', ""))
            .collect();
        assert_eq!(tags, "ecadb");
    }

    #[test]
    fn subqueries_run_once_or_once_per_row() {
        let path = std::env::temp_dir().join(format!("rustdb-runs-{}.rdb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut db = Database::create(&path).unwrap();
        db.create_table("c", vec![Column::new("id", DataType::Integer)])
            .unwrap();
        db.create_table("o", vec![Column::new("k", DataType::Integer)])
            .unwrap();
        for n in 1..=5 {
            db.insert("c", vec![n.into()]).unwrap();
        }
        for k in [2, 4, 4] {
            db.insert("o", vec![k.into()]).unwrap();
        }
        // (query, rows, runs of $1, runs of $2)
        for (sql, want_rows, want_runs) in [
            // Not correlated: once, for five rows.
            ("SELECT id FROM c WHERE id IN (SELECT k FROM o)", 2, [1, 0]),
            ("SELECT id, (SELECT MAX(k) FROM o) FROM c", 5, [1, 0]),
            // Never needed: AND stops before it.
            (
                "SELECT id FROM c WHERE id > 100 AND id IN (SELECT k FROM o)",
                0,
                [0, 0],
            ),
            // Correlated: once per row.
            (
                "SELECT id FROM c WHERE EXISTS (SELECT 1 FROM o WHERE o.k = c.id)",
                2,
                [5, 0],
            ),
            // Not correlated inside correlated: the inner one still runs once.
            (
                "SELECT id FROM c WHERE EXISTS \
                 (SELECT 1 FROM o WHERE o.k = c.id AND o.k IN (SELECT id FROM c WHERE id > 3))",
                1,
                [5, 1],
            ),
            // Correlated with the middle query only: once per middle row, for each
            // run of the middle one.
            (
                "SELECT id FROM c WHERE id IN \
                 (SELECT k FROM o WHERE EXISTS (SELECT 1 FROM c WHERE c.id = o.k))",
                2,
                [1, 3],
            ),
        ] {
            let statement = &rustdb_sql::parse(sql).unwrap()[0];
            let BoundStatement::Select(select) = bind(statement, &db).unwrap() else {
                panic!("{sql}");
            };
            let mut env = Env::new(&mut db);
            let got = collect(&crate::planner::plan_select(&select), &mut env).unwrap();
            assert_eq!(got.len(), want_rows, "{sql}");
            assert_eq!([env.runs(1), env.runs(2)], want_runs, "{sql}");
        }
        db.close().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn limit_stops_asking_its_input() {
        let path = std::env::temp_dir().join(format!("rustdb-limit-{}.rdb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut db = Database::create(&path).unwrap();
        db.create_table("t", vec![Column::new("n", DataType::Integer)])
            .unwrap();
        for n in 0..100 {
            db.insert("t", vec![n.into()]).unwrap();
        }
        let statement = &rustdb_sql::parse("SELECT n FROM t").unwrap()[0];
        assert!(bind(statement, &db).is_ok());
        // (limit, rows returned, times the scan is asked). The scan is asked one extra
        // time only when it runs out before the limit is reached.
        for (limit, want_rows, want_asked) in [
            (0, 0, 0),
            (1, 1, 1),
            (3, 3, 3),
            (100, 100, 100),
            (101, 100, 101),
            (u64::MAX, 100, 101),
        ] {
            let asked = std::rc::Rc::new(std::cell::Cell::new(0));
            let scan = start(&rows("t", None, &Default::default(), &Optimizer::Auto), &db).unwrap();
            let mut op = Limit {
                input: Box::new(Counting {
                    inner: scan,
                    asked: asked.clone(),
                }),
                left: limit,
            };
            let mut got = 0;
            while op.next(&mut Env::new(&mut db)).unwrap().is_some() {
                got += 1;
            }
            assert_eq!(got, want_rows, "limit {limit}");
            assert_eq!(asked.get(), want_asked, "limit {limit}");
        }
        db.close().unwrap();
        let _ = std::fs::remove_file(&path);
    }
}
