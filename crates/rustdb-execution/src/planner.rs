//! Planner: bound statement → plan (design note §8; Phase 8: docs/phase8/
//! OPTIMIZER_DESIGN.md §5, §6).
//!
//! ```text
//! SELECT:          Project ← TopN ← Filter ← Scan
//! grouped SELECT:  Project ← TopN ← Filter(HAVING) ← Aggregate ← Filter ← Scan
//! UPDATE, DELETE:                     Filter ← Scan   (collect, then change)
//! ```
//!
//! TopN is Sort without LIMIT, and Limit without ORDER BY. Steps a statement does not
//! need are left out: no WHERE, no Filter. Project comes last, so ORDER BY can sort on a
//! column that is not selected. In a grouped SELECT, everything above Aggregate reads
//! group rows.
//!
//! With joins, `Scan` above stands for a left-deep chain, one Join step per joined
//! table. A column's position is always its place in the tables *as written*, also when
//! the planner joins them in another order: rows keep that layout, and columns of
//! tables not joined yet are NULL.
//!
//! **What is chosen.** When every table of the FROM has statistics (`ANALYZE`), the
//! planner prices the possible plans ([`crate::cost`]) and takes the cheapest: scan or
//! index, join method, join order, ORDER BY through an index. Without, it follows fixed
//! rules ([`Index rules`](choose_index); written join order; an index join only for a
//! left side of at most one row).
//!
//! **Why answers stay the same.** The Filter with the whole WHERE stays on top, and an
//! index only decides which rows get there. A condition is also tested early, while its
//! table is read, only if testing it cannot fail ([`simple`]) and dropping the row early
//! cannot change what a LEFT JOIN pads. Tables change places only within a run of INNER
//! and CROSS joins whose ON conditions are all of that kind.
//!
//! **Views** (Phase 13): most were written out by the binder. One that could not be (it
//! groups, or has a LIMIT, or stands in a join) is a step that runs the view's own plan.
//! There are no statistics of a view, so a FROM with one is planned by the rules.
//!
//! A subquery is planned the same way, as a SELECT of its own, when it first runs. In a
//! printed plan it shows as `$1`, and its plan follows the main plan.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::fmt;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;

use rustdb_catalog::{DataType, IndexInfo};

use crate::binder::{
    Aggregate, AggregateFunction, BoundFrom, BoundSelect, JoinKind, SortKey, TableFacts,
};
use crate::cost::{self, columns_of, conditions_of, share_of_all, split, Col, Estimate};
use crate::expr::{Apply, BoundExpr, BoundSubquery, SubqueryKind};
use crate::functions::Builtin;
use rustdb_sql::BinaryOp;

/// How the planner chooses. Everything but `Auto` is for tests and benchmarks.
#[derive(Debug, Clone, Default)]
pub enum Optimizer {
    /// By cost with statistics, by rules without.
    #[default]
    Auto,
    /// The plans of Phase 7: no choice by cost and none of Phase 8's improvements.
    Off,
    /// Any possible plan, whatever it costs: every choice is made by the random numbers
    /// that start with this seed. All of them must give the same rows.
    Random(Arc<AtomicU64>),
}

impl Optimizer {
    pub fn random(seed: u64) -> Optimizer {
        Optimizer::Random(Arc::new(AtomicU64::new(
            seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
        )))
    }

    /// A number below `n`; `None` unless choices are random.
    fn pick(&self, n: usize) -> Option<usize> {
        let Optimizer::Random(state) = self else {
            return None;
        };
        let mut x = state.load(Relaxed);
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        state.store(x, Relaxed);
        Some((x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % n.max(1))
    }

    /// `usual`, or by chance when choices are random.
    fn flip(&self, usual: bool) -> bool {
        self.pick(2).map_or(usual, |n| n == 1)
    }
}

/// Most tables in a run of INNER and CROSS joins for which every order is tried; with
/// more, the planner takes the cheapest next table at each step.
const ALL_ORDERS: usize = 8;
/// Without statistics: the longest IN list looked up through an index.
const RULE_IN_LIST: usize = 100;
/// Without statistics: the largest LIMIT whose ORDER BY is read through an index.
const RULE_ORDERED_LIMIT: u64 = 100;

/// One step of a plan, and the steps below it that feed it rows.
#[derive(Debug, Clone, PartialEq)]
pub enum Plan {
    /// Every row of a table, in storage order.
    Scan { table: String },
    /// The rows of a table that an index finds, in index order (`backwards`: from the
    /// last key to the first).
    IndexScan {
        table: String,
        range: IndexRange,
        backwards: bool,
    },
    /// The rows whose `column` has one word of `query` (a full-text index knows them), in
    /// storage order for a whole word. A Filter above looks for the others.
    TextSearch {
        table: String,
        index: String,
        column: usize,
        query: BoundExpr,
    },
    /// The rows of a view.
    View { name: String, plan: Box<Plan> },
    /// One group row with the MIN or MAX of columns of a whole table, each read from
    /// one end of an index.
    IndexEnds { table: String, ends: Vec<IndexEnd> },
    /// Joins the rows of `left` with those of one table: for each left row, every row
    /// of the table for which `on` is TRUE (CROSS: every row), as one row. LEFT keeps a
    /// left row that nothing matches once, with NULLs for the table.
    Join {
        left: Box<Plan>,
        /// Where the left rows start in the joined row: not 0 only if `left` reads a
        /// single table that is not the first one written.
        left_offset: usize,
        kind: JoinKind,
        on: Option<BoundExpr>,
        /// Where the table's columns go in the joined row, and how many there are.
        offset: usize,
        width: usize,
        method: JoinMethod,
    },
    /// Only rows for which `predicate` is TRUE (not FALSE, not NULL).
    Filter {
        input: Box<Plan>,
        predicate: BoundExpr,
    },
    /// One *group row* per group: the `keys` columns' values, then one value per
    /// aggregate. Groups come out in the order they were first seen. Without keys the
    /// whole input is one group, so there is exactly one row, even for no input.
    Aggregate {
        input: Box<Plan>,
        keys: Vec<usize>,
        aggregates: Vec<Aggregate>,
    },
    /// All input rows, sorted (stable; NULL first in ASC, last in DESC).
    Sort {
        input: Box<Plan>,
        keys: Vec<SortKey>,
    },
    /// The first `limit` rows Sort would give, keeping no more than about twice as
    /// many in memory.
    TopN {
        input: Box<Plan>,
        keys: Vec<SortKey>,
        limit: u64,
    },
    /// At most `limit` rows; stops asking its input after that.
    Limit { input: Box<Plan>, limit: u64 },
    /// Computes the output columns from each row.
    Project {
        input: Box<Plan>,
        columns: Vec<BoundExpr>,
    },
}

/// How a join finds the table's rows for a left row. `right` and `filter` read the
/// table's own rows, `on` and the hash keys the joined row.
#[derive(Debug, Clone, PartialEq)]
pub enum JoinMethod {
    /// Tries every row of `right`, which is read once, into memory, before the first
    /// left row.
    NestedLoop { right: Box<Plan> },
    /// For an ON with equalities `left column = table column` joined by AND. `right` is
    /// read once into a hash map keyed by those columns (rows with a NULL key are left
    /// out: they can never match), and each left row tries only the rows under its key.
    Hash {
        right: Box<Plan>,
        /// The equalities, as pairs of positions in the joined row: a column of the
        /// left side, then one of the table.
        keys: Vec<(usize, usize)>,
    },
    /// Looks the rows up in an index, once per left row. The values of `lookup` read
    /// the left row; rows that `filter` does not keep are skipped.
    Index {
        table: String,
        lookup: Box<IndexRange>,
        filter: Option<BoundExpr>,
    },
}

/// Which part of an index to read. No value depends on the table's row, so all are
/// worked out once, when the scan starts. A NULL value finds no rows.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct IndexRange {
    pub index: String,
    /// `column = value` for the index's first columns, in index order.
    pub equal: Vec<(usize, BoundExpr)>,
    /// `column IN (values)` for the index column after those: one lookup per value.
    pub list: Option<(usize, Vec<BoundExpr>)>,
    /// The index column after `equal`, if it has a range.
    pub next: Option<usize>,
    /// `next > value`, or `>=` when `inclusive`.
    pub lower: Option<Limit>,
    /// `next < value`, or `<=` when `inclusive`.
    pub upper: Option<Limit>,
}

/// One end of a range.
#[derive(Debug, Clone, PartialEq)]
pub struct Limit {
    pub value: BoundExpr,
    pub inclusive: bool,
}

/// `MIN(column)` or `MAX(column)`, from the first or the last entry of an index that
/// starts with the column.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexEnd {
    pub function: AggregateFunction,
    pub column: usize,
    pub index: String,
}

impl IndexRange {
    fn expressions(&self) -> impl Iterator<Item = &BoundExpr> {
        let limits = self.lower.iter().chain(&self.upper).map(|l| &l.value);
        let list = self.list.iter().flat_map(|(_, list)| list);
        self.equal.iter().map(|(_, e)| e).chain(list).chain(limits)
    }

    /// The conditions besides `equal`, as [`conditions_of`] writes them.
    pub(crate) fn rest_conditions(&self) -> Vec<BoundExpr> {
        let mut out = Vec::new();
        if let Some((c, list)) = &self.list {
            out.push(BoundExpr::InList {
                expr: Box::new(BoundExpr::Column(*c)),
                list: list.clone(),
                negated: false,
            });
        }
        let limits = [
            (&self.lower, BinaryOp::Gt, BinaryOp::GtEq),
            (&self.upper, BinaryOp::Lt, BinaryOp::LtEq),
        ];
        for (limit, open, closed) in limits {
            if let (Some(c), Some(limit)) = (self.next, limit) {
                let op = if limit.inclusive { closed } else { open };
                out.push(binary(op, BoundExpr::Column(c), limit.value.clone()));
            }
        }
        out
    }

    fn conditions(&self) -> Vec<BoundExpr> {
        let equal = self.equal.iter();
        let mut out: Vec<BoundExpr> = equal
            .map(|(c, v)| binary(BinaryOp::Eq, BoundExpr::Column(*c), v.clone()))
            .collect();
        out.extend(self.rest_conditions());
        out
    }

