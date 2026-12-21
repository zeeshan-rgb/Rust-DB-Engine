//! Planner: bound statement → plan (design note §8).
//!
//! The plan follows fixed rules, not costs (that is Phase 8):
//!
//! ```text
//! SELECT:          Project ← Limit ← Sort ← Filter ← Scan
//! grouped SELECT:  Project ← Limit ← Sort ← Filter(HAVING) ← Aggregate ← Filter ← Scan
//! UPDATE, DELETE:                            Filter ← Scan   (collect, then change)
//! ```
//!
//! **Indexes (Phase 5 design note §9).** With one table in FROM, `Scan` becomes an
//! `IndexScan` when WHERE has, joined by AND, conditions `column op value` that fit an
//! index: equalities on its first columns, then perhaps a range on the next one. The
//! value may be anything that does not depend on the table's row. The Filter stays
//! above it with the whole WHERE, so the index only decides which rows are read.
//! Rows then come in index order; without ORDER BY, SQL promises no order.
//!
//! With joins (Phase 4b part 2), `Scan` above stands for a left-deep chain, one join
//! step per joined table, in the order written:
//!
//! ```text
//! NestedLoopJoin ← (NestedLoopJoin ← ... ← Scan first) , Scan joined
//! ```
//!
//! A join step is a HashJoin instead when its ON has, joined by AND, at least one
//! equality between a column of the left side and a column of the joined table
//! (decision D6). Both give the same rows in the same order.
//!
//! Join order is never changed and WHERE stays above the joins: choosing otherwise is
//! the cost-based optimizer's job (Phase 8).
//!
//! Steps a statement does not need are left out: no WHERE, no Filter. Project comes
//! last, so ORDER BY can sort on a column that is not selected. In a grouped SELECT,
//! everything above Aggregate reads group rows (design note §6).
//!
//! A subquery (Phase 4b part 3) is planned the same way, as a SELECT of its own, when
//! it first runs. In a printed plan it shows as `$1`, and its plan follows the main
//! plan.

use std::cmp::Reverse;
use std::fmt;

use rustdb_catalog::IndexInfo;

use crate::binder::{Aggregate, BoundFrom, BoundSelect, JoinKind, SortKey};
use crate::expr::{BoundExpr, BoundSubquery, SubqueryKind};
use rustdb_sql::BinaryOp;

/// One step of a plan, and the steps below it that feed it rows.
#[derive(Debug, Clone, PartialEq)]
pub enum Plan {
    /// Every row of a table, in storage order.
    Scan { table: String },
    /// The rows of a table that an index finds, in index order.
    IndexScan { table: String, range: IndexRange },
    /// Joins the rows of `left` with those of `table`: for each left row, every row
    /// of `table` for which `on` is TRUE (CROSS: every row), as one row side by side.
    /// LEFT keeps a left row that nothing matches once, with NULLs for `table`. The
    /// table's rows are read once, into memory, before the first left row.
    NestedLoopJoin {
        left: Box<Plan>,
        table: String,
        kind: JoinKind,
        on: Option<BoundExpr>,
    },
    /// The same rows as NestedLoopJoin, in the same order, for an ON that has
    /// equalities `left column = table column` joined by AND. The table's rows are
    /// read once into a hash map keyed by their `right_keys` values (rows with a NULL
    /// key are left out: they can never match). For each left row, only the rows under
    /// its `left_keys` values are tested against the whole of `on`.
    HashJoin {
        left: Box<Plan>,
        table: String,
        kind: JoinKind,
        on: BoundExpr,
        /// The equalities, as pairs of positions in the joined row: a column of the
        /// left side, then one of the table.
        keys: Vec<(usize, usize)>,
        /// Where the table's columns start in the joined row (the left row's width).
        offset: usize,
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
    /// At most `limit` rows; stops asking its input after that.
    Limit { input: Box<Plan>, limit: u64 },
    /// Computes the output columns from each row.
    Project {
        input: Box<Plan>,
        columns: Vec<BoundExpr>,
    },
}

/// Which part of an index to read. No value depends on the table's row, so all are
/// worked out once, when the scan starts. A NULL value finds no rows.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexRange {
    pub index: String,
    /// `column = value` for the index's first columns, in index order.
    pub equal: Vec<(usize, BoundExpr)>,
    /// The index column after those, if it has a range.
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

impl IndexRange {
    fn expressions(&self) -> impl Iterator<Item = &BoundExpr> {
        let limits = self.lower.iter().chain(&self.upper).map(|l| &l.value);
        self.equal.iter().map(|(_, e)| e).chain(limits)
    }
}

impl fmt::Display for IndexRange {
    /// `orders_customer (#1 = 7, #2 >= 100)`
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts: Vec<String> = self
            .equal
            .iter()
            .map(|(c, e)| format!("#{c} = {e}"))
            .collect();
        if let Some(c) = self.next {
            for (limit, op) in [(&self.lower, '>'), (&self.upper, '<')] {
                if let Some(Limit { value, inclusive }) = limit {
                    let eq = if *inclusive { "=" } else { "" };
                    parts.push(format!("#{c} {op}{eq} {value}"));
                }
            }
        }
        write!(f, "{} ({})", self.index, parts.join(", "))
    }
}

