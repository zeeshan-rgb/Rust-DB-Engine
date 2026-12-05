//! Executor: runs plans and statements against a [`Database`] (design note §9).
//!
//! **Pull-based (decision D3, "Volcano").** Each plan step is an [`Operator`] that,
//! when asked for its next row, asks the step below as often as it needs to. Rows
//! stream one at a time; only Sort holds them all. Limit stops asking once it has
//! enough, so `LIMIT 10` reads only as much of the table as it takes to find ten rows.
//! Every row travels with the row id it came from, which UPDATE and DELETE need.
//!
//! **Check first, then write (decision D1).** INSERT, UPDATE and DELETE work out every
//! new row and check it (types, NOT NULL, primary keys, also against each other)
//! before changing anything. A statement refused by those checks changes nothing.
//! Only a failure while writing (a disk error) can leave a statement half done, until
//! transactions arrive in Phase 7.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use rustdb_catalog::{Database, Row, RowId, TableScan, TableSchema, Value};
use rustdb_common::{Error, Result};

use crate::binder::{BoundStatement, SortKey};
use crate::expr::{compare, BoundExpr};
use crate::planner::{plan_select, rows, Plan};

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
    /// CREATE TABLE, DROP TABLE, CREATE DATABASE.
    Done { message: String },
}

/// A row and the id of the stored row it came from.
pub type Tuple = (RowId, Row);

/// One running plan step.
pub trait Operator {
    /// The next row, or `None` when there are no more.
    fn next(&mut self, db: &mut Database) -> Result<Option<Tuple>>;
}

/// Builds the operators for `plan`. Nothing is read until the first `next`.
pub fn start(plan: &Plan, db: &Database) -> Result<Box<dyn Operator>> {
    Ok(match plan {
        Plan::Scan { table } => Box::new(Scan(db.scan(table)?)),
        Plan::Filter { input, predicate } => Box::new(Filter {
            input: start(input, db)?,
            predicate: predicate.clone(),
        }),
        Plan::Sort { input, keys } => Box::new(Sort {
            input: start(input, db)?,
            keys: keys.clone(),
            sorted: None,
        }),
        Plan::Limit { input, limit } => Box::new(Limit {
            input: start(input, db)?,
            left: *limit,
        }),
        Plan::Project { input, columns } => Box::new(Project {
            input: start(input, db)?,
            columns: columns.clone(),
        }),
    })
}

struct Scan(TableScan);

impl Operator for Scan {
    fn next(&mut self, db: &mut Database) -> Result<Option<Tuple>> {
        self.0.next(db)
    }
}

struct Filter {
    input: Box<dyn Operator>,
    predicate: BoundExpr,
}

impl Operator for Filter {
    fn next(&mut self, db: &mut Database) -> Result<Option<Tuple>> {
        while let Some((rid, row)) = self.input.next(db)? {
            // Only TRUE keeps the row; FALSE and NULL do not.
            if self.predicate.eval(&row)? == Value::Boolean(true) {
                return Ok(Some((rid, row)));
            }
        }
        Ok(None)
    }
}

struct Sort {
    input: Box<dyn Operator>,
    keys: Vec<SortKey>,
    /// Filled on the first `next`: every input row, sorted.
    sorted: Option<std::vec::IntoIter<Tuple>>,
}