    /// `orders_customer (#1 = 7, #2 >= 100)`; `shift` is where the table's columns
    /// start.
    fn text(&self, shift: usize) -> String {
        let mut parts: Vec<String> = self
            .equal
            .iter()
            .map(|(c, e)| format!("#{} = {e}", c + shift))
            .collect();
        if let Some((c, list)) = &self.list {
            let list: Vec<String> = list.iter().map(BoundExpr::to_string).collect();
            parts.push(format!("#{} IN ({})", c + shift, list.join(", ")));
        }
        if let Some(c) = self.next {
            for (limit, op) in [(&self.lower, '>'), (&self.upper, '<')] {
                if let Some(Limit { value, inclusive }) = limit {
                    let eq = if *inclusive { "=" } else { "" };
                    parts.push(format!("#{} {op}{eq} {value}", c + shift));
                }
            }
        }
        if parts.is_empty() {
            return self.index.clone();
        }
        format!("{} ({})", self.index, parts.join(", "))
    }
}

impl fmt::Display for IndexRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text(0))
    }
}

fn binary(op: BinaryOp, left: BoundExpr, right: BoundExpr) -> BoundExpr {
    BoundExpr::Binary {
        op,
        left: Box::new(left),
        right: Box::new(right),
    }
}

/// `conditions` joined by AND; `None` for none.
fn all_of(conditions: impl IntoIterator<Item = BoundExpr>) -> Option<BoundExpr> {
    conditions
        .into_iter()
        .reduce(|a, b| binary(BinaryOp::And, a, b))
}

// ----- What may move, and what an index can use -----

/// Whether evaluating `expr` can never fail, whatever the row: columns, literals,
/// comparisons, IS NULL, IN lists, AND, OR and NOT. Arithmetic can overflow or divide
/// by zero, and a subquery can do anything (decision D6).
fn simple(expr: &BoundExpr) -> bool {
    match expr {
        BoundExpr::Literal(_) | BoundExpr::Column(_) | BoundExpr::Outer { .. } => true,
        BoundExpr::Not(e) | BoundExpr::IsNull { expr: e, .. } => simple(e),
        BoundExpr::Binary { op, left, right } => {
            let arithmetic = matches!(
                op,
                BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div
            );
            !arithmetic && simple(left) && simple(right)
        }
        BoundExpr::InList { expr, list, .. } => simple(expr) && list.iter().all(simple),
        BoundExpr::Call { function, args } => function.is_safe() && args.iter().all(simple),
        // Everything has a text. An INTEGER can always be a REAL too, but a TEXT cannot.
        BoundExpr::Cast { expr, to } => *to == DataType::Text && simple(expr),
        BoundExpr::Neg(_) | BoundExpr::Subquery(_) | BoundExpr::Apply(_) => false,
    }
}

/// `expr` with the conditions that cannot fail first; `None` if they are already.
///
/// A plan may give a condition rows that another plan never would: a table scan those an
/// index passes over, one join method pairs that another does not try. In this order, a
/// condition that can fail only sees what meets all the others, so no choice of plan
/// makes an error of a query that has none.
fn safe_first(expr: &BoundExpr) -> Option<BoundExpr> {
    let (mut safe, mut others, mut moves) = (Vec::new(), Vec::new(), false);
    split(expr, &mut |c| {
        if simple(c) {
            moves |= !others.is_empty();
            safe.push(c.clone());
        } else {
            others.push(c.clone());
        }
    });
    all_of(safe.into_iter().chain(others)).filter(|_| moves)
}

/// Calls `f` with the position of every column a [`simple`] expression reads.
fn each_column(expr: &BoundExpr, f: &mut impl FnMut(usize)) {
    match expr {
        BoundExpr::Column(c) => f(*c),
        BoundExpr::Literal(_) | BoundExpr::Outer { .. } | BoundExpr::Subquery(_) => {}
        BoundExpr::Not(e)
        | BoundExpr::Neg(e)
        | BoundExpr::IsNull { expr: e, .. }
        | BoundExpr::Cast { expr: e, .. } => each_column(e, f),
        BoundExpr::Call { args, .. } => args.iter().for_each(|e| each_column(e, f)),
        BoundExpr::Apply(apply) => apply.args.iter().for_each(|e| each_column(e, f)),
        BoundExpr::Binary { left, right, .. } => {
            each_column(left, f);
            each_column(right, f);
        }
        BoundExpr::InList { expr, list, .. } => {
            each_column(expr, f);
            list.iter().for_each(|e| each_column(e, f));
        }
    }
}

/// `expr` with every column position changed by `to`.
fn moved(expr: &BoundExpr, to: &impl Fn(usize) -> usize) -> BoundExpr {
    replaced(expr, &|c| BoundExpr::Column(to(c)))
}

/// `expr` with each column of the row replaced by what `to` gives for it. Columns of the
/// row that a subquery reads from inside stay.
pub(crate) fn replaced(expr: &BoundExpr, to: &impl Fn(usize) -> BoundExpr) -> BoundExpr {
    let part = |e: &BoundExpr| Box::new(replaced(e, to));
    let all = |list: &[BoundExpr]| list.iter().map(|e| replaced(e, to)).collect();
    match expr {
        BoundExpr::Column(c) => to(*c),
        BoundExpr::Literal(_) | BoundExpr::Outer { .. } => expr.clone(),
        BoundExpr::Subquery(sub) => {
            let mut sub = sub.clone();
            if let SubqueryKind::In { expr, .. } = &mut sub.kind {
                *expr = part(expr);
            }
            BoundExpr::Subquery(sub)
        }
        BoundExpr::Cast { expr, to } => BoundExpr::Cast {
            expr: part(expr),
            to: *to,
        },
        BoundExpr::Call { function, args } => BoundExpr::Call {
            function: *function,
            args: all(args),
        },
        BoundExpr::Apply(apply) => BoundExpr::Apply(Box::new(Apply {
            args: all(&apply.args),
            ..apply.as_ref().clone()
        })),
        BoundExpr::Not(e) => BoundExpr::Not(part(e)),
        BoundExpr::Neg(e) => BoundExpr::Neg(part(e)),
        BoundExpr::IsNull { expr, negated } => BoundExpr::IsNull {
            expr: part(expr),
            negated: *negated,
        },
        BoundExpr::Binary { op, left, right } => BoundExpr::Binary {
            op: *op,
            left: part(left),
            right: part(right),
        },
        BoundExpr::InList {
            expr,
            list,
            negated,
        } => BoundExpr::InList {
            expr: part(expr),
            list: all(list),
            negated: *negated,
        },
    }
}

/// Whether `expr` has the same value for every row of the table: it reads no column
/// of the row, and holds no correlated subquery (which could).
fn row_free(expr: &BoundExpr) -> bool {
    match expr {
        BoundExpr::Literal(_) | BoundExpr::Outer { .. } => true,
        BoundExpr::Column(_) => false,
        BoundExpr::Not(e)
        | BoundExpr::Neg(e)
        | BoundExpr::IsNull { expr: e, .. }
        | BoundExpr::Cast { expr: e, .. } => row_free(e),
        BoundExpr::Call { args, .. } => args.iter().all(row_free),
        BoundExpr::Apply(apply) => apply.args.iter().all(row_free),
        BoundExpr::Binary { left, right, .. } => row_free(left) && row_free(right),
        BoundExpr::InList { expr, list, .. } => row_free(expr) && list.iter().all(row_free),
        BoundExpr::Subquery(sub) => {
            !sub.correlated
                && match &sub.kind {
                    SubqueryKind::In { expr, .. } => row_free(expr),
                    SubqueryKind::Scalar | SubqueryKind::Exists => true,
                }
        }
    }
}

/// The ranges of `index` that `conditions` (joined by AND, from [`conditions_of`])
/// allow: equalities on its first columns, then on the next column an IN list or a
/// range. Up to two, when that column has both. The value may be anything that does not
/// depend on the table's row. One under OR or NOT does not have to be TRUE, so it does
/// not count.
fn ranges(index: &IndexInfo, conditions: &[BoundExpr]) -> Vec<IndexRange> {
    let first = |column: usize, ops: &[BinaryOp]| {
        conditions.iter().find_map(|c| match c {
            BoundExpr::Binary { op, left, right }
                if **left == BoundExpr::Column(column) && ops.contains(op) && row_free(right) =>
            {
                Some((*op, right.as_ref().clone()))
            }
            _ => None,
        })
    };
    let limit = |column: usize, open: BinaryOp, closed: BinaryOp| {
        first(column, &[open, closed]).map(|(op, value)| Limit {
            value,
            inclusive: op == closed,
        })
    };
    let equal: Vec<(usize, BoundExpr)> = index
        .columns
        .iter()
        .map_while(|&c| first(c, &[BinaryOp::Eq]).map(|(_, value)| (c, value)))
        .collect();
    let next = index.columns.get(equal.len()).copied();
    let base = IndexRange {
        index: index.name.clone(),
        equal,
        ..IndexRange::default()
    };
    let mut out = Vec::new();
    let list = next.and_then(|column| {
        conditions.iter().find_map(|c| match c {
            BoundExpr::InList {
                expr,
                list,
                negated: false,
            } if **expr == BoundExpr::Column(column) && list.iter().all(row_free) => {
                Some((column, list.clone()))
            }
            _ => None,
        })
    });
    if list.is_some() {
        out.push(IndexRange {
            list,
            ..base.clone()
        });
    }
    let lower = next.and_then(|c| limit(c, BinaryOp::Gt, BinaryOp::GtEq));
    let upper = next.and_then(|c| limit(c, BinaryOp::Lt, BinaryOp::LtEq));
    if lower.is_some() || upper.is_some() {
        out.push(IndexRange {
            next,
            lower,
            upper,
            ..base
        });
    } else if out.is_empty() && !base.equal.is_empty() {
        out.push(base);
    }
    out
}

/// The full-text searches of `conditions` that an index of the table can help with.
fn text_searches(table: &str, facts: &TableFacts, conditions: &[BoundExpr]) -> Vec<Plan> {
    let search = |condition: &BoundExpr| {
        let BoundExpr::Call {
            function: Builtin::Match,
            args,
        } = condition
        else {
            return None;
        };
        let [BoundExpr::Column(c), query] = args.as_slice() else {
            return None;
        };
        let index = facts.word_indexes.iter().find(|i| i.columns == [*c])?;
        (row_free(query) && simple(query)).then(|| Plan::TextSearch {
            table: table.into(),
            index: index.name.clone(),
            column: *c,
            query: query.clone(),
        })
    };
    conditions.iter().filter_map(search).collect()
}

