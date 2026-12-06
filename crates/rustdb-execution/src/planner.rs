//! Planner: bound statement → plan (design note §8).
//!
//! The plan is fixed, not cost-based (that is Phase 8), and uses no index (Phase 5):
//!
//! ```text
//! SELECT:          Project ← Limit ← Sort ← Filter ← Scan
//! grouped SELECT:  Project ← Limit ← Sort ← Filter(HAVING) ← Aggregate ← Filter ← Scan
//! UPDATE, DELETE:                            Filter ← Scan   (collect, then change)
//! ```
//!
//! Steps a statement does not need are left out: no WHERE, no Filter. Project comes
//! last, so ORDER BY can sort on a column that is not selected. In a grouped SELECT,
//! everything above Aggregate reads group rows (design note §6).

use std::fmt;

use crate::binder::{Aggregate, BoundSelect, SortKey};
use crate::expr::BoundExpr;

/// One step of a plan, and the steps below it that feed it rows.
#[derive(Debug, Clone, PartialEq)]
pub enum Plan {
    /// Every row of a table, in storage order.
    Scan { table: String },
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

/// The plan for a SELECT.
pub fn plan_select(select: &BoundSelect) -> Plan {
    let mut plan = rows(&select.from.table, select.filter.as_ref());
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

/// The rows of `table` that match `filter` (all rows without one). UPDATE and DELETE
/// use this to collect the rows they change.
pub fn rows(table: &str, filter: Option<&BoundExpr>) -> Plan {
    let scan = Plan::Scan {
        table: table.to_string(),
    };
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

impl fmt::Display for Plan {
    /// One step per line, each indented under the step it feeds. Columns print as
    /// `#position`. Phase 8 builds EXPLAIN on this.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write(f, 0)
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
            rows("users", None),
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
}
