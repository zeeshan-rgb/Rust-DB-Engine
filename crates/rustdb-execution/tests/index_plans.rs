//! Phase 5 step 4: which index a statement uses (design note §9), and that using one
//! never changes an answer.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use rustdb_catalog::{Database, Row};
use rustdb_common::Error;
use rustdb_execution::executor::collect;
use rustdb_execution::planner::rows;
use rustdb_execution::{bind, execute, BoundStatement, Env, Optimizer, Plan, StatementResult};

struct Db {
    db: Option<Database>,
    dir: PathBuf,
}

impl Drop for Db {
    fn drop(&mut self) {
        self.db = None; // Close the file before its folder goes.
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Db {
    fn new(sql: &[&str]) -> Db {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rustdb-plans-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Some(Database::create(dir.join("a.rdb")).unwrap());
        let mut db = Db { db, dir };
        for s in sql {
            db.ok(s);
        }
        db
    }

    fn db(&mut self) -> &mut Database {
        self.db.as_mut().unwrap()
    }

    fn run(&mut self, sql: &str) -> Result<StatementResult, Error> {
        let statement = &rustdb_sql::parse(sql).unwrap()[0];
        let bound = bind(statement, self.db())?;
        execute(&bound, self.db())
    }

    fn ok(&mut self, sql: &str) -> StatementResult {
        self.run(sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
    }

    fn rows(&mut self, sql: &str) -> Vec<Vec<String>> {
        match self.ok(sql) {
            StatementResult::Rows { rows, .. } => rows
                .iter()
                .map(|r| r.iter().map(|v| v.to_string()).collect())
                .collect(),
            other => panic!("{sql}: {other:?}"),
        }
    }

    fn sorted(&mut self, sql: &str) -> Vec<Vec<String>> {
        let mut rows = self.rows(sql);
        rows.sort();
        rows
    }

    /// The step that reads the table, as EXPLAIN shows it.
    fn source(&mut self, sql: &str) -> String {
        match self.ok(&format!("EXPLAIN {sql}")) {
            StatementResult::Explain { plan } => plan
                .lines()
                .map(str::trim)
                .find(|l| l.starts_with("Scan") || l.starts_with("IndexScan"))
                .unwrap()
                .to_string(),
            other => panic!("{sql}: {other:?}"),
        }
    }

    /// The rows the IndexScan for `filter` hands out, before the Filter above it.
    fn index_reads(&mut self, table: &str, filter: &str) -> Vec<Row> {
        let sql = format!("DELETE FROM {table} WHERE {filter}");
        let statement = &rustdb_sql::parse(&sql).unwrap()[0];
        let BoundStatement::Delete {
            table,
            filter: bound,
            facts,
        } = bind(statement, self.db()).unwrap()
        else {
            panic!("{sql}")
        };
        let Plan::Filter { input, .. } = rows(&table, bound.as_ref(), &facts, &Optimizer::Auto)
        else {
            panic!("{sql}")
        };
        assert!(matches!(*input, Plan::IndexScan { .. }), "{filter}");
        let got = collect(&input, &mut Env::new(self.db())).unwrap();
        got.into_iter().map(|(_, row)| row).collect()
    }
}

#[test]
fn the_rules_pick_the_index() {
    let mut db = Db::new(&[
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c TEXT, u INTEGER)",
        "CREATE TABLE s (x INTEGER)",
        "CREATE INDEX t_ab ON t (a, b)",
        "CREATE INDEX t_a ON t (a)",
        "CREATE INDEX t_c2 ON t (c)",
        "CREATE INDEX t_c1 ON t (c)",
        "CREATE UNIQUE INDEX t_u ON t (u)",
    ]);
    for (filter, expected) in [
        ("id = 7", "IndexScan t using t_pkey (#0 = 7)"),
        ("7 = id", "IndexScan t using t_pkey (#0 = 7)"),
        ("id > 7", "IndexScan t using t_pkey (#0 > 7)"),
        // Turned round: 7 >= id is id <= 7.
        ("7 >= id", "IndexScan t using t_pkey (#0 <= 7)"),
        ("7 < id", "IndexScan t using t_pkey (#0 > 7)"),
        (
            "id < 9 AND c <> 'x' AND id >= 2",
            "IndexScan t using t_pkey (#0 >= 2, #0 < 9)",
        ),
        // One row at most beats more equal columns.
        (
            "a = 1 AND b = 2 AND id = 3",
            "IndexScan t using t_pkey (#0 = 3)",
        ),
        // More equal columns, then a range on the next column, then the name.
        ("b = 2 AND a = 1", "IndexScan t using t_ab (#1 = 1, #2 = 2)"),
        ("a = 1 AND b > 2", "IndexScan t using t_ab (#1 = 1, #2 > 2)"),
        ("a = 1", "IndexScan t using t_a (#1 = 1)"),
        ("a = 1 AND id > 5", "IndexScan t using t_a (#1 = 1)"),
        ("c = 'x'", "IndexScan t using t_c1 (#3 = 'x')"),
        // A range on a unique index has no special rank.
        ("u > 1 AND a = 1", "IndexScan t using t_a (#1 = 1)"),
        // Only the first of two conditions on one side; the Filter checks both.
        ("id > 1 AND id > 5", "IndexScan t using t_pkey (#0 > 1)"),
        // Values that do not depend on the row.
        (
            "id = 2 * 3 + 1",
            "IndexScan t using t_pkey (#0 = ((2 * 3) + 1))",
        ),
        (
            "id = (SELECT MAX(x) FROM s)",
            "IndexScan t using t_pkey (#0 = $1)",
        ),
        // Nothing an index can use.
        ("b = 2", "Scan t"),
        ("id = a", "Scan t"),
        ("id = a + 1", "Scan t"),
        ("id + 1 = 7", "Scan t"),
        ("id <> 7", "Scan t"),
        ("id = 7 OR id = 8", "Scan t"),
        ("NOT id = 7", "Scan t"),
        ("id NOT IN (7, 8)", "Scan t"),
        // An IN list: one lookup per value (Phase 8), better than a range, worse than
        // more equal columns.
        ("id IN (7, 8)", "IndexScan t using t_pkey (#0 IN (7, 8))"),
        (
            "a = 1 AND b IN (2, 3) AND b > 2",
            "IndexScan t using t_ab (#1 = 1, #2 IN (2, 3))",
        ),
        ("id IN (7, b)", "Scan t"),
        ("id IS NULL", "Scan t"),
        // The subquery reads this table's row, so its value differs per row.
        ("id = (SELECT MAX(x) FROM s WHERE x < t.a)", "Scan t"),
    ] {
        for sql in [
            format!("SELECT * FROM t WHERE {filter}"),
            format!("SELECT a, COUNT(*) FROM t WHERE {filter} GROUP BY a"),
            format!("UPDATE t SET b = 1 WHERE {filter}"),
            format!("DELETE FROM t WHERE {filter}"),
        ] {
            assert_eq!(db.source(&sql), expected, "{sql}");
        }
    }
    assert_eq!(db.source("SELECT * FROM t"), "Scan t");
    // In a join, WHERE's condition on one table finds its rows (Phase 8).
    assert_eq!(
        db.source("SELECT t.id FROM t JOIN s ON t.id = s.x WHERE t.id = 1"),
        "IndexScan t using t_pkey (#0 = 1)"
    );
}

#[test]
fn a_correlated_subquery_looks_up_once_per_outer_row() {
    let mut db = Db::new(&[
        "CREATE TABLE c (id INTEGER PRIMARY KEY, name TEXT)",
        "CREATE TABLE o (id INTEGER PRIMARY KEY, customer INTEGER, amount INTEGER)",
        "CREATE INDEX o_customer ON o (customer)",
        "INSERT INTO c VALUES (1, 'ada'), (2, 'bob'), (3, 'cy')",
        "INSERT INTO o VALUES (1, 1, 5), (2, 1, 7), (3, 2, 9), (4, NULL, 1)",
    ]);
    let sql = "SELECT name, (SELECT SUM(amount) FROM o WHERE customer = c.id) FROM c ORDER BY name";
    let StatementResult::Explain { plan } = db.ok(&format!("EXPLAIN {sql}")) else {
        panic!()
    };
    assert!(
        plan.contains("IndexScan o using o_customer (#1 = outer #0)"),
        "{plan}"
    );
    assert_eq!(
        db.rows(sql),
        [["'ada'", "12"], ["'bob'", "9"], ["'cy'", "NULL"]]
    );
    // An outer NULL finds nothing, and the next outer row starts afresh.
    assert_eq!(
        db.rows(
            "SELECT id FROM o AS x WHERE EXISTS (SELECT id FROM o WHERE customer = x.customer \
             AND id <> x.id) ORDER BY id"
        ),
        [["1"], ["2"]]
    );
}

#[test]
fn null_values_and_failing_values() {
    let mut db = Db::new(&[
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER)",
        "CREATE TABLE s (x INTEGER)",
        "CREATE INDEX t_a ON t (a)",
    ]);
    // In an empty table no row reaches the failing value, as without an index.
    let div = "SELECT id FROM t WHERE id = 1 / 0";
    assert!(db.rows(div).is_empty());
    db.ok("INSERT INTO t VALUES (1, NULL), (2, 5), (3, 6)");
    assert!(db
        .run(div)
        .unwrap_err()
        .to_string()
        .contains("division by zero"));
    // The conditions before it are FALSE for every row, so it is never worked out.
    assert!(db
        .rows("SELECT id FROM t WHERE a IS NOT NULL AND a > 100 AND id = 1 / 0")
        .is_empty());
    // NULL never compares TRUE.
    for filter in [
        "a = NULL",
        "a > NULL",
        "a > 1 AND a < NULL",
        "a = (SELECT x FROM s)",
    ] {
        let sql = format!("SELECT id FROM t WHERE {filter}");
        assert!(db.source(&sql).starts_with("IndexScan"), "{sql}");
        assert!(db.rows(&sql).is_empty(), "{sql}");
        assert!(db.index_reads("t", filter).is_empty(), "{filter}");
    }
    // `a < 6` does not even read the row whose `a` is NULL.
    assert_eq!(db.index_reads("t", "a < 6").len(), 1);
}

#[test]
fn an_update_through_the_index_it_changes_sees_each_row_once() {
    let mut db = Db::new(&[
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER)",
        "CREATE INDEX t_a ON t (a)",
    ]);
    for i in 0..500 {
        db.ok(&format!("INSERT INTO t VALUES ({i}, {i})"));
    }
    // Every changed row moves ahead of the scan in t_a.
    let sql = "UPDATE t SET a = a + 1000 WHERE a >= 100";
    assert_eq!(db.source(sql), "IndexScan t using t_a (#1 >= 100)");
    assert_eq!(db.ok(sql), StatementResult::Affected { count: 400 });
    assert_eq!(
        db.rows("SELECT MAX(a), SUM(a) FROM t"),
        [["1499", "524750"]]
    );
    assert_eq!(
        db.ok("DELETE FROM t WHERE a >= 1100"),
        StatementResult::Affected { count: 400 }
    );
    db.db().check_tables().unwrap();
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.below(from.len() as u64) as usize]
    }

    /// A value for column `column`, now and then NULL.
    fn value(&mut self, column: &str) -> String {
        if self.below(12) == 0 {
            return "NULL".into();
        }
        match column {
            "c" => format!("'{}'", self.pick(&["", "a", "ab", "b", "é", "a b"])),
            "f" => self.pick(&["TRUE", "FALSE"]).into(),
            "id" => self.below(110).to_string(),
            _ => (self.below(9) as i64 - 4).to_string(),
        }
    }

    fn condition(&mut self) -> String {
        let column = self.pick(&["id", "a", "a", "b", "b", "c", "f"]);
        let op = self.pick(&["=", "=", "=", "<", "<=", ">", ">=", "<>"]);
        let value = self.value(column);
        match self.below(8) {
            0 => format!("{value} {op} {column}"),
            1 => format!("({column} {op} {value} OR a = {})", self.value("a")),
            2 => format!("NOT {column} {op} {value}"),
            _ => format!("{column} {op} {value}"),
        }
    }

    fn filter(&mut self) -> String {
        let n = 1 + self.below(4);
        let parts: Vec<String> = (0..n).map(|_| self.condition()).collect();
        parts.join(" AND ")
    }
}