/// The index to read for `conditions`, by rules (Phase 5 decision D8). Best is, in this
/// order: a unique index with every column equal (one row at most), the most equal
/// columns, an IN list of at most [`RULE_IN_LIST`] values on the next column, a range on
/// it, the smallest name.
fn choose_index(
    conditions: &[BoundExpr],
    indexes: &[IndexInfo],
    in_lists: bool,
) -> Option<IndexRange> {
    indexes
        .iter()
        .flat_map(|index| {
            ranges(index, conditions)
                .into_iter()
                .map(move |r| (index, r))
        })
        .filter(|(_, r)| {
            r.list
                .as_ref()
                .is_none_or(|(_, list)| in_lists && list.len() <= RULE_IN_LIST)
        })
        .max_by_key(|(index, range)| {
            (
                is_one_row(index, range),
                range.equal.len(),
                range.list.is_some(),
                range.next.is_some(),
                Reverse(&index.name),
            )
        })
        .map(|(_, range)| range)
}

/// The index Phase 7 would read, if another way to read the table could turn a query
/// that works into one that fails: some condition can fail, and the index is what keeps
/// rows away from it, by a value (`id = 1 + 2`) that [`safe_first`] cannot put first
/// because working it out can fail as well.
fn needed_index(conditions: &[BoundExpr], indexes: &[IndexInfo]) -> Option<IndexRange> {
    let risky = conditions.iter().filter(|c| !simple(c)).count();
    if risky < 2 {
        return None;
    }
    let normal: Vec<BoundExpr> = conditions.iter().flat_map(conditions_of).collect();
    choose_index(&normal, indexes, false).filter(|r| !r.expressions().all(simple))
}

/// Whether `range` can find one row at most.
fn is_one_row(index: &IndexInfo, range: &IndexRange) -> bool {
    index.unique && range.equal.len() == index.columns.len()
}

/// Whether reading `range` gives the rows in the order of `keys`: `Some(false)` for
/// forwards, `Some(true)` for backwards. Each key must be the index's next column; a
/// column with an equality has one value, so it is passed over.
fn order_of(index: &IndexInfo, range: &IndexRange, keys: &[(usize, bool)]) -> Option<bool> {
    if range.list.is_some() {
        return None;
    }
    let fixed = |c: usize| range.equal.iter().any(|(e, _)| *e == c);
    let mut columns = index.columns.iter().copied().filter(|&c| !fixed(c));
    let mut backwards = None;
    for &(c, descending) in keys.iter().filter(|(c, _)| !fixed(*c)) {
        if columns.next() != Some(c) || *backwards.get_or_insert(descending) != descending {
            return None;
        }
    }
    Some(backwards.unwrap_or(false))
}

// ----- Building plans -----

/// A table of the FROM.
struct Table<'a> {
    name: &'a str,
    view: Option<&'a BoundSelect>,
    offset: usize,
    facts: &'a TableFacts,
    /// Conditions tested while the table is read, on its own rows.
    early: Vec<BoundExpr>,
}

/// The cost of `share` of the rows.
fn price(estimate: Estimate, share: f64) -> f64 {
    estimate.cost_of(estimate.rows * share)
}

/// A plan that gives rows of the FROM, and what it is expected to cost (nothing
/// useful without statistics).
#[derive(Clone)]
struct Side {
    plan: Plan,
    /// `None` without statistics.
    priced: Option<Rc<Priced>>,
    /// See [`Plan::Join`]'s `left_offset`.
    offset: usize,
}

impl Side {
    fn estimate(&self) -> Estimate {
        self.priced.as_ref().map(|p| p.estimate).unwrap_or_default()
    }
}

/// A condition of a run of INNER joins, and the run's tables it reads.
struct Linked {
    condition: BoundExpr,
    tables: Vec<usize>,
}

struct Planner<'a> {
    from: &'a BoundFrom,
    tables: Vec<Table<'a>>,
    optimizer: &'a Optimizer,
    estimator: Estimator<'a>,
    /// Every table has statistics, so plans can be priced.
    priced: bool,
}