/// A condition `column op value` that WHERE needs to be TRUE.
struct Condition<'a> {
    column: usize,
    op: BinaryOp,
    value: &'a BoundExpr,
}

/// The conditions an index can use, from the top-level ANDs of `filter`, in the order
/// written. One under OR or NOT does not have to be TRUE, so it does not count.
fn conditions<'a>(filter: &'a BoundExpr, out: &mut Vec<Condition<'a>>) {
    let BoundExpr::Binary { op, left, right } = filter else {
        return;
    };
    let flipped = match op {
        BinaryOp::And => {
            conditions(left, out);
            conditions(right, out);
            return;
        }
        BinaryOp::Eq => BinaryOp::Eq,
        BinaryOp::Lt => BinaryOp::Gt,
        BinaryOp::LtEq => BinaryOp::GtEq,
        BinaryOp::Gt => BinaryOp::Lt,
        BinaryOp::GtEq => BinaryOp::LtEq,
        _ => return,
    };
    let (column, op, value) = match (left.as_ref(), right.as_ref()) {
        (BoundExpr::Column(c), value) if row_free(value) => (*c, *op, value),
        (value, BoundExpr::Column(c)) if row_free(value) => (*c, flipped, value),
        _ => return,
    };
    out.push(Condition { column, op, value });
}