const COLUMNS: &str = "id INTEGER, a INTEGER, b INTEGER, c TEXT, f BOOLEAN";

/// `plain` has no index, `t` has five, both hold the same rows.
fn twins(rng: &mut Rng) -> Db {
    let mut db = Db::new(&[
        &format!("CREATE TABLE plain ({COLUMNS})"),
        &format!(
            "CREATE TABLE t ({})",
            COLUMNS.replacen("INTEGER", "INTEGER PRIMARY KEY", 1)
        ),
        "CREATE INDEX t_ab ON t (a, b)",
        "CREATE INDEX t_ca ON t (c, a)",
        "CREATE INDEX t_fb ON t (f, b, id)",
        "CREATE UNIQUE INDEX t_bid ON t (b, id)",
    ]);
    for id in 0..100 {
        let v: Vec<String> = ["a", "b", "c", "f"].map(|c| rng.value(c)).into();
        for table in ["plain", "t"] {
            db.ok(&format!(
                "INSERT INTO {table} VALUES ({id}, {})",
                v.join(", ")
            ));
        }
    }
    db
}

/// Random WHERE clauses must give the same rows with and without indexes, in SELECT,
/// UPDATE, DELETE and correlated subqueries.
#[test]
fn answers_are_the_same_with_and_without_indexes() {
    for seed in [11_u64, 4_242, 987_654_321] {
        let mut rng = Rng(seed);
        let mut db = twins(&mut rng);
        let (mut points, mut ranges) = (0, 0);
        for step in 0..300 {
            let filter = rng.filter();
            let on = |table: &str, sql: &str| sql.replace("TABLE", table);
            if step % 10 == 9 {
                // Change both. No key is touched, so nothing can be refused.
                let sql = match rng.below(4) {
                    0 => format!("DELETE FROM TABLE WHERE {filter} AND id >= 85"),
                    1 => format!(
                        "UPDATE TABLE SET a = b, c = {} WHERE {filter}",
                        rng.value("c")
                    ),
                    _ => format!("UPDATE TABLE SET b = {} WHERE {filter}", rng.value("b")),
                };
                let plain = db.ok(&on("plain", &sql));
                assert_eq!(db.ok(&on("t", &sql)), plain, "seed {seed}: {sql}");
                db.db().check_tables().unwrap();
                continue;
            }
            let sql = match rng.below(4) {
                0 => format!(
                    "SELECT o.id, (SELECT COUNT(*) FROM TABLE WHERE a = o.b AND b {} o.a) \
                     FROM plain AS o WHERE o.id < 6",
                    rng.pick(&["=", "<", ">="])
                ),
                1 => format!("SELECT a, COUNT(*), MIN(id) FROM TABLE WHERE {filter} GROUP BY a"),
                _ => format!("SELECT * FROM TABLE WHERE {filter}"),
            };
            let want = db.sorted(&on("plain", &sql));
            assert_eq!(db.sorted(&on("t", &sql)), want, "seed {seed}: {sql}");
            let source = db.source(&format!("SELECT * FROM t WHERE {filter}"));
            if source.starts_with("IndexScan") {
                // `(#1 = 2, #2 > 3)` has a range; `(#1 = 2)` is a point.
                let range = source.contains(" <") || source.contains(" >");
                *(if range { &mut ranges } else { &mut points }) += 1;
            }
        }
        assert!(
            points > 40 && ranges > 40,
            "{points} point and {ranges} range scans"
        );
    }
}