impl<'a> Planner<'a> {
    fn new(select: &'a BoundSelect, optimizer: &'a Optimizer) -> Planner<'a> {
        let from = &select.from;
        let joined = from.joins.iter();
        let joined = joined.map(|j| (&j.table, &j.view, j.offset, &j.facts));
        let tables: Vec<Table> = std::iter::once((&from.table, &from.view, 0, &from.facts))
            .chain(joined)
            .map(|(name, view, offset, facts)| Table {
                name,
                view: view.as_deref(),
                offset,
                facts,
                early: Vec::new(),
            })
            .collect();
        let mut planner = Planner {
            from,
            priced: tables.iter().all(|t| t.facts.statistics.is_some()),
            estimator: Estimator::of(select),
            tables,
            optimizer,
        };
        planner.find_early(select.filter.as_ref());
        planner
    }

    /// The tables a simple condition reads.
    fn tables_of(&self, condition: &BoundExpr) -> Vec<usize> {
        let mut out = Vec::new();
        each_column(condition, &mut |c| {
            let t = self.tables.partition_point(|t| t.offset <= c) - 1;
            if !out.contains(&t) {
                out.push(t);
            }
        });
        out
    }

    /// Whether a LEFT JOIN can make this table's columns NULL.
    fn padded(&self, table: usize) -> bool {
        table > 0 && self.from.joins[table - 1].kind == JoinKind::Left
    }

    /// Finds the conditions that can be tested while reading one table (§6). A row that
    /// fails one can never be part of a result row:
    /// - WHERE and INNER ON conditions on a table that no LEFT JOIN pads;
    /// - ON conditions on the joined table itself, for INNER and LEFT.
    fn find_early(&mut self, filter: Option<&BoundExpr>) {
        if self.tables.len() == 1 {
            return; // The Filter is right above the table already.
        }
        let mut found: Vec<(usize, BoundExpr)> = Vec::new();
        let mut look = |expr: &BoundExpr, joined: Option<usize>| {
            split(expr, &mut |condition| {
                if !simple(condition) {
                    return;
                }
                let [t] = self.tables_of(condition)[..] else {
                    return;
                };
                let left_on = joined.is_some_and(|j| self.padded(j));
                if joined == Some(t) || (!left_on && !self.padded(t)) {
                    found.push((t, condition.clone()));
                }
            });
        };
        if let Some(filter) = filter {
            look(filter, None);
        }
        for (i, join) in self.from.joins.iter().enumerate() {
            if let Some(on) = &join.on {
                look(on, Some(i + 1));
            }
        }
        for (t, condition) in found {
            let offset = self.tables[t].offset;
            let own = moved(&condition, &|c| c - offset);
            if !self.tables[t].early.contains(&own) && self.optimizer.flip(true) {
                self.tables[t].early.push(own);
            }
        }
    }

    // ----- Reading one table -----

    /// The ways to read table `t` for `conditions`, with a Filter above when `test`.
    fn reads(&self, t: usize, conditions: &[BoundExpr], test: bool) -> Vec<Side> {
        let table = &self.tables[t];
        let scan = whole(table.name, table.view, self.optimizer);
        let index_scan = |range| Plan::IndexScan {
            table: table.name.into(),
            range,
            backwards: false,
        };
        let normal: Vec<BoundExpr> = conditions.iter().flat_map(conditions_of).collect();
        let indexes = &table.facts.indexes;
        let plans = if self.priced || matches!(self.optimizer, Optimizer::Random(_)) {
            let ranges = indexes.iter().flat_map(|i| ranges(i, &normal));
            std::iter::once(scan)
                .chain(ranges.map(index_scan))
                .chain(text_searches(table.name, table.facts, &normal))
                .collect()
        } else {
            match choose_index(&normal, indexes, true) {
                Some(range) => vec![index_scan(range)],
                None => {
                    let mut searches = text_searches(table.name, table.facts, &normal);
                    searches.truncate(1);
                    if searches.is_empty() {
                        searches.push(scan);
                    }
                    searches
                }
            }
        };
        let test = if test { conditions } else { &[] };
        plans.into_iter().map(|p| self.side(t, p, test)).collect()
    }

    /// `plan`, which reads table `t`, with a Filter for `conditions` above it.
    fn side(&self, t: usize, plan: Plan, conditions: &[BoundExpr]) -> Side {
        let plan = match all_of(conditions.iter().cloned()) {
            Some(predicate) => Plan::Filter {
                input: Box::new(plan),
                predicate,
            },
            None => plan,
        };
        let price = || Rc::new(self.estimator.walk(&plan, &mut Vec::new()));
        Side {
            priced: self.priced.then(price),
            plan,
            offset: self.tables[t].offset,
        }
    }

    /// The ways to read table `t` through an index in the order of `keys`.
    fn ordered_reads(
        &self,
        t: usize,
        conditions: &[BoundExpr],
        test: bool,
        keys: &[(usize, bool)],
    ) -> Vec<Side> {
        let table = &self.tables[t];
        let normal: Vec<BoundExpr> = conditions.iter().flat_map(conditions_of).collect();
        let mut out = Vec::new();
        for index in &table.facts.indexes {
            let mut found = ranges(index, &normal);
            found.retain(|r| r.list.is_none());
            if found.is_empty() {
                found.push(IndexRange {
                    index: index.name.clone(),
                    ..IndexRange::default()
                });
            }
            for range in found {
                if let Some(backwards) = order_of(index, &range, keys) {
                    let plan = Plan::IndexScan {
                        table: table.name.into(),
                        range,
                        backwards,
                    };
                    out.push(self.side(t, plan, if test { conditions } else { &[] }));
                }
            }
        }
        out
    }

    /// Which of these costs is the lowest (or a random one).
    fn cheapest(&self, costs: impl IntoIterator<Item = f64>) -> usize {
        let costs: Vec<f64> = costs.into_iter().collect();
        self.optimizer.pick(costs.len()).unwrap_or_else(|| {
            let mut best = 0;
            for i in 1..costs.len() {
                if costs[i] < costs[best] {
                    best = i;
                }
            }
            best
        })
    }

    /// The best of `sides` for a query that needs `share` of the rows.
    fn best(&self, sides: Vec<Side>, share: f64) -> Side {
        let at = self.cheapest(sides.iter().map(|s| price(s.estimate(), share)));
        sides.into_iter().nth(at).expect("at least one way")
    }

    // ----- Joining -----

    /// The joined rows of FROM. With `first`, that table is read that way and comes
    /// first, so its order is kept: every join gives its rows in left-row order.
    fn joined(&self, share: f64, first: Option<(usize, Side)>) -> Side {
        let joins = &self.from.joins;
        let mut side: Option<Side> = None;
        // Runs of INNER and CROSS joins, each run followed by a LEFT JOIN.
        let mut start = 0;
        while start < self.tables.len() {
            let mut end = start + 1;
            if side.is_none() || !self.padded(start) {
                while end < self.tables.len() && !self.padded(end) {
                    end += 1;
                }
            }
            let run: Vec<usize> = (start..end).collect();
            let from_first = if start == 0 { first.clone() } else { None };
            let ons = || {
                let numbers = run.iter().filter(|&&t| t > 0);
                numbers.filter_map(|&t| joins[t - 1].on.as_ref())
            };
            let free = self.priced || matches!(self.optimizer, Optimizer::Random(_));
            let mut all_simple = true;
            for on in ons() {
                split(on, &mut |c| all_simple &= simple(c));
            }
            side = Some(
                if free && all_simple && !(side.is_some() && self.padded(start)) {
                    let mut linked = Vec::new();
                    for on in ons() {
                        split(on, &mut |c| linked.push(self.link(c, &run)));
                    }
                    self.any_order(side, &run, &linked, share, from_first)
                } else {
                    self.as_written(side, &run, share, from_first)
                },
            );
            start = end;
        }
        side.expect("at least one table")
    }

    fn link(&self, condition: &BoundExpr, run: &[usize]) -> Linked {
        let mut tables = self.tables_of(condition);
        tables.retain(|t| run.contains(t));
        Linked {
            condition: condition.clone(),
            tables,
        }
    }

    fn first_read(&self, t: usize, share: f64) -> Side {
        self.best(self.reads(t, &self.tables[t].early, true), share)
    }

    fn as_written(
        &self,
        base: Option<Side>,
        run: &[usize],
        share: f64,
        first: Option<(usize, Side)>,
    ) -> Side {
        let (mut side, rest) = match base {
            Some(base) => (base, run),
            None => {
                let first = first.map(|(_, side)| side);
                let side = first.unwrap_or_else(|| self.first_read(run[0], share));
                (side, &run[1..])
            }
        };
        for &t in rest {
            let join = &self.from.joins[t - 1];
            side = self.join(&side, t, join.kind, join.on.clone(), share);
        }
        side
    }

    /// Joins the tables of `run` to `base` in the best order (or a random one).
    fn any_order(
        &self,
        base: Option<Side>,
        run: &[usize],
        linked: &[Linked],
        share: f64,
        first: Option<(usize, Side)>,
    ) -> Side {
        // `placed` holds the run's tables joined so far, as positions in `run`.
        let extend = |side: &Side, placed: &[usize], next: usize| {
            let has = |t: &usize| placed.iter().any(|&p| run[p] == *t);
            // The run's first join is where conditions on the left side alone are tested.
            let joined_before = placed.len() > usize::from(base.is_none());
            let mut now = Vec::new();
            for link in linked {
                let ready = link.tables.iter().all(|t| *t == run[next] || has(t));
                let done = joined_before && link.tables.iter().all(has);
                if ready && !done && !self.is_early(link) {
                    now.push(link.condition.clone());
                }
            }
            let on = all_of(now);
            let kind = match on {
                Some(_) => JoinKind::Inner,
                None => JoinKind::Cross,
            };
            self.join(side, run[next], kind, on, share)
        };
        let start = |p: usize| match &first {
            Some((t, side)) => (*t == run[p]).then(|| side.clone()),
            None => Some(self.first_read(run[p], share)),
        };
        let n = run.len();
        if let Optimizer::Random(_) = self.optimizer {
            let mut left: Vec<usize> = (0..n).collect();
            let mut placed = Vec::new();
            let mut side = base.clone();
            while !left.is_empty() {
                let forced = first.as_ref().filter(|_| side.is_none());
                let at = match forced {
                    Some((t, _)) => left.iter().position(|&p| run[p] == *t).unwrap_or(0),
                    None => self.optimizer.pick(left.len()).unwrap_or(0),
                };
                let p = left.remove(at);
                side = match &side {
                    Some(side) => Some(extend(side, &placed, p)),
                    None => start(p),
                };
                placed.push(p);
            }
            return side.expect("a run has a table");
        }
        let price = |s: &Side| price(s.estimate(), share);
        if n > ALL_ORDERS {
            let mut placed: Vec<usize> = Vec::new();
            let mut side = base.clone();
            while placed.len() < n {
                let next = (0..n).filter(|p| !placed.contains(p));
                let ways = next.filter_map(|p| match &side {
                    Some(side) => Some((p, extend(side, &placed, p))),
                    None => start(p).map(|s| (p, s)),
                });
                // Fewest rows first: that keeps every later join small.
                let rows = |s: &Side| (s.estimate().rows, price(s));
                // Never `partial_cmp`: with absurd row counts (a damaged file) a product
                // can be infinite times 0, which is no number.
                let best = ways.min_by(|(_, a), (_, b)| {
                    let (a, b) = (rows(a), rows(b));
                    a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1))
                });
                let (p, best) = best.expect("a table is left");
                placed.push(p);
                side = Some(best);
            }
            return side.expect("a run has a table");
        }
        // The best way to join each set of tables, from small sets to large ones.
        let mut best: Vec<Option<Side>> = vec![None; 1 << n];
        best[0].clone_from(&base);
        for set in 0..(1usize << n) {
            let placed: Vec<usize> = (0..n).filter(|p| set & (1 << p) != 0).collect();
            if set != 0 && best[set].is_none() {
                continue; // Cannot be reached: it lacks the table that comes first.
            }
            for p in (0..n).filter(|p| set & (1 << p) == 0) {
                let way = match &best[set] {
                    Some(side) => Some(extend(side, &placed, p)),
                    None => start(p),
                };
                let to = &mut best[set | (1 << p)];
                if let Some(way) = way {
                    if to.as_ref().is_none_or(|b| price(&way) < price(b)) {
                        *to = Some(way);
                    }
                }
            }
        }
        best.pop().flatten().expect("all tables can be joined")
    }

    /// Whether the condition is tested while its only table is read, so that no join
    /// has to test it.
    fn is_early(&self, link: &Linked) -> bool {
        let mut columns = 0;
        each_column(&link.condition, &mut |_| columns += 1);
        let [t] = self.tables_of(&link.condition)[..] else {
            return false;
        };
        if self.padded(t) {
            // Its own ON tested the condition, but the padded rows did not meet it.
            return false;
        }
        let offset = self.tables[t].offset;
        let early = &self.tables[t].early;
        columns > 0 && early.contains(&moved(&link.condition, &|c| c - offset))
    }

    /// `left` joined with table `t`, by the best method.
    fn join(
        &self,
        left: &Side,
        t: usize,
        kind: JoinKind,
        on: Option<BoundExpr>,
        share: f64,
    ) -> Side {
        let table = &self.tables[t];
        let conditions = on.as_ref().map(conditions_of).unwrap_or_default();
        let (offset, width) = (table.offset, table.facts.width);
        let keys = equalities(&conditions, offset, width);
        let lookups = self.lookups(t, &conditions);
        let index_method = |lookup: IndexRange| JoinMethod::Index {
            table: table.name.into(),
            lookup: Box::new(lookup),
            filter: all_of(table.early.iter().cloned()),
        };
        let random = matches!(self.optimizer, Optimizer::Random(_));
        let mut methods = Vec::new();
        if self.priced || random {
            methods.extend(lookups.into_iter().map(|(_, lookup)| index_method(lookup)));
        } else if at_most_one_row(&left.plan, &self.tables) {
            let best = lookups.into_iter().max_by_key(|(index, range)| {
                let one = is_one_row(index, range);
                (one, range.equal.len(), Reverse(&index.name))
            });
            methods.extend(best.map(|(_, lookup)| index_method(lookup)));
        }
        let right = self.first_read(t, 1.0);
        // By rules, an index join is always better for one row; else it is a choice.
        if self.priced || random || methods.is_empty() {
            // With a key, nested loops can never be much better, and they are much
            // worse when the tables have grown since the last ANALYZE.
            let right = || Box::new(right.plan.clone());
            if keys.is_empty() || random {
                methods.push(JoinMethod::NestedLoop { right: right() });
            }
            if !keys.is_empty() {
                let right = right();
                methods.push(JoinMethod::Hash { right, keys });
            }
        }
        let mut priced: Vec<Option<Priced>> = methods
            .iter()
            .map(|method| {
                let step = JoinStep {
                    left: left.priced.as_deref()?,
                    left_offset: left.offset,
                    right: right.priced.as_deref(),
                    kind,
                    on: &conditions,
                    offset,
                    width,
                    method,
                };
                Some(self.estimator.join(step))
            })
            .collect();
        let costs = priced
            .iter()
            .map(|p| p.as_ref().map_or(0.0, |p| price(p.estimate, share)));
        let at = self.cheapest(costs);
        Side {
            plan: Plan::Join {
                left: Box::new(left.plan.clone()),
                left_offset: left.offset,
                kind,
                on,
                offset,
                width,
                method: methods.swap_remove(at),
            },
            priced: priced.swap_remove(at).map(Rc::new),
            offset: 0,
        }
    }

    /// The index lookups that can find table `t`'s rows for a left row: equalities on
    /// an index's first columns, at least one of them with a column of the left side.
    fn lookups(&self, t: usize, on: &[BoundExpr]) -> Vec<(&'a IndexInfo, IndexRange)> {
        let table = &self.tables[t];
        let early: Vec<BoundExpr> = table.early.iter().flat_map(conditions_of).collect();
        let keys = equalities(on, table.offset, table.facts.width);
        let mut out = Vec::new();
        for index in &table.facts.indexes {
            let mut linked = false;
            let mut equal = Vec::new();
            for &c in &index.columns {
                let key = keys.iter().find(|(_, right)| *right == table.offset + c);
                let value = match key {
                    Some((left, _)) => {
                        linked = true;
                        Some(BoundExpr::Column(*left))
                    }
                    None => early.iter().find_map(|e| match e {
                        BoundExpr::Binary {
                            op: BinaryOp::Eq,
                            left,
                            right,
                        } if **left == BoundExpr::Column(c) && row_free(right) => {
                            Some(right.as_ref().clone())
                        }
                        _ => None,
                    }),
                };
                let Some(value) = value else { break };
                equal.push((c, value));
            }
            if linked {
                let range = IndexRange {
                    index: index.name.clone(),
                    equal,
                    ..IndexRange::default()
                };
                out.push((index, range));
            }
        }
        out
    }
}

