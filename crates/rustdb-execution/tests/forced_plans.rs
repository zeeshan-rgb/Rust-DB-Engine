//! Phase 8: whatever plan the optimizer picks, the rows are the same.
//!
//! Random SELECTs over up to five tables run with the plans of Phase 7 (`Off`, which
//! the earlier model tests cover), with the chosen plan, and with plans drawn at random
//! from everything the planner could ever choose. Tables have few rows and few values,
//! with NULLs, so that every kind of match, miss and padding comes up often.

use std::cmp::Ordering;
use std::path::Path;

use rustdb_catalog::{Database, Value};
use rustdb_common::Error;
use rustdb_execution::{
    bind, execute, execute_with, plan_select_with, BoundStatement, Limits, Optimizer,
    StatementResult,
};

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % n
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    fn of<'a>(&mut self, all: &[&'a str]) -> &'a str {
        all[self.below(all.len())]
    }
}

fn open(file: &Path) -> Database {
    for f in [file.to_path_buf(), format!("{}-wal", file.display()).into()] {
        let _ = std::fs::remove_file(f);
    }
    Database::create(file).unwrap()
}

fn exec(db: &mut Database, sql: &str) -> StatementResult {
    let statement = rustdb_sql::parse(sql).unwrap().pop().unwrap();
    let bound = bind(&statement, db).unwrap_or_else(|e| panic!("{sql}: {e}"));
    execute(&bound, db).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

const TABLES: usize = 5;

/// Tables t0 to t4 (id, a, b, c), each with other indexes.
fn fill(db: &mut Database, rng: &mut Rng) {
    for t in 0..TABLES {
        exec(
            db,
            &format!("CREATE TABLE t{t} (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c TEXT)"),
        );
        let indexes: &[&str] = match t {
            0 => &["(a)", "(b, a)"],
            1 => &["(a, b)", "(c)"],
            2 => &["(b, id)"],
            3 => &["(c, a)", "(a)", "(b)"],
            _ => &[],
        };
        for (i, columns) in indexes.iter().enumerate() {
            exec(db, &format!("CREATE INDEX t{t}_{i} ON t{t} {columns}"));
        }
        change(db, rng, t, 4 + t);
    }
}

fn change(db: &mut Database, rng: &mut Rng, t: usize, rows: usize) {
    exec(db, &format!("DELETE FROM t{t}"));
    for id in 0..rows {
        let a = rng.of(&["NULL", "0", "1", "2", "3", "4"]);
        let b = rng.of(&["NULL", "0", "1", "2"]);
        let c = rng.of(&["NULL", "''", "'x'", "'y'", "'xy'"]);
        exec(
            db,
            &format!("INSERT INTO t{t} VALUES ({id}, {a}, {b}, {c})"),
        );
    }
}

/// A condition on the tables before `n` of the FROM (called j0, j1, ...).
fn condition(rng: &mut Rng, n: usize, last: Option<usize>) -> String {
    let any = rng.below(n);
    let t = last.filter(|_| rng.chance(70)).unwrap_or(any);
    let other = rng.below(n);
    let ints = ["id", "a", "b"];
    let (x, y) = (rng.of(&ints), rng.of(&ints));
    let k = rng.below(5);
    match rng.below(14) {
        0..=4 => format!("j{other}.{x} = j{t}.{y}"),
        5 => format!("j{t}.c = j{other}.c"),
        6 => format!("j{t}.{x} = {k}"),
        7 => format!("j{t}.{x} {} {k}", rng.of(&["<", "<=", ">", ">=", "<>"])),
        8 => format!("j{t}.{x} IN ({k}, {}, NULL, {k})", rng.below(5)),
        9 => format!("j{t}.{x} IS {}NULL", rng.of(&["", "NOT "])),
        10 => format!("(j{t}.{x} = {k} OR j{other}.{y} IS NULL)"),
        11 => format!("j{t}.{x} + 1 = j{other}.{y}"),
        // Fails for a 0, unless a condition before it keeps the 0 away.
        12 => format!(
            "{}4 / j{t}.{x} = j{other}.{y}",
            if rng.chance(80) {
                format!("j{t}.{x} > 0 AND ")
            } else {
                String::new()
            }
        ),
        _ => format!("{k} <= j{t}.{x} AND j{t}.{x} <= {}", k + 1),
    }
}

fn conditions(rng: &mut Rng, n: usize, last: Option<usize>, most: usize) -> String {
    let count = 1 + rng.below(most);
    let all: Vec<String> = (0..count).map(|_| condition(rng, n, last)).collect();
    all.join(" AND ")
}

struct Query {
    sql: String,
    /// The ORDER BY keys, as places in the select list, and whether each is DESC.
    order: Vec<(usize, bool)>,
    limit: Option<usize>,
}

fn query(rng: &mut Rng) -> Query {
    let n = [1, 2, 2, 3, 3, 4, 5][rng.below(7)];
    let mut from = format!("t{} j0", rng.below(TABLES));
    // The same condition in two places must be tested in both.
    let mut used: Vec<String> = Vec::new();
    let mut padded = Vec::new();
    for j in 1..n {
        let t = rng.below(TABLES);
        let kind = rng.of(&["JOIN", "JOIN", "LEFT JOIN", "CROSS JOIN"]);
        from += &format!(" {kind} t{t} j{j}");
        if kind == "LEFT JOIN" {
            padded.push(j);
        }
        if kind != "CROSS JOIN" {
            let on = if !used.is_empty() && rng.chance(25) {
                used[rng.below(used.len())].clone()
            } else {
                conditions(rng, j + 1, Some(j), 3)
            };
            from += &format!(" ON {on}");
            used.push(on);
        }
    }
    let mut columns = Vec::new();
    for j in 0..n {
        columns.extend(["id", "a", "b", "c"].map(|c| format!("j{j}.{c}")));
    }
    let mut sql = format!("SELECT {} FROM {from}", columns.join(", "));
    if rng.chance(60) {
        let filter = if !padded.is_empty() && rng.chance(30) {
            // TRUE for the padded rows: it must not reach the table before the join.
            let j = padded[rng.below(padded.len())];
            format!("j{j}.{} IS NULL", rng.of(&["id", "a", "b", "c"]))
        } else if !used.is_empty() && rng.chance(20) {
            used[rng.below(used.len())].clone()
        } else {
            conditions(rng, n, None, 3)
        };
        sql += &format!(" WHERE {filter}");
        if rng.chance(20) {
            let t = rng.below(TABLES);
            let j = rng.below(n);
            sql += &format!(
                " AND {}EXISTS (SELECT 1 FROM t{t} s JOIN t0 r ON r.a = s.b WHERE s.a = j{j}.a)",
                rng.of(&["", "NOT "])
            );
        }
    }
    let mut order = Vec::new();
    if rng.chance(60) {
        let j = rng.below(n);
        // Half the time all keys go the same way, as an index can give them.
        let same = rng.chance(50).then(|| rng.chance(50));
        for _ in 0..1 + rng.below(3) {
            let descending = same.unwrap_or_else(|| rng.chance(50));
            let table = if rng.chance(80) { j } else { rng.below(n) };
            order.push((table * 4 + rng.below(4), descending));
        }
        let keys: Vec<String> = order
            .iter()
            .map(|&(c, d)| format!("{}{}", columns[c], if d { " DESC" } else { "" }))
            .collect();
        sql += &format!(" ORDER BY {}", keys.join(", "));
    }
    let limit = rng.chance(40).then(|| rng.below(9));
    if let Some(limit) = limit {
        sql += &format!(" LIMIT {limit}");
    }
    Query { sql, order, limit }
}

type Rows = Vec<Vec<Value>>;

fn by(order: &[(usize, bool)], a: &[Value], b: &[Value]) -> Ordering {
    for &(c, descending) in order {
        // NULL first in ASC, last in DESC.
        let found = match (&a[c], &b[c]) {
            (Value::Integer(x), Value::Integer(y)) => x.cmp(y),
            (Value::Text(x), Value::Text(y)) => x.as_bytes().cmp(y.as_bytes()),
            (x, y) => y.is_null().cmp(&x.is_null()),
        };
        let found = if descending { found.reverse() } else { found };
        if found != Ordering::Equal {
            return found;
        }
    }
    Ordering::Equal
}

fn sorted(rows: Rows) -> Vec<String> {
    let mut out: Vec<String> = rows.into_iter().map(|r| format!("{r:?}")).collect();
    out.sort();
    out
}

/// The rows, or `None` if a value cannot be worked out (division by zero).
fn rows_with(db: &mut Database, sql: &str, optimizer: &Optimizer) -> Option<Rows> {
    let statement = rustdb_sql::parse(sql).unwrap().pop().unwrap();
    let bound = bind(&statement, db).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let limits = Limits {
        optimizer: optimizer.clone(),
        ..Limits::default()
    };
    match execute_with(&bound, db, &limits) {
        Ok(StatementResult::Rows { rows, .. }) => Some(rows),
        Err(Error::InvalidInput(_)) => None,
        other => panic!("{sql}: {other:?}"),
    }
}

fn plan_with(db: &mut Database, sql: &str, optimizer: &Optimizer) -> String {
    let statement = rustdb_sql::parse(sql).unwrap().pop().unwrap();
    match bind(&statement, db).unwrap() {
        BoundStatement::Select(select) => plan_select_with(&select, optimizer).to_string(),
        _ => unreachable!(),
    }
}

/// `got` must be rows of `all`, as many as LIMIT allows, and in ORDER BY's order the
/// first ones. Which of several tied rows come first is not fixed.
fn check(query: &Query, all: &Rows, got: Rows, plan: &str) {
    let sql = &query.sql;
    let expected = query.limit.map_or(all.len(), |n| n.min(all.len()));
    assert_eq!(got.len(), expected, "{sql}\n{plan}");
    for pair in got.windows(2) {
        let order = by(&query.order, &pair[0], &pair[1]);
        assert_ne!(order, Ordering::Greater, "not in order: {sql}\n{plan}");
    }
    for (a, b) in all.iter().zip(&got) {
        assert_eq!(by(&query.order, a, b), Ordering::Equal, "{sql}\n{plan}");
    }
    if query.limit.is_none() {
        assert_eq!(sorted(got), sorted(all.clone()), "{sql}\n{plan}");
        return;
    }
    let mut left = sorted(all.clone());
    for row in sorted(got) {
        let at = left.iter().position(|r| *r == row);
        left.remove(at.unwrap_or_else(|| panic!("row {row} is too many: {sql}\n{plan}")));
    }
}

fn every_plan_gives_the_same_rows(seed: u64) {
    let name = format!("rustdb-forced-{}-{seed}.rdb", std::process::id());
    let file = std::env::temp_dir().join(name);
    let mut db = open(&file);
    let mut rng = Rng(seed);
    fill(&mut db, &mut rng);
    let steps = [
        "IndexScan",
        "backwards",
        "IndexJoin INNER",
        "IndexJoin LEFT",
        "HashJoin INNER",
        "HashJoin LEFT",
        "NestedLoopJoin INNER",
        "NestedLoopJoin LEFT",
        "NestedLoopJoin CROSS",
        "TopN",
        "Sort",
        " IN (",
    ];
    let mut seen = vec![0; steps.len()];
    let mut nonempty = 0;
    let mut failed = 0;
    for step in 0..700 {
        match step % 100 {
            // Without statistics, with fresh ones, then with ones that no longer fit.
            30 => drop(exec(&mut db, "ANALYZE")),
            65 => {
                for t in 0..TABLES {
                    let rows = if rng.chance(10) { 0 } else { 3 + rng.below(6) };
                    change(&mut db, &mut rng, t, rows);
                }
            }
            _ => {}
        }
        let query = query(&mut rng);
        let whole = match query.limit {
            Some(_) => &query.sql[..query.sql.rfind(" LIMIT").unwrap()],
            None => &query.sql,
        };
        let Some(all) = rows_with(&mut db, whole, &Optimizer::Off) else {
            failed += 1;
            continue;
        };
        nonempty += usize::from(!all.is_empty());
        let auto = std::iter::once((Optimizer::Auto, Optimizer::Auto));
        let random = (0..6).map(|_| {
            let seed = rng.below(1 << 30) as u64;
            (Optimizer::random(seed), Optimizer::random(seed))
        });
        for (show, run) in auto.chain(random.collect::<Vec<_>>()) {
            let plan = plan_with(&mut db, &query.sql, &show);
            for (step, n) in steps.iter().zip(&mut seen) {
                *n += usize::from(plan.contains(step));
            }
            // What works without the optimizer works with every plan.
            let got = rows_with(&mut db, &query.sql, &run);
            let got = got.unwrap_or_else(|| panic!("a new error: {}\n{plan}", query.sql));
            check(&query, &all, got, &plan);
        }
    }
    assert!(seen.iter().all(|&n| n >= 10), "{steps:?} {seen:?}");
    assert!(nonempty > 150, "only {nonempty} queries found rows");
    assert!(failed < 100, "{failed} queries failed");
    db.close().unwrap();
    let _ = std::fs::remove_file(file);
}

#[test]
fn every_plan_gives_the_same_rows_1() {
    every_plan_gives_the_same_rows(1);
}

#[test]
fn every_plan_gives_the_same_rows_2() {
    every_plan_gives_the_same_rows(0xfeed);
}

#[test]
fn every_plan_gives_the_same_rows_3() {
    every_plan_gives_the_same_rows(0x1234_5678);
}