/// When every condition fits the index, the IndexScan alone must give exactly the
/// matching rows: the Filter above it would hide a scan that reads too much.
#[test]
fn an_index_scan_reads_only_the_rows_it_needs() {
    let mut rng = Rng(77);
    let mut db = twins(&mut rng);
    for _ in 0..600 {
        // Equalities on the first columns of an index, then perhaps a range.
        let columns =
            [vec!["id"], vec!["a", "b"], vec!["f", "b", "id"]][rng.below(3) as usize].clone();
        // (`id = v` with others would pick the PRIMARY KEY, which covers only `id`.)
        let most = columns.len().min(2) as u64;
        let equal = rng.below(most + 1) as usize;
        let mut parts: Vec<String> = columns[..equal]
            .iter()
            .map(|c| format!("{c} = {}", rng.value(c)))
            .collect();
        if let Some(c) = columns.get(equal) {
            let ends = 1 + rng.below(3);
            if ends & 1 != 0 {
                parts.push(format!("{c} {} {}", rng.pick(&[">", ">="]), rng.value(c)));
            }
            if ends & 2 != 0 {
                parts.push(format!("{c} {} {}", rng.pick(&["<", "<="]), rng.value(c)));
            }
        }
        let filter = parts.join(" AND ");
        let mut read: Vec<Vec<String>> = db
            .index_reads("t", &filter)
            .iter()
            .map(|r| r.iter().map(|v| v.to_string()).collect())
            .collect();
        read.sort();
        let want = db.sorted(&format!("SELECT * FROM plain WHERE {filter}"));
        assert_eq!(read, want, "{filter}");
    }
}