/// The equalities `left column = table column` among `conditions` (from
/// [`conditions_of`]), as pairs of positions in the joined row.
fn equalities(conditions: &[BoundExpr], offset: usize, width: usize) -> Vec<(usize, usize)> {
    let own = |c: usize| (offset..offset + width).contains(&c);
    let mut out = Vec::new();
    for condition in conditions {
        if let BoundExpr::Binary {
            op: BinaryOp::Eq,
            left,
            right,
        } = condition
        {
            if let (BoundExpr::Column(a), BoundExpr::Column(b)) = (left.as_ref(), right.as_ref()) {
                match (own(*a), own(*b)) {
                    (false, true) => out.push((*a, *b)),
                    (true, false) => out.push((*b, *a)),
                    _ => {}
                }
            }
        }
    }
    out
}

fn at_most_one_row(plan: &Plan, tables: &[Table]) -> bool {
    let one = |table: &str, range: &IndexRange| {
        let table = tables.iter().find(|t| t.name == table);
        table.is_some_and(|t| {
            let index = t.facts.indexes.iter().find(|i| i.name == range.index);
            index.is_some_and(|i| is_one_row(i, range))
        })
    };
    match plan {
        Plan::IndexScan { table, range, .. } => one(table, range),
        Plan::Filter { input, .. } => at_most_one_row(input, tables),
        Plan::Join {
            left,
            method: JoinMethod::Index { table, lookup, .. },
            ..
        } => one(table, lookup) && at_most_one_row(left, tables),
        _ => false,
    }
}

/// The plan for a SELECT.
pub fn plan_select(select: &BoundSelect) -> Plan {
    plan_select_with(select, &Optimizer::Auto)
}

/// The plan for a SELECT, chosen as `optimizer` says.
pub fn plan_select_with(select: &BoundSelect, optimizer: &Optimizer) -> Plan {
    if let Optimizer::Off = optimizer {
        return finish(select, plan_off(select), false, false);
    }
    let mut reordered = None;
    if let Some(filter) = select.filter.as_ref().and_then(safe_first) {
        reordered.get_or_insert_with(|| select.clone()).filter = Some(filter);
    }
    for (i, join) in select.from.joins.iter().enumerate() {
        if let Some(on) = join.on.as_ref().and_then(safe_first) {
            let select = reordered.get_or_insert_with(|| select.clone());
            select.from.joins[i].on = Some(on);
        }
    }
    let select = reordered.as_ref().unwrap_or(select);
    if let Some(ends) = index_ends(select).filter(|_| optimizer.flip(true)) {
        return finish(select, Source::Grouped(ends), false, true);
    }
    let planner = Planner::new(select, optimizer);
    let where_conditions: Vec<BoundExpr> = {
        let mut out = Vec::new();
        if let Some(filter) = &select.filter {
            split(filter, &mut |c| out.push(c.clone()));
        }
        out
    };
    let alone = planner.tables.len() == 1;
    let only = needed_index(&where_conditions, &select.from.facts.indexes).filter(|_| alone);
    let source = |share: f64| {
        if let Some(range) = &only {
            let plan = Plan::IndexScan {
                table: select.from.table.clone(),
                range: range.clone(),
                backwards: false,
            };
            vec![planner.side(0, plan, &[])]
        } else if alone {
            planner.reads(0, &where_conditions, false)
        } else {
            vec![planner.joined(share, None)]
        }
    };
    let top = optimizer.flip(true);
    // Every whole plan worth looking at.
    let mut plans: Vec<Plan> = source(1.0)
        .into_iter()
        .map(|s| finish(select, Source::Rows(s.plan), false, top))
        .collect();
    // LIMIT without a sort: starting quickly can beat a lower cost for all rows.
    let share = match select.limit {
        Some(limit) if planner.priced && !alone && select.grouping.is_none() => {
            let all = planner.joined(1.0, None).estimate().rows;
            (limit as f64 / all.max(1.0)).min(1.0)
        }
        _ => 1.0,
    };
    if share < 1.0 && select.order_by.is_empty() {
        let quick = planner.joined(share, None).plan;
        plans.push(finish(select, Source::Rows(quick), false, top));
    }
    // ORDER BY through an index: its table comes first, and nothing is sorted.
    if let Some((t, keys)) = order_table(select, &planner).filter(|_| only.is_none()) {
        let by_rule = alone
            && select.filter.is_none()
            && select.limit.is_some_and(|l| l <= RULE_ORDERED_LIMIT);
        let random = matches!(optimizer, Optimizer::Random(_));
        if planner.priced || by_rule || random {
            let conditions = if alone {
                &where_conditions
            } else {
                &planner.tables[t].early
            };
            let ordered = planner.ordered_reads(t, conditions, !alone, &keys);
            let mut ordered: Vec<Plan> = ordered
                .into_iter()
                .map(|side| {
                    let side = if alone {
                        side
                    } else {
                        planner.joined(share, Some((t, side)))
                    };
                    finish(select, Source::Rows(side.plan), true, top)
                })
                .collect();
            if planner.priced || random {
                plans.append(&mut ordered);
            } else if !ordered.is_empty() {
                plans = vec![ordered.swap_remove(0)];
            }
        }
    }
    if let Some(at) = optimizer.pick(plans.len()) {
        return plans.swap_remove(at);
    }
    let cost = |p: &Plan| planner.estimator.walk(p, &mut Vec::new()).estimate.cost;
    let at = if planner.priced && plans.len() > 1 {
        planner.cheapest(plans.iter().map(cost))
    } else {
        0
    };
    plans.swap_remove(at)
}

/// The table whose rows ORDER BY sorts, if all its keys are plain columns of one table
/// that can come first in the joins; and the keys as that table's columns, each with
/// whether it is descending.
fn order_table(select: &BoundSelect, planner: &Planner) -> Option<(usize, Vec<(usize, bool)>)> {
    if select.grouping.is_some() || select.order_by.is_empty() {
        return None;
    }
    let mut table = None;
    let mut keys = Vec::new();
    for key in &select.order_by {
        let BoundExpr::Column(c) = key.expr else {
            return None;
        };
        let t = planner.tables.partition_point(|t| t.offset <= c) - 1;
        if *table.get_or_insert(t) != t {
            return None;
        }
        keys.push((c - planner.tables[t].offset, key.descending));
    }
    let t = table?;
    // It must be in the first run of INNER and CROSS joins; and to come before the
    // first table written, that run must allow any order.
    let joins = &select.from.joins[..t];
    let can_lead = t == 0 || {
        let run = select
            .from
            .joins
            .iter()
            .take_while(|j| j.kind != JoinKind::Left);
        let mut all_simple = true;
        for on in run.filter_map(|j| j.on.as_ref()) {
            split(on, &mut |c| all_simple &= simple(c));
        }
        let free = planner.priced || matches!(planner.optimizer, Optimizer::Random(_));
        free && all_simple && joins.iter().all(|j| j.kind != JoinKind::Left)
    };
    can_lead.then_some((t, keys))
}

/// `MIN` and `MAX` of a whole table, each through an index that starts with its column.
fn index_ends(select: &BoundSelect) -> Option<Plan> {
    let grouping = select.grouping.as_ref()?;
    let whole_table =
        select.filter.is_none() && select.from.joins.is_empty() && grouping.keys.is_empty();
    if !whole_table || grouping.aggregates.is_empty() {
        return None;
    }
    let end = |a: &Aggregate| {
        let (AggregateFunction::Min | AggregateFunction::Max, Some(BoundExpr::Column(c))) =
            (a.function, &a.arg)
        else {
            return None;
        };
        let indexes = &select.from.facts.indexes;
        let index = indexes.iter().find(|i| i.columns.first() == Some(c))?;
        Some(IndexEnd {
            function: a.function,
            column: *c,
            index: index.name.clone(),
        })
    };
    Some(Plan::IndexEnds {
        table: select.from.table.clone(),
        ends: grouping.aggregates.iter().map(end).collect::<Option<_>>()?,
    })
}

/// What the steps of [`finish`] get their rows from.
enum Source {
    /// The FROM's rows, before WHERE.
    Rows(Plan),
    /// The group rows themselves.
    Grouped(Plan),
}

/// The steps above FROM: WHERE, grouping, HAVING, ORDER BY, LIMIT, the select list. With
/// `ordered`, the rows come in ORDER BY's order already. `top` uses TopN where it fits.
fn finish(select: &BoundSelect, source: impl Into<Source>, ordered: bool, top: bool) -> Plan {
    let filter = |input: Plan, predicate: &Option<BoundExpr>| match predicate {
        None => input,
        Some(predicate) => Plan::Filter {
            input: Box::new(input),
            predicate: predicate.clone(),
        },
    };
    let having = select.grouping.as_ref().and_then(|g| g.having.clone());
    let mut plan = match (source.into(), &select.grouping) {
        (Source::Rows(plan), Some(grouping)) => {
            let grouped = Plan::Aggregate {
                input: Box::new(filter(plan, &select.filter)),
                keys: grouping.keys.clone(),
                aggregates: grouping.aggregates.clone(),
            };
            filter(grouped, &having)
        }
        (Source::Rows(plan), None) => filter(plan, &select.filter),
        (Source::Grouped(plan), _) => filter(plan, &having),
    };
    let sorts = !select.order_by.is_empty() && !ordered;
    plan = match select.limit {
        Some(limit) if sorts && top => {
            return project(
                select,
                Plan::TopN {
                    input: Box::new(plan),
                    keys: select.order_by.clone(),
                    limit,
                },
            );
        }
        _ if sorts => Plan::Sort {
            input: Box::new(plan),
            keys: select.order_by.clone(),
        },
        _ => plan,
    };
    if let Some(limit) = select.limit {
        plan = Plan::Limit {
            input: Box::new(plan),
            limit,
        };
    }
    project(select, plan)
}

impl From<Plan> for Source {
    fn from(plan: Plan) -> Source {
        Source::Rows(plan)
    }
}

fn project(select: &BoundSelect, input: Plan) -> Plan {
    Plan::Project {
        input: Box::new(input),
        columns: select.columns.iter().map(|c| c.expr.clone()).collect(),
    }
}

/// Every row of a table or a view.
fn whole(name: &str, view: Option<&BoundSelect>, optimizer: &Optimizer) -> Plan {
    match view {
        None => Plan::Scan { table: name.into() },
        Some(select) => Plan::View {
            name: name.into(),
            plan: Box::new(plan_select_with(select, optimizer)),
        },
    }
}