/// Whether `expr` has the same value for every row of the table: it reads no column
/// of the row, and holds no correlated subquery (which could).
fn row_free(expr: &BoundExpr) -> bool {
    match expr {
        BoundExpr::Literal(_) | BoundExpr::Outer { .. } => true,
        BoundExpr::Column(_) => false,
        BoundExpr::Not(e) | BoundExpr::Neg(e) | BoundExpr::IsNull { expr: e, .. } => row_free(e),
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

/// The index to read for `filter`, if one fits (decision D8). Best is, in this order:
/// a unique index with every column equal (one row at most), the most equal columns,
/// a range on the next column, the smallest name.
fn choose_index(filter: &BoundExpr, indexes: &[IndexInfo]) -> Option<IndexRange> {
    let mut found = Vec::new();
    conditions(filter, &mut found);
    let first = |column: usize, ops: &[BinaryOp]| {
        found
            .iter()
            .find(|c| c.column == column && ops.contains(&c.op))
    };
    let limit = |column: usize, open: BinaryOp, closed: BinaryOp| {
        first(column, &[open, closed]).map(|c| Limit {
            value: c.value.clone(),
            inclusive: c.op == closed,
        })
    };
    indexes
        .iter()
        .filter_map(|index| {
            let equal: Vec<(usize, BoundExpr)> = index
                .columns
                .iter()
                .map_while(|&c| first(c, &[BinaryOp::Eq]).map(|e| (c, e.value.clone())))
                .collect();
            let next = index.columns.get(equal.len()).copied();
            let lower = next.and_then(|c| limit(c, BinaryOp::Gt, BinaryOp::GtEq));
            let upper = next.and_then(|c| limit(c, BinaryOp::Lt, BinaryOp::LtEq));
            let has_range = lower.is_some() || upper.is_some();
            if equal.is_empty() && !has_range {
                return None;
            }
            let one_row = index.unique && equal.len() == index.columns.len();
            let rank = (one_row, equal.len(), has_range, Reverse(&index.name));
            let range = IndexRange {
                index: index.name.clone(),
                equal,
                next: next.filter(|_| has_range),
                lower,
                upper,
            };
            Some((rank, range))
        })
        .max_by(|(a, _), (b, _)| a.cmp(b))
        .map(|(_, range)| range)
}

/// The step that reads one table: an IndexScan if an index fits `filter`, else a Scan.
fn read(table: &str, filter: Option<&BoundExpr>, indexes: &[IndexInfo]) -> Plan {
    let table = table.to_string();
    match filter.and_then(|f| choose_index(f, indexes)) {
        Some(range) => Plan::IndexScan { table, range },
        None => Plan::Scan { table },
    }
}

/// The plan for a SELECT.
pub fn plan_select(select: &BoundSelect) -> Plan {
    let mut plan = if select.from.joins.is_empty() {
        read(
            &select.from.table,
            select.filter.as_ref(),
            &select.from.indexes,
        )
    } else {
        joined(&select.from)
    };
    if let Some(predicate) = &select.filter {
        plan = Plan::Filter {
            input: Box::new(plan),
            predicate: predicate.clone(),
        };
    }
    if let Some(grouping) = &select.grouping {
        plan = Plan::Aggregate {
            input: Box::new(plan),
            keys: grouping.keys.clone(),
            aggregates: grouping.aggregates.clone(),
        };
        if let Some(having) = &grouping.having {
            plan = Plan::Filter {
                input: Box::new(plan),
                predicate: having.clone(),
            };
        }
    }
    if !select.order_by.is_empty() {
        plan = Plan::Sort {
            input: Box::new(plan),
            keys: select.order_by.clone(),
        };
    }
    if let Some(limit) = select.limit {
        plan = Plan::Limit {
            input: Box::new(plan),
            limit,
        };
    }
    Plan::Project {
        input: Box::new(plan),
        columns: select.columns.iter().map(|c| c.expr.clone()).collect(),
    }
}

/// The joined rows of FROM: a scan of the first table, then one join step per joined
/// table, left-deep, in the order written.
fn joined(from: &BoundFrom) -> Plan {
    let mut plan = Plan::Scan {
        table: from.table.clone(),
    };
    for join in &from.joins {
        let left = Box::new(plan);
        let keys = join
            .on
            .as_ref()
            .map(|on| equalities(on, join.offset))
            .unwrap_or_default();
        plan = match (&join.on, keys.is_empty()) {
            (Some(on), false) => Plan::HashJoin {
                left,
                table: join.table.clone(),
                kind: join.kind,
                on: on.clone(),
                keys,
                offset: join.offset,
            },
            _ => Plan::NestedLoopJoin {
                left,
                table: join.table.clone(),
                kind: join.kind,
                on: join.on.clone(),
            },
        };
    }
    plan
}

/// The equalities `left column = table column` (either way round) that `on` has at
/// its top level, joined by AND, as (left column, table column), both positions in
/// the joined row. `offset` is where the table's columns start in the joined row.
///
/// Only conditions that must be TRUE for ON to be TRUE count: one under OR or NOT
/// does not, so `a = b OR ...` falls back to nested loops.
fn equalities(on: &BoundExpr, offset: usize) -> Vec<(usize, usize)> {
    match on {
        BoundExpr::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => {
            let mut keys = equalities(left, offset);
            keys.extend(equalities(right, offset));
            keys
        }
        BoundExpr::Binary {
            op: BinaryOp::Eq,
            left,
            right,
        } => match (left.as_ref(), right.as_ref()) {
            (BoundExpr::Column(a), BoundExpr::Column(b)) if *a < offset && *b >= offset => {
                vec![(*a, *b)]
            }
            (BoundExpr::Column(a), BoundExpr::Column(b)) if *b < offset && *a >= offset => {
                vec![(*b, *a)]
            }
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// The rows of `table` that match `filter` (all rows without one). UPDATE and DELETE
/// use this to collect the rows they change.
pub fn rows(table: &str, filter: Option<&BoundExpr>, indexes: &[IndexInfo]) -> Plan {
    let scan = read(table, filter, indexes);
    match filter {
        None => scan,
        Some(predicate) => Plan::Filter {
            input: Box::new(scan),
            predicate: predicate.clone(),
        },
    }
}

impl Plan {
    fn write(&self, f: &mut fmt::Formatter<'_>, indent: usize) -> fmt::Result {
        write!(f, "{:width$}", "", width = indent * 2)?;
        let input = match self {
            Plan::Scan { table } => return writeln!(f, "Scan {table}"),
            Plan::IndexScan { table, range } => {
                return writeln!(f, "IndexScan {table} using {range}")
            }
            Plan::NestedLoopJoin {
                left,
                table,
                kind,
                on,
            } => {
                // Both inputs, one indent deeper: the left side, then the table.
                write!(f, "NestedLoopJoin {}", kind.as_str())?;
                if let Some(on) = on {
                    write!(f, " {on}")?;
                }
                writeln!(f)?;
                left.write(f, indent + 1)?;
                return writeln!(f, "{:width$}Scan {table}", "", width = (indent + 1) * 2);
            }
            Plan::HashJoin {
                left,
                table,
                kind,
                on,
                keys,
                offset: _,
            } => {
                // The key pairs (left = table), then the whole ON.
                write!(f, "HashJoin {} keys", kind.as_str())?;
                for (i, (l, r)) in keys.iter().enumerate() {
                    let sep = if i == 0 { " " } else { ", " };
                    write!(f, "{sep}#{l} = #{r}")?;
                }
                writeln!(f, " on {on}")?;
                left.write(f, indent + 1)?;
                return writeln!(f, "{:width$}Scan {table}", "", width = (indent + 1) * 2);
            }
            Plan::Filter { input, predicate } => {
                writeln!(f, "Filter {predicate}")?;
                input
            }
            Plan::Aggregate {
                input,
                keys,
                aggregates,
            } => {
                f.write_str("Aggregate")?;
                for (i, key) in keys.iter().enumerate() {
                    let sep = if i == 0 { " group " } else { ", " };
                    write!(f, "{sep}#{key}")?;
                }
                for (i, aggregate) in aggregates.iter().enumerate() {
                    let sep = match (i, keys.is_empty()) {
                        (0, true) => " ",
                        (0, false) => "; ",
                        _ => ", ",
                    };
                    write!(f, "{sep}{aggregate}")?;
                }
                writeln!(f)?;
                input
            }
            Plan::Sort { input, keys } => {
                f.write_str("Sort")?;
                for (i, key) in keys.iter().enumerate() {
                    let sep = if i == 0 { " " } else { ", " };
                    let dir = if key.descending { " DESC" } else { "" };
                    write!(f, "{sep}{}{dir}", key.expr)?;
                }
                writeln!(f)?;
                input
            }
            Plan::Limit { input, limit } => {
                writeln!(f, "Limit {limit}")?;
                input
            }
            Plan::Project { input, columns } => {
                f.write_str("Project")?;
                for (i, column) in columns.iter().enumerate() {
                    let sep = if i == 0 { " " } else { ", " };
                    write!(f, "{sep}{column}")?;
                }
                writeln!(f)?;
                input
            }
        };
        input.write(f, indent + 1)
    }
}

impl Plan {
    /// The expressions of this step and of the steps below it.
    fn expressions(&self) -> Vec<&BoundExpr> {
        let mut out = Vec::new();
        let mut plan = Some(self);
        while let Some(p) = plan {
            plan = match p {
                Plan::Scan { .. } => None,
                Plan::IndexScan { range, .. } => {
                    out.extend(range.expressions());
                    None
                }
                Plan::NestedLoopJoin { left, on, .. } => {
                    out.extend(on.iter());
                    Some(left)
                }
                Plan::HashJoin { left, on, .. } => {
                    out.push(on);
                    Some(left)
                }
                Plan::Filter { input, predicate } => {
                    out.push(predicate);
                    Some(input)
                }
                Plan::Aggregate {
                    input, aggregates, ..
                } => {
                    out.extend(aggregates.iter().filter_map(|a| a.arg.as_ref()));
                    Some(input)
                }
                Plan::Sort { input, keys } => {
                    out.extend(keys.iter().map(|k| &k.expr));
                    Some(input)
                }
                Plan::Limit { input, .. } => Some(input),
                Plan::Project { input, columns } => {
                    out.extend(columns.iter());
                    Some(input)
                }
            };
        }
        out
    }

    /// Every subquery in this plan, and in their plans, each once, by number.
    fn subqueries(&self) -> Vec<(BoundSubquery, Plan)> {
        let mut found: Vec<(BoundSubquery, Plan)> = Vec::new();
        let mut todo: Vec<BoundSubquery> = self
            .expressions()
            .into_iter()
            .flat_map(|e| e.subqueries().into_iter().cloned())
            .collect();
        while let Some(sub) = todo.pop() {
            if found.iter().any(|(s, _)| s.id == sub.id) {
                continue; // An ORDER BY alias repeats its select-list subquery.
            }
            let plan = plan_select(&sub.select);
            todo.extend(
                plan.expressions()
                    .into_iter()
                    .flat_map(|e| e.subqueries().into_iter().cloned()),
            );
            found.push((sub, plan));
        }
        found.sort_by_key(|(s, _)| s.id);
        found
    }
}

impl fmt::Display for Plan {
    /// One step per line, each indented under the step it feeds. Columns print as
    /// `#position`. Then each subquery's plan, under a line saying how often it runs.
    /// EXPLAIN prints this; Phase 8 adds costs.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write(f, 0)?;
        for (sub, plan) in self.subqueries() {
            let runs = if sub.correlated {
                "correlated: runs per row"
            } else {
                "runs once"
            };
            writeln!(f, "${} ({runs})", sub.id)?;
            plan.write(f, 1)?;
        }
        Ok(())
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
             \x20 Limit 3\n\
             \x20   Sort #2 DESC, #0\n\
             \x20     Filter (#2 > 18)\n\
             \x20       Scan users\n"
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
            rows("users", None, &[]),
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
             \x20 Limit 2\n\
             \x20   Sort #1 DESC\n\
             \x20     Filter (#1 > 1)\n\
             \x20       Aggregate group #3; COUNT(*), SUM(#2)\n\
             \x20         Filter (#2 > 18)\n\
             \x20           Scan users\n"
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
        // users is #0-#3, cities #4-#5. WHERE stays above the join.
        assert_eq!(
            plan(
                "SELECT u.name, c.country FROM users u JOIN cities c ON c.name = u.city \
                 WHERE u.age > 18"
            )
            .to_string(),
            "Project #1, #5\n\
             \x20 Filter (#2 > 18)\n\
             \x20   HashJoin INNER keys #3 = #4 on (#4 = #3)\n\
             \x20     Scan users\n\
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
             \x20 Limit 1\n\
             \x20   Sort #6\n\
             \x20     NestedLoopJoin CROSS\n\
             \x20       HashJoin LEFT keys #3 = #4 on (#4 = #3)\n\
             \x20         Scan users\n\
             \x20         Scan cities\n\
             \x20       Scan users\n"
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