impl Operator for Sort {
    fn next(&mut self, db: &mut Database) -> Result<Option<Tuple>> {
        if self.sorted.is_none() {
            // Each row's key values are computed once (a key can be an expression,
            // through an alias), then the rows are sorted on them.
            let mut all = Vec::new();
            while let Some(tuple) = self.input.next(db)? {
                let key = self
                    .keys
                    .iter()
                    .map(|k| k.expr.eval(&tuple.1))
                    .collect::<Result<Vec<Value>>>()?;
                all.push((key, tuple));
            }
            // `sort_by` is stable: rows with equal keys keep their scan order.
            all.sort_by(|(a, _), (b, _)| sort_order(&self.keys, a, b));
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
    fn next(&mut self, db: &mut Database) -> Result<Option<Tuple>> {
        if self.left == 0 {
            return Ok(None); // Enough: the input is not asked again.
        }
        let next = self.input.next(db)?;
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
    fn next(&mut self, db: &mut Database) -> Result<Option<Tuple>> {
        let Some((rid, row)) = self.input.next(db)? else {
            return Ok(None);
        };
        let out = self
            .columns
            .iter()
            .map(|c| c.eval(&row))
            .collect::<Result<Row>>()?;
        Ok(Some((rid, out)))
    }
}

/// Runs a plan to the end and returns every row.
pub fn collect(plan: &Plan, db: &mut Database) -> Result<Vec<Tuple>> {
    let mut op = start(plan, db)?;
    let mut out = Vec::new();
    while let Some(tuple) = op.next(db)? {
        out.push(tuple);
    }
    Ok(out)
}

/// Runs a bound statement. CREATE DATABASE is not handled here: it makes a new file,
/// which is the session's job.
pub fn execute(statement: &BoundStatement, db: &mut Database) -> Result<StatementResult> {
    match statement {
        BoundStatement::CreateDatabase { .. } => Err(Error::InvalidInput(
            "CREATE DATABASE is run by the session, not the executor".into(),
        )),
        BoundStatement::CreateTable { name, columns } => {
            db.create_table(name, columns.clone())?;
            Ok(StatementResult::Done {
                message: format!("created table {}", name.to_ascii_lowercase()),
            })
        }
        BoundStatement::DropTable { name } => {
            db.drop_table(name)?;
            Ok(StatementResult::Done {
                message: format!("dropped table {name}"),
            })
        }
        BoundStatement::Select(select) => {
            if select.grouping.is_some() {
                return Err(Error::NotImplemented(
                    "running GROUP BY and aggregates (Phase 4b part 1, step 3)",
                ));
            }
            let plan = plan_select(select);
            let rows = collect(&plan, db)?
                .into_iter()
                .map(|(_, row)| row)
                .collect();
            Ok(StatementResult::Rows {
                columns: select.columns.iter().map(|c| c.name.clone()).collect(),
                rows,
            })
        }
        BoundStatement::Insert { table, rows } => insert(db, table, rows),
        BoundStatement::Update {
            table,
            assignments,
            filter,
        } => update(db, table, assignments, filter.as_ref()),
        BoundStatement::Delete { table, filter } => {
            // Collect first, then delete: never change a table while scanning it.
            let doomed = collect(&rows(table, filter.as_ref()), db)?;
            for (rid, _) in &doomed {
                db.delete(table, *rid)?;
            }
            Ok(StatementResult::Affected {
                count: doomed.len() as u64,
            })
        }
    }
}

/// A primary key value as a map key. Values in one column have one type, and
/// `Display` (`5`, `'it''s'`, `TRUE`) keeps distinct values distinct.
fn key_of(value: &Value) -> String {
    value.to_string()
}

/// Every primary key in the table, and the row that has it.
fn existing_keys(db: &mut Database, table: &str, pk: usize) -> Result<HashMap<String, RowId>> {
    let mut keys = HashMap::new();
    for (rid, row) in collect(&rows(table, None), db)? {
        keys.insert(key_of(&row[pk]), rid);
    }
    Ok(keys)
}

fn duplicate(schema: &TableSchema, pk: usize, value: &Value, why: String) -> Error {
    Error::Constraint(format!(
        "duplicate PRIMARY KEY {}.{} = {value}: {why}",
        schema.name, schema.columns[pk].name
    ))
}

fn insert(db: &mut Database, table: &str, rows: &[Vec<BoundExpr>]) -> Result<StatementResult> {
    let schema = db.table(table)?.clone();
    // 1. Work out and check every row.
    let mut new_rows = Vec::with_capacity(rows.len());
    for exprs in rows {
        let row = exprs.iter().map(|e| e.eval(&[])).collect::<Result<Row>>()?;
        schema.check_row(&row)?;
        new_rows.push(row);
    }
    // 2. Keys must be new, and not repeated within the statement.
    if let Some(pk) = schema.primary_key() {
        let keys = existing_keys(db, table, pk)?;
        let mut mine = HashMap::new();
        for row in &new_rows {
            let key = key_of(&row[pk]);
            if keys.contains_key(&key) {
                return Err(duplicate(
                    &schema,
                    pk,
                    &row[pk],
                    "another row already has it".into(),
                ));
            }
            if mine.insert(key, ()).is_some() {
                return Err(duplicate(
                    &schema,
                    pk,
                    &row[pk],
                    "the INSERT gives it twice".into(),
                ));
            }
        }
    }
    // 3. Write.
    for row in new_rows {
        db.insert(table, row)?;
    }
    Ok(StatementResult::Affected {
        count: rows.len() as u64,
    })
}

fn update(
    db: &mut Database,
    table: &str,
    assignments: &[(usize, BoundExpr)],
    filter: Option<&BoundExpr>,
) -> Result<StatementResult> {
    let schema = db.table(table)?.clone();
    // 1. Collect the rows to change, before changing any: an updated row can move,
    //    and a scan still running could meet it again (the "Halloween problem").
    let matched = collect(&rows(table, filter), db)?;
    // 2. Work out and check every new row. SET expressions read the old row.
    let mut changes = Vec::with_capacity(matched.len());
    for (rid, old) in &matched {
        let mut new = old.clone();
        for (i, expr) in assignments {
            new[*i] = expr.eval(old)?;
        }
        schema.check_row(&new)?;
        changes.push((*rid, old, new));
    }
    // 3. Primary keys, if the UPDATE sets the key column.
    if let Some(pk) = schema
        .primary_key()
        .filter(|pk| assignments.iter().any(|(i, _)| i == pk))
    {
        let owners = existing_keys(db, table, pk)?;
        let changing: HashSet<RowId> = changes.iter().map(|(rid, _, _)| *rid).collect();
        let mut given = HashMap::new();
        for (rid, _, new) in &changes {
            let key = key_of(&new[pk]);
            if given.insert(key.clone(), ()).is_some() {
                return Err(duplicate(
                    &schema,
                    pk,
                    &new[pk],
                    "the UPDATE gives it to two rows".into(),
                ));
            }
            match owners.get(&key) {
                Some(owner) if owner == rid => {} // Unchanged key.
                Some(owner) if changing.contains(owner) => {
                    // Row `owner` gives this key up in the same statement. Writing one
                    // row at a time would clash half way (for example
                    // `SET id = id + 1`), so refuse before writing anything.
                    return Err(duplicate(
                        &schema,
                        pk,
                        &new[pk],
                        "another row this UPDATE changes has it now; moving a key \
                         between rows in one statement needs transactions (Phase 7)"
                            .into(),
                    ));
                }
                Some(_) => {
                    return Err(duplicate(
                        &schema,
                        pk,
                        &new[pk],
                        "another row already has it".into(),
                    ));
                }
                None => {}
            }
        }
    }
    // 4. Write.
    for (rid, _, new) in changes.iter() {
        db.update(table, *rid, new.clone())?.ok_or_else(|| {
            Error::InvalidInput(format!("row {rid} disappeared during the UPDATE"))
        })?;
    }
    Ok(StatementResult::Affected {
        count: changes.len() as u64,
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
        fn next(&mut self, db: &mut Database) -> Result<Option<Tuple>> {
            self.asked.set(self.asked.get() + 1);
            self.inner.next(db)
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
            let scan = start(&rows("t", None), &db).unwrap();
            let mut op = Limit {
                input: Box::new(Counting {
                    inner: scan,
                    asked: asked.clone(),
                }),
                left: limit,
            };
            let mut got = 0;
            while op.next(&mut db).unwrap().is_some() {
                got += 1;
            }
            assert_eq!(got, want_rows, "limit {limit}");
            assert_eq!(asked.get(), want_asked, "limit {limit}");
        }
        db.close().unwrap();
        let _ = std::fs::remove_file(&path);
    }
}