/// The FROM as Phase 7 planned it: an index by the rules without joins; else scans,
/// joined as written, by hash where ON has a key.
fn plan_off(select: &BoundSelect) -> Plan {
    let from = &select.from;
    if from.joins.is_empty() {
        let conditions = select.filter.as_ref().map(conditions_of);
        return match choose_index(&conditions.unwrap_or_default(), &from.facts.indexes, false) {
            Some(range) => Plan::IndexScan {
                table: from.table.clone(),
                range,
                backwards: false,
            },
            None => whole(&from.table, from.view.as_deref(), &Optimizer::Off),
        };
    }
    let mut plan = whole(&from.table, from.view.as_deref(), &Optimizer::Off);
    for join in &from.joins {
        let conditions = join.on.as_ref().map(conditions_of).unwrap_or_default();
        let keys = equalities(&conditions, join.offset, join.facts.width);
        let right = Box::new(whole(&join.table, join.view.as_deref(), &Optimizer::Off));
        plan = Plan::Join {
            left: Box::new(plan),
            left_offset: 0,
            kind: join.kind,
            on: join.on.clone(),
            offset: join.offset,
            width: join.facts.width,
            method: if keys.is_empty() {
                JoinMethod::NestedLoop { right }
            } else {
                JoinMethod::Hash { right, keys }
            },
        };
    }
    plan
}

/// The rows of `table` that match `filter` (all rows without one). UPDATE and DELETE
/// use this to collect the rows they change.
pub fn rows(
    table: &str,
    filter: Option<&BoundExpr>,
    facts: &TableFacts,
    optimizer: &Optimizer,
) -> Plan {
    // The plan of `SELECT ... FROM table WHERE filter`, without its select list.
    let select = BoundSelect {
        from: BoundFrom {
            facts: facts.clone(),
            ..BoundFrom::table(table)
        },
        columns: Vec::new(),
        filter: filter.cloned(),
        grouping: None,
        order_by: Vec::new(),
        limit: None,
    };
    match plan_select_with(&select, optimizer) {
        Plan::Project { input, .. } => *input,
        other => other,
    }
}

// ----- Pricing a plan -----

/// Prices any plan of one SELECT, or of an UPDATE's or DELETE's rows.
struct Estimator<'a> {
    facts: HashMap<&'a str, &'a TableFacts>,
}

/// What is known about a step's rows.
struct Priced {
    estimate: Estimate,
    /// The statistics behind each position.
    cols: Vec<Col>,
    /// The conditions (as [`conditions_of`] writes them) all its rows meet, so that
    /// one tested again further up is not counted again.
    met: Vec<BoundExpr>,
}

/// One join, as [`Estimator::join`] prices it.
struct JoinStep<'p> {
    left: &'p Priced,
    left_offset: usize,
    /// For the methods that read the table into memory.
    right: Option<&'p Priced>,
    kind: JoinKind,
    /// ON, from [`conditions_of`].
    on: &'p [BoundExpr],
    offset: usize,
    width: usize,
    method: &'p JoinMethod,
}

/// Those of `conditions` that are not known to be met already.
fn unmet(conditions: &[BoundExpr], met: &[BoundExpr]) -> Vec<BoundExpr> {
    let new = conditions.iter().filter(|c| !met.contains(c));
    new.cloned().collect()
}

impl<'a> Estimator<'a> {
    fn of(select: &'a BoundSelect) -> Estimator<'a> {
        let from = &select.from;
        let joined = from.joins.iter().map(|j| (j.table.as_str(), &j.facts));
        Estimator {
            facts: std::iter::once((from.table.as_str(), &from.facts))
                .chain(joined)
                .collect(),
        }
    }

    /// Whether every table has statistics; without, no step can be priced.
    fn can_price(&self) -> bool {
        self.facts.values().all(|f| f.statistics.is_some())
    }

    /// Prices `plan`, adding the estimate of each of its steps to `steps`, in the order
    /// they print. Only if [`Estimator::can_price`].
    fn walk(&self, plan: &Plan, steps: &mut Vec<Estimate>) -> Priced {
        let at = steps.len();
        steps.push(Estimate::default());
        let priced = self.price(plan, steps);
        steps[at] = priced.estimate;
        priced
    }

    fn price(&self, plan: &Plan, steps: &mut Vec<Estimate>) -> Priced {
        let after = |input: Priced, estimate: Estimate| Priced { estimate, ..input };
        match plan {
            Plan::Scan { table } => {
                let facts = self.facts[table.as_str()];
                let statistics = facts.statistics.as_ref();
                Priced {
                    estimate: statistics.map(|s| cost::scan(s)).unwrap_or_default(),
                    cols: columns_of(statistics, facts.width),
                    met: Vec::new(),
                }
            }
            Plan::IndexScan { table, range, .. } => {
                let facts = self.facts[table.as_str()];
                Priced {
                    estimate: index_lookup(facts, range),
                    cols: columns_of(facts.statistics.as_ref(), facts.width),
                    met: range.conditions(),
                }
            }
            Plan::TextSearch {
                table,
                column,
                query,
                ..
            } => {
                let facts = self.facts[table.as_str()];
                let statistics = facts.statistics.as_ref();
                Priced {
                    estimate: statistics.map(|s| cost::text_search(s)).unwrap_or_default(),
                    cols: columns_of(statistics, facts.width),
                    met: vec![BoundExpr::Call {
                        function: Builtin::Match,
                        args: vec![BoundExpr::Column(*column), query.clone()],
                    }],
                }
            }
            // Not priced: a view has no statistics (see `can_price`).
            Plan::View { .. } => Priced {
                estimate: Estimate::default(),
                cols: Vec::new(),
                met: Vec::new(),
            },
            Plan::IndexEnds { ends, .. } => Priced {
                estimate: cost::index_ends(ends.len()),
                cols: vec![None; ends.len()],
                met: Vec::new(),
            },
            Plan::Join {
                left,
                left_offset,
                kind,
                on,
                offset,
                width,
                method,
            } => {
                let left = self.walk(left, steps);
                let right = match method {
                    JoinMethod::NestedLoop { right } | JoinMethod::Hash { right, .. } => {
                        Some(self.walk(right, steps))
                    }
                    JoinMethod::Index { .. } => None,
                };
                self.join(JoinStep {
                    left: &left,
                    left_offset: *left_offset,
                    right: right.as_ref(),
                    kind: *kind,
                    on: &on.as_ref().map(conditions_of).unwrap_or_default(),
                    offset: *offset,
                    width: *width,
                    method,
                })
            }
            Plan::Filter { input, predicate } => {
                let mut input = self.walk(input, steps);
                let conditions = unmet(&conditions_of(predicate), &input.met);
                let share = share_of_all(&conditions, &input.cols);
                input.met.extend(conditions);
                let estimate = input.estimate.filter(share);
                after(input, estimate)
            }
            Plan::Aggregate {
                input,
                keys,
                aggregates,
            } => {
                let input = self.walk(input, steps);
                let rows = input.estimate.rows;
                let values = |&k: &usize| cost::different_values(&input.cols, k).unwrap_or(rows);
                let groups = keys.iter().map(values).product::<f64>().min(rows);
                let mut cols: Vec<Col> = keys.iter().map(|&k| input.cols[k].clone()).collect();
                cols.resize(keys.len() + aggregates.len(), None);
                Priced {
                    estimate: input.estimate.aggregate(groups),
                    cols,
                    met: Vec::new(),
                }
            }
            Plan::Sort { input, .. } => {
                let input = self.walk(input, steps);
                let estimate = input.estimate.sort();
                after(input, estimate)
            }
            Plan::TopN { input, limit, .. } => {
                let input = self.walk(input, steps);
                let estimate = input.estimate.top(*limit);
                after(input, estimate)
            }
            Plan::Limit { input, limit } => {
                let input = self.walk(input, steps);
                let estimate = input.estimate.limit(*limit);
                after(input, estimate)
            }
            Plan::Project { input, .. } => {
                let input = self.walk(input, steps);
                let estimate = input.estimate.project();
                after(input, estimate)
            }
        }
    }
}

impl Estimator<'_> {
    fn join(&self, step: JoinStep) -> Priced {
        let (offset, width) = (step.offset, step.width);
        let shift = |c: &BoundExpr, by: usize| moved(c, &|c| c + by);
        let shift_all = |from: &[BoundExpr], by: usize| -> Vec<BoundExpr> {
            from.iter().map(|c| shift(c, by)).collect()
        };
        let mut cols: Vec<Col> = vec![None; step.left_offset];
        cols.extend(step.left.cols.iter().cloned());
        cols.resize(cols.len().max(offset + width), None);
        let left_met = shift_all(&step.left.met, step.left_offset);
        // What the table's rows meet before ON is tested, and what is known of them.
        let (own, right_met, table_rows) = match (step.method, step.right) {
            (JoinMethod::Index { table, filter, .. }, _) => {
                let facts = self.facts[table.as_str()];
                let own = columns_of(facts.statistics.as_ref(), width);
                let early = filter.as_ref().map(conditions_of).unwrap_or_default();
                let all = facts.statistics.as_ref().map_or(0.0, |s| s.rows as f64);
                let rows = (all * share_of_all(&early, &own)).max(1.0);
                (own, shift_all(&early, offset), rows)
            }
            (_, Some(right)) => {
                let rows = right.estimate.rows;
                (right.cols.clone(), shift_all(&right.met, offset), rows)
            }
            (_, None) => unreachable!("only an index join has no right side"),
        };
        for (i, col) in own.into_iter().enumerate() {
            cols[offset + i] = col;
        }
        let mut met = left_met.clone();
        met.extend(right_met);
        let share = share_of_all(&unmet(step.on, &met), &cols);
        let is_left = step.kind == JoinKind::Left;
        let left = step.left.estimate;
        let estimate = match (step.method, step.right) {
            (JoinMethod::Index { table, lookup, .. }, _) => {
                let found = index_lookup(self.facts[table.as_str()], lookup);
                left.index_join(found, table_rows, share, is_left)
            }
            (method, right) => {
                let keys = match method {
                    JoinMethod::Hash { keys, .. } => {
                        let equal = |&(l, r): &(usize, usize)| {
                            cost::share_equal(l, &BoundExpr::Column(r), &cols)
                        };
                        Some(keys.iter().map(equal).product())
                    }
                    _ => None,
                };
                let right = right.map(|r| r.estimate).unwrap_or_default();
                left.join(right, share, keys, is_left)
            }
        };
        Priced {
            estimate,
            cols,
            // LEFT keeps rows that meet neither ON nor the table's own conditions.
            met: if is_left { left_met } else { met },
        }
    }
}

