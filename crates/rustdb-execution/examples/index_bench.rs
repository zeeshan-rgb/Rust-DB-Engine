//! Phase 5, 6 and 7 benchmark (docs/phase5/BENCHMARKS.md, docs/phase6/BENCHMARKS.md,
//! docs/phase7/BENCHMARKS.md):
//!
//! ```text
//! cargo run --release -p rustdb-execution --example index_bench
//! cargo run --release -p rustdb-execution --example index_bench load 10000
//! cargo run --release -p rustdb-execution --example index_bench commits 1000
//! cargo run --release -p rustdb-execution --example index_bench transaction 1000
//! cargo run --release -p rustdb-execution --example index_bench readers 1000
//! ```
//!
//! The second form only loads rows; the third runs that many one-row INSERT
//! statements, each its own transaction (one log fsync each since Phase 6). Both use
//! nothing newer than Phase 4, so the same file also runs on older builds. The
//! fourth runs the same statements inside one `BEGIN … COMMIT`, and the fifth times
//! a second session's lookups with and without another session's open transaction
//! (both Phase 7).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use rustdb_execution::{Session, StatementResult};

const ORDERS: i64 = 100_000;
const CUSTOMERS: i64 = 1_000;

fn run(s: &mut Session, sql: &str) -> Vec<StatementResult> {
    s.execute(sql)
        .into_iter()
        .map(|r| r.unwrap_or_else(|e| panic!("{sql}: {e}")))
        .collect()
}

/// `n` rows into `table`, 100 per INSERT: id, customer, amount.
fn load(s: &mut Session, table: &str, n: i64) -> Duration {
    let start = Instant::now();
    for first in (0..n).step_by(100) {
        let rows: Vec<String> = (first..n.min(first + 100))
            // Ids in a scattered order, as 7919 shares no factor with the row counts.
            .map(|i| {
                format!(
                    "({}, {}, {})",
                    i * 7919 % n,
                    i % CUSTOMERS,
                    (i * 37 + i / CUSTOMERS) % 1000
                )
            })
            .collect();
        run(
            s,
            &format!("INSERT INTO {table} VALUES {}", rows.join(", ")),
        );
    }
    start.elapsed()
}

/// The median time of `sql` over `times` runs, and how many rows it gave.
fn time(s: &mut Session, sql: &str, times: usize) -> (Duration, usize) {
    let mut rows = 0;
    let mut taken: Vec<Duration> = (0..times)
        .map(|_| {
            let start = Instant::now();
            let results = run(s, sql);
            let elapsed = start.elapsed();
            if let Some(StatementResult::Rows { rows: r, .. }) = results.last() {
                rows = r.len();
            }
            elapsed
        })
        .collect();
    taken.sort();
    (taken[times / 2], rows)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir: PathBuf = std::env::temp_dir().join(format!("rustdb-bench-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut s = Session::new();
    s.open(dir.join("bench.rdb")).unwrap();

    if let [word, n] = args.as_slice() {
        let n: i64 = n.parse().unwrap();
        run(
            &mut s,
            "CREATE TABLE t (id INTEGER PRIMARY KEY, customer INTEGER, amount INTEGER)",
        );
        match word.as_str() {
            "load" => println!("load {n} rows: {:.2?}", load(&mut s, "t", n)),
            "commits" => {
                let start = Instant::now();
                for i in 0..n {
                    run(&mut s, &format!("INSERT INTO t VALUES ({i}, {i}, {i})"));
                }
                let taken = start.elapsed();
                println!(
                    "{n} one-row INSERT statements: {taken:.2?} ({:.2?} each)",
                    taken / n as u32
                );
            }
            "transaction" => {
                let start = Instant::now();
                run(&mut s, "BEGIN");
                for i in 0..n {
                    run(&mut s, &format!("INSERT INTO t VALUES ({i}, {i}, {i})"));
                }
                run(&mut s, "COMMIT");
                let taken = start.elapsed();
                println!(
                    "{n} one-row INSERT statements in one transaction: {taken:.2?} ({:.2?} each)",
                    taken / n as u32
                );
            }
            "readers" => {
                load(&mut s, "t", n);
                let engine = s.engine().unwrap().clone();
                let mut reader = Session::connect(&engine);
                let lookups = |reader: &mut Session| {
                    let start = Instant::now();
                    for i in 0..1000 {
                        let id = i * 7 % n;
                        run(reader, &format!("SELECT amount FROM t WHERE id = {id}"));
                    }
                    start.elapsed() / 1000
                };
                println!("lookup, no transaction open: {:.2?}", lookups(&mut reader));
                run(&mut s, "BEGIN");
                run(&mut s, "UPDATE t SET amount = amount + 1 WHERE id < 100");
                println!(
                    "lookup, another session's transaction open: {:.2?}",
                    lookups(&mut reader)
                );
                run(&mut s, "ROLLBACK");
            }
            _ => panic!("usage: index_bench [load N | commits N | transaction N | readers N]"),
        }
    } else {
        // The same rows twice: `plain` has no index, `orders` has two.
        run(
            &mut s,
            "CREATE TABLE plain (id INTEGER, customer INTEGER, amount INTEGER);
             CREATE TABLE orders (id INTEGER PRIMARY KEY, customer INTEGER, amount INTEGER);
             CREATE TABLE customers (id INTEGER PRIMARY KEY)",
        );
        println!("load, no index: {:.2?}", load(&mut s, "plain", ORDERS));
        println!("load, PRIMARY KEY: {:.2?}", load(&mut s, "orders", ORDERS));
        let start = Instant::now();
        run(
            &mut s,
            "CREATE INDEX orders_customer ON orders (customer, amount)",
        );
        println!("CREATE INDEX (customer, amount): {:.2?}", start.elapsed());
        // The first 10 customers past CUSTOMERS have no orders.
        for id in 0..CUSTOMERS + 10 {
            run(&mut s, &format!("INSERT INTO customers VALUES ({id})"));
        }
        println!("| Question | Rows | Table scan | Index |");
        println!("|----------|-----:|-----------:|------:|");
        for (sql, plain_times) in [
            ("SELECT * FROM TABLE WHERE id = 4242", 11),
            ("SELECT * FROM TABLE WHERE customer = 77", 11),
            (
                "SELECT * FROM TABLE WHERE customer = 77 AND amount >= 900",
                11,
            ),
            ("SELECT * FROM TABLE WHERE id >= 50000 AND id < 51000", 11),
            ("SELECT * FROM TABLE WHERE id >= 50000", 11),
            ("SELECT * FROM TABLE WHERE id >= 0", 11),
            (
                "SELECT id FROM customers c WHERE NOT EXISTS \
                 (SELECT 1 FROM TABLE o WHERE o.customer = c.id)",
                1,
            ),
        ] {
            let (scan, a) = time(&mut s, &sql.replace("TABLE", "plain"), plain_times);
            let (index, b) = time(&mut s, &sql.replace("TABLE", "orders"), 11);
            assert_eq!(a, b, "{sql}");
            println!("| `{sql}` | {a} | {scan:.2?} | {index:.2?} |");
        }
    }
    s.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