fn index_lookup(facts: &TableFacts, range: &IndexRange) -> Estimate {
    let index = facts.indexes.iter().find(|i| i.name == range.index);
    let statistics = facts.statistics.as_ref();
    statistics
        .map(|s| cost::index_read(s, index, range))
        .unwrap_or_default()
}

// ----- Printing a plan -----

impl Plan {
    /// The steps that feed this one, each with where its rows start in this step's
    /// rows. All walks over a plan (printing, pricing, running) take the steps in this
    /// order, so a step has the same number in each.
    fn inputs(&self) -> Vec<(&Plan, usize)> {
        match self {
            Plan::Scan { .. }
            | Plan::IndexScan { .. }
            | Plan::TextSearch { .. }
            | Plan::IndexEnds { .. } => Vec::new(),
            Plan::View { plan, .. } => vec![(plan.as_ref(), 0)],
            Plan::Join {
                left,
                left_offset,
                offset,
                method,
                ..
            } => {
                let mut out = vec![(left.as_ref(), *left_offset)];
                match method {
                    JoinMethod::NestedLoop { right } | JoinMethod::Hash { right, .. } => {
                        out.push((right.as_ref(), *offset))
                    }
                    JoinMethod::Index { .. } => {}
                }
                out
            }
            Plan::Filter { input, .. }
            | Plan::Aggregate { input, .. }
            | Plan::Sort { input, .. }
            | Plan::TopN { input, .. }
            | Plan::Limit { input, .. }
            | Plan::Project { input, .. } => vec![(input.as_ref(), 0)],
        }
    }

    /// This step alone, as EXPLAIN shows it. `shift` is where its rows start in the
    /// joined row.
    fn text(&self, shift: usize) -> String {
        let shifted = |e: &BoundExpr| match shift {
            0 => e.to_string(),
            _ => moved(e, &|c| c + shift).to_string(),
        };
        let sort_keys = |keys: &[SortKey]| {
            let key =
                |k: &SortKey| format!("{}{}", k.expr, if k.descending { " DESC" } else { "" });
            keys.iter().map(key).collect::<Vec<_>>().join(", ")
        };
        match self {
            Plan::Scan { table } => format!("Scan {table}"),
            Plan::IndexScan {
                table,
                range,
                backwards,
            } => {
                let back = if *backwards { " backwards" } else { "" };
                format!("IndexScan {table} using {}{back}", range.text(shift))
            }
            Plan::TextSearch {
                table,
                index,
                column,
                query,
            } => format!(
                "TextSearch {table} using {index} (#{} {query})",
                column + shift
            ),
            Plan::View { name, .. } => format!("View {name}"),
            Plan::IndexEnds { table, ends } => {
                let ends: Vec<String> = ends
                    .iter()
                    .map(|e| format!("{}(#{}) using {}", e.function.as_str(), e.column, e.index))
                    .collect();
                format!("IndexEnds {table} {}", ends.join(", "))
            }
            Plan::Join {
                kind,
                on,
                offset,
                method,
                ..
            } => {
                let kind = kind.as_str();
                let on = on.as_ref();
                match method {
                    JoinMethod::NestedLoop { .. } => {
                        let on = on.map(|on| format!(" {on}")).unwrap_or_default();
                        format!("NestedLoopJoin {kind}{on}")
                    }
                    JoinMethod::Hash { keys, .. } => {
                        // The key pairs (left = table), then the whole ON.
                        let key = |(l, r): &(usize, usize)| format!("#{l} = #{r}");
                        let keys = keys.iter().map(key).collect::<Vec<_>>().join(", ");
                        let on = on.map(|on| format!(" on {on}")).unwrap_or_default();
                        format!("HashJoin {kind} keys {keys}{on}")
                    }
                    JoinMethod::Index {
                        table,
                        lookup,
                        filter,
                    } => {
                        let lookup = lookup.text(*offset);
                        let on = on.map(|on| format!(" on {on}")).unwrap_or_default();
                        let filter = filter
                            .as_ref()
                            .map(|f| format!(" filter {}", moved(f, &|c| c + offset)));
                        let filter = filter.unwrap_or_default();
                        format!("IndexJoin {kind} {table} using {lookup}{on}{filter}")
                    }
                }
            }
            Plan::Filter { predicate, .. } => format!("Filter {}", shifted(predicate)),
            Plan::Aggregate {
                keys, aggregates, ..
            } => {
                let keys: Vec<String> = keys.iter().map(|k| format!("#{k}")).collect();
                let aggregates: Vec<String> = aggregates.iter().map(|a| a.to_string()).collect();
                let mut text = String::from("Aggregate");
                if !keys.is_empty() {
                    text += &format!(" group {}", keys.join(", "));
                }
                if !aggregates.is_empty() {
                    text += if keys.is_empty() { " " } else { "; " };
                    text += &aggregates.join(", ");
                }
                text
            }
            Plan::Sort { keys, .. } => format!("Sort {}", sort_keys(keys)),
            Plan::TopN { keys, limit, .. } => format!("TopN {limit} by {}", sort_keys(keys)),
            Plan::Limit { limit, .. } => format!("Limit {limit}"),
            Plan::Project { columns, .. } => {
                let columns: Vec<String> = columns.iter().map(BoundExpr::to_string).collect();
                format!("Project {}", columns.join(", "))
            }
        }
    }

    /// One line per step, each indented under the step it feeds.
    fn lines(&self, indent: usize, shift: usize, out: &mut Vec<String>) {
        out.push(format!("{:w$}{}", "", self.text(shift), w = indent * 2));
        // Inside a view, columns are counted from its own first table.
        let shift = if matches!(self, Plan::View { .. }) {
            0
        } else {
            shift
        };
        for (input, offset) in self.inputs() {
            input.lines(indent + 1, shift + offset, out);
        }
    }

    /// Calls `f` with every expression of this step and of the steps below it.
    fn each_expression<'p>(&'p self, f: &mut impl FnMut(&'p BoundExpr)) {
        match self {
            Plan::IndexScan { range, .. } => range.expressions().for_each(&mut *f),
            Plan::Join { on, method, .. } => {
                on.iter().for_each(&mut *f);
                if let JoinMethod::Index { lookup, filter, .. } = method {
                    lookup.expressions().chain(filter).for_each(&mut *f);
                }
            }
            Plan::Filter { predicate, .. } => f(predicate),
            Plan::Aggregate { aggregates, .. } => aggregates
                .iter()
                .filter_map(|a| a.arg.as_ref())
                .for_each(&mut *f),
            Plan::Sort { keys, .. } | Plan::TopN { keys, .. } => {
                keys.iter().map(|k| &k.expr).for_each(&mut *f)
            }
            Plan::Project { columns, .. } => columns.iter().for_each(&mut *f),
            Plan::TextSearch { query, .. } => f(query),
            Plan::Scan { .. } | Plan::View { .. } | Plan::IndexEnds { .. } | Plan::Limit { .. } => {
            }
        }
        for (input, _) in self.inputs() {
            input.each_expression(f);
        }
    }

    /// Every subquery in this plan, and in their plans, each once, by number.
    fn subqueries(&self) -> Vec<(BoundSubquery, Plan)> {
        fn held(plan: &Plan) -> Vec<BoundSubquery> {
            let mut out = Vec::new();
            plan.each_expression(&mut |e| out.extend(e.subqueries().into_iter().cloned()));
            out
        }
        let mut found: Vec<(BoundSubquery, Plan)> = Vec::new();
        let mut todo = held(self);
        while let Some(sub) = todo.pop() {
            if found.iter().any(|(s, _)| s.id == sub.id) {
                continue; // An ORDER BY alias repeats its select-list subquery.
            }
            let plan = plan_select(&sub.select);
            todo.extend(held(&plan));
            found.push((sub, plan));
        }
        found.sort_by_key(|(s, _)| s.id);
        found
    }
}

/// What a step did in all its runs, for EXPLAIN ANALYZE. The time includes the steps
/// below it.
#[derive(Debug, Clone, Copy, Default)]
pub struct Actual {
    pub rows: u64,
    pub time: std::time::Duration,
    pub runs: u64,
}

/// The actual numbers of each step, by subquery number (0: the main query) and the
/// step's place in the printed plan.
pub type Actuals = HashMap<(usize, usize), Actual>;

/// What `plan`, a plan for `select`, is expected to do; `None` without statistics.
pub fn estimate(select: &BoundSelect, plan: &Plan) -> Option<Estimate> {
    let estimator = Estimator::of(select);
    let price = || estimator.walk(plan, &mut Vec::new()).estimate;
    estimator.can_price().then(price)
}

/// The text of EXPLAIN for a SELECT, with `actuals` for EXPLAIN ANALYZE.
pub fn explain_select(select: &BoundSelect, actuals: Option<&Actuals>) -> String {
    describe(&plan_select(select), Some(Estimator::of(select)), actuals)
}

/// The text of EXPLAIN for the rows an UPDATE or DELETE changes.
pub fn explain_rows(table: &str, filter: Option<&BoundExpr>, facts: &TableFacts) -> String {
    let estimator = Estimator {
        facts: HashMap::from([(table, facts)]),
    };
    let plan = rows(table, filter, facts, &Optimizer::Auto);
    describe(&plan, Some(estimator), None)
}

/// The plan, then each subquery's plan under a line saying how often it runs. Columns
/// print as `#position`. Steps show their estimates when their tables have statistics;
/// they do not include subqueries, whose own plans say what one run costs.
fn describe(plan: &Plan, estimator: Option<Estimator>, actuals: Option<&Actuals>) -> String {
    let mut lines = annotated(plan, 0, 0, estimator.as_ref(), actuals);
    for (sub, plan) in plan.subqueries() {
        let runs = if sub.correlated {
            "correlated: runs per row"
        } else {
            "runs once"
        };
        lines.push((format!("${} ({runs})", sub.id), String::new()));
        let own = estimator.as_ref().map(|_| Estimator::of(&sub.select));
        lines.extend(annotated(&plan, 1, sub.id, own.as_ref(), actuals));
    }
    let noted = lines.iter().filter(|(_, notes)| !notes.is_empty());
    let width = noted.map(|(text, _)| text.chars().count()).max();
    let mut out = String::new();
    for (text, notes) in &lines {
        out.push_str(text);
        if !notes.is_empty() {
            let gap = width.unwrap_or(0) + 2 - text.chars().count();
            out.push_str(&" ".repeat(gap));
            out.push_str(notes);
        }
        out.push('\n');
    }
    out
}

/// The lines of one plan, each with its estimate and its actual numbers.
fn annotated(
    plan: &Plan,
    indent: usize,
    id: usize,
    estimator: Option<&Estimator>,
    actuals: Option<&Actuals>,
) -> Vec<(String, String)> {
    let mut texts = Vec::new();
    plan.lines(indent, 0, &mut texts);
    let mut steps = Vec::new();
    if let Some(estimator) = estimator.filter(|e| e.can_price()) {
        estimator.walk(plan, &mut steps);
    }
    let note = |i: usize| {
        let estimate = steps
            .get(i)
            .map(|e| format!("(rows {:.0}, cost {:.0})", e.rows, e.cost));
        let actual = actuals.map(|all| match all.get(&(id, i)) {
            None => "(never run)".to_string(),
            Some(a) => {
                let ms = a.time.as_secs_f64() * 1000.0;
                let runs = match a.runs {
                    1 => String::new(),
                    n => format!(", {n} runs"),
                };
                format!("(actual rows {}, {ms:.2} ms{runs})", a.rows)
            }
        });
        let notes: Vec<String> = estimate.into_iter().chain(actual).collect();
        notes.join(" ")
    };
    let notes: Vec<String> = (0..texts.len()).map(note).collect();
    texts.into_iter().zip(notes).collect()
}

impl fmt::Display for Plan {
    /// EXPLAIN's text without estimates.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&describe(self, None, None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binder::{bind, BoundStatement};
    use rustdb_catalog::{Column, DataType, TableSchema};

    fn plan(sql: &str) -> Plan {
        let schemas = vec![TableSchema {
            id: 1,
            name: "users".into(),
            columns: vec![
                Column::new("id", DataType::Integer).primary_key(),
                Column::new("name", DataType::Text),
                Column::new("age", DataType::Integer),
                Column::new("city", DataType::Text),
            ],
        }];
        let schemas = {
            let mut s = schemas;
            s.push(TableSchema {
                id: 2,
                name: "cities".into(),
                columns: vec![
                    Column::new("name", DataType::Text).primary_key(),
                    Column::new("country", DataType::Text),
                ],
            });
            s
        };
        let statement = &rustdb_sql::parse(sql).unwrap()[0];
        match bind(statement, &schemas).unwrap() {
            BoundStatement::Select(s) => plan_select(&s),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn every_step_in_order() {
        assert_eq!(
            plan("SELECT name, id * 2 FROM users WHERE age > 18 ORDER BY age DESC, id LIMIT 3")
                .to_string(),
            "Project #1, (#0 * 2)\n\
             \x20 TopN 3 by #2 DESC, #0\n\
             \x20   Filter (#2 > 18)\n\
             \x20     Scan users\n"
        );
    }

    #[test]
    fn unneeded_steps_are_left_out() {
        assert_eq!(
            plan("SELECT * FROM users").to_string(),
            "Project #0, #1, #2, #3\n  Scan users\n"
        );
        assert_eq!(
            plan("SELECT id FROM users LIMIT 0").to_string(),
            "Project #0\n  Limit 0\n    Scan users\n"
        );
        assert_eq!(
            plan("SELECT id FROM users WHERE NOT (name IS NULL) ORDER BY name").to_string(),
            "Project #0\n  Sort #1\n    Filter (NOT (#1 IS NULL))\n      Scan users\n"
        );
        assert_eq!(
            rows("users", None, &TableFacts::default(), &Optimizer::Auto),
            Plan::Scan {
                table: "users".into()
            }
        );
    }

    #[test]
    fn grouped_select() {
        assert_eq!(
            plan(
                "SELECT city, COUNT(*) AS n, SUM(age) FROM users WHERE age > 18 \
                 GROUP BY city HAVING count(*) > 1 ORDER BY n DESC LIMIT 2"
            )
            .to_string(),
            "Project #0, #1, #2\n\
             \x20 TopN 2 by #1 DESC\n\
             \x20   Filter (#1 > 1)\n\
             \x20     Aggregate group #3; COUNT(*), SUM(#2)\n\
             \x20       Filter (#2 > 18)\n\
             \x20         Scan users\n"
        );
        assert_eq!(
            plan("SELECT MIN(age), MAX(age) FROM users").to_string(),
            "Project #0, #1\n  Aggregate MIN(#2), MAX(#2)\n    Scan users\n"
        );
        assert_eq!(
            plan("SELECT city, name FROM users GROUP BY city, name").to_string(),
            "Project #0, #1\n  Aggregate group #3, #1\n    Scan users\n"
        );
    }

    #[test]
    fn joins_are_left_deep_in_the_order_written() {
        // users is #0-#3, cities #4-#5. WHERE stays above the join, and its condition
        // on one table is also tested while that table is read.
        assert_eq!(
            plan(
                "SELECT u.name, c.country FROM users u JOIN cities c ON c.name = u.city \
                 WHERE u.age > 18"
            )
            .to_string(),
            "Project #1, #5\n\
             \x20 Filter (#2 > 18)\n\
             \x20   HashJoin INNER keys #3 = #4 on (#4 = #3)\n\
             \x20     Filter (#2 > 18)\n\
             \x20       Scan users\n\
             \x20     Scan cities\n"
        );
        // Three tables: the second join's left input is the first join.
        assert_eq!(
            plan(
                "SELECT a.id, b.id FROM users a LEFT JOIN cities c ON c.name = a.city \
                 CROSS JOIN users b ORDER BY b.id LIMIT 1"
            )
            .to_string(),
            "Project #0, #6\n\
             \x20 TopN 1 by #6\n\
             \x20   NestedLoopJoin CROSS\n\
             \x20     HashJoin LEFT keys #3 = #4 on (#4 = #3)\n\
             \x20       Scan users\n\
             \x20       Scan cities\n\
             \x20     Scan users\n"
        );
        // Grouping over a join.
        assert_eq!(
            plan(
                "SELECT c.country, COUNT(u.id) FROM cities c LEFT JOIN users u \
                 ON u.city = c.name GROUP BY c.country"
            )
            .to_string(),
            "Project #0, #1\n\
             \x20 Aggregate group #1; COUNT(#2)\n\
             \x20   HashJoin LEFT keys #0 = #5 on (#5 = #0)\n\
             \x20     Scan cities\n\
             \x20     Scan users\n"
        );
    }

    #[test]
    fn subquery_plans_follow_the_main_plan() {
        // users is #0-#3 (id, name, age, city), cities #0-#1 (name, country).
        assert_eq!(
            plan(
                "SELECT name FROM users u \
                 WHERE NOT EXISTS (SELECT 1 FROM cities c WHERE c.name = u.city)"
            )
            .to_string(),
            "Project #1\n\
             \x20 Filter (NOT (EXISTS $1))\n\
             \x20   Scan users\n\
             $1 (correlated: runs per row)\n\
             \x20 Project 1\n\
             \x20   Filter (#0 = outer #3)\n\
             \x20     Scan cities\n"
        );
        // Nested, numbered outermost first; an IN list stays in the expression.
        assert_eq!(
            plan(
                "SELECT id FROM users WHERE age > (SELECT MAX(age) FROM users \
                 WHERE city IN (SELECT name FROM cities WHERE country IN ('no', 'pe')))"
            )
            .to_string(),
            "Project #0\n\
             \x20 Filter (#2 > $1)\n\
             \x20   Scan users\n\
             $1 (runs once)\n\
             \x20 Project #0\n\
             \x20   Aggregate MAX(#2)\n\
             \x20     Filter (#3 IN $2)\n\
             \x20       Scan users\n\
             $2 (runs once)\n\
             \x20 Project #0\n\
             \x20   Filter (#1 IN ('no', 'pe'))\n\
             \x20     Scan cities\n"
        );
        // A select-list subquery sorted on through its alias is listed once.
        let text = plan(
            "SELECT id, (SELECT COUNT(*) FROM cities c WHERE c.name = u.city) AS n \
             FROM users u ORDER BY n",
        )
        .to_string();
        assert_eq!(text.matches("$1 (").count(), 1, "{text}");
        assert!(text.starts_with("Project #0, $1\n  Sort $1\n"), "{text}");
    }

    /// The join step of a plan for `SELECT * FROM users u JOIN cities c ON <on>`.
    fn join_step(on: &str) -> String {
        let text = plan(&format!("SELECT * FROM users u JOIN cities c ON {on}")).to_string();
        text.lines().nth(1).unwrap().trim().to_string()
    }

    #[test]
    fn hash_join_needs_a_column_equality_between_the_sides() {
        // users is #0-#3, cities #4-#5. Either way round; more keys, joined by AND,
        // at any depth; other conditions stay in ON.
        assert_eq!(
            join_step("u.city = c.name"),
            "HashJoin INNER keys #3 = #4 on (#3 = #4)"
        );
        assert_eq!(
            join_step("c.name = u.city AND u.age > 1 AND c.country = u.name"),
            "HashJoin INNER keys #3 = #4, #1 = #5 on \
             (((#4 = #3) AND (#2 > 1)) AND (#5 = #1))"
        );
        assert_eq!(
            join_step("u.age > 1 AND (c.name = u.city AND TRUE)"),
            "HashJoin INNER keys #3 = #4 on ((#2 > 1) AND ((#4 = #3) AND TRUE))"
        );
        // Otherwise nested loops: no equality, one side not a bare column, both
        // columns of one side, or the equality under OR or NOT.
        for on in [
            "u.city <> c.name",
            "u.id + 0 = u.age",
            "u.city = u.name",
            "c.name = c.country",
            "c.name = 'oslo'",
            "u.city = c.name OR u.age > 1",
            "NOT (u.city <> c.name)",
            "(u.city = c.name) = TRUE",
        ] {
            assert!(
                join_step(on).starts_with("NestedLoopJoin INNER"),
                "{on}: {}",
                join_step(on)
            );
        }
        // The second join's left side is both earlier tables.
        let text = plan(
            "SELECT * FROM users a JOIN cities c ON c.name = a.city \
             LEFT JOIN users b ON b.city = c.name AND b.id = a.id",
        )
        .to_string();
        assert!(
            text.contains("HashJoin LEFT keys #4 = #9, #0 = #6 on"),
            "{text}"
        );
    }
}
