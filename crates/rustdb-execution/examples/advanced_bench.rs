//! Search, vectors, views and triggers (docs/phase13/BENCHMARKS.md). About a minute:
//! `cargo run --release -p rustdb-execution --example advanced_bench`

use std::time::Instant;

use rustdb_execution::{Session, StatementResult};

const TEXTS: usize = 10_000;
const VECTORS: usize = 10_000;
const NUMBERS: usize = 256;

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// Word n is about as frequent as 1/n, as in real texts.
    fn word(&mut self) -> String {
        let share = (self.next() % 1_000_000) as f64 / 1e6;
        format!("w{}", 20_000f64.powf(share) as u64)
    }
}

fn run(s: &mut Session, sql: &str) -> usize {
    match s.execute(sql).pop() {
        Some(Ok(StatementResult::Rows { rows, .. })) => rows.len(),
        Some(Ok(_)) => 0,
        other => panic!("{sql}: {other:?}"),
    }
}

/// The median of several runs in ms, after one that fills the cache.
fn time(s: &mut Session, what: &str, sql: &str) {
    let rows = run(s, sql);
    let mut times = Vec::new();
    let start = Instant::now();
    while times.len() < 5 || (times.len() < 200 && start.elapsed().as_secs_f64() < 0.5) {
        let one = Instant::now();
        run(s, sql);
        times.push(one.elapsed().as_secs_f64() * 1e3);
    }
    times.sort_by(f64::total_cmp);
    let median = times[times.len() / 2];
    println!("{what:<52} {median:>9.2} ms  {rows:>6} rows");
}

/// Adds rows 200 at a time in one transaction; prints rows per second.
fn fill(s: &mut Session, what: &str, table: &str, count: usize, row: impl FnMut(usize) -> String) {
    let rows: Vec<String> = (0..count).map(row).collect();
    let start = Instant::now();
    run(s, "BEGIN");
    for (i, part) in rows.chunks(200).enumerate() {
        run(
            s,
            &format!("INSERT INTO {table} VALUES {}", part.join(", ")),
        );
        if i % 20 == 19 {
            run(s, "COMMIT");
            run(s, "BEGIN");
        }
    }
    run(s, "COMMIT");
    let rate = count as f64 / start.elapsed().as_secs_f64();
    println!("{what:<52} {rate:>9.0} rows/s");
}

fn main() {
    let dir = std::env::temp_dir().join(format!("rustdb-advbench-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut s = Session::new();
    s.open(dir.join("bench.rdb")).unwrap();
    let s = &mut s;

    let mut random = Random(42);
    let texts: Vec<String> = (0..TEXTS)
        .map(|_| (0..40).map(|_| random.word()).collect::<Vec<_>>().join(" "))
        .collect();
    run(s, "CREATE TABLE plain (id INTEGER PRIMARY KEY, body TEXT)");
    run(s, "CREATE TABLE docs (id INTEGER PRIMARY KEY, body TEXT)");
    run(s, "CREATE FULLTEXT INDEX words ON docs (body)");
    println!("{TEXTS} texts of 40 words");
    let row = |i: usize| format!("({i}, '{}')", texts[i]);
    fill(s, "  insert, no index", "plain", TEXTS, row);
    fill(s, "  insert, full-text index", "docs", TEXTS, row);
    let start = Instant::now();
    run(s, "CREATE FULLTEXT INDEX later ON plain (body)");
    let rate = TEXTS as f64 / start.elapsed().as_secs_f64();
    println!(
        "{:<52} {rate:>9.0} rows/s",
        "  index made after the inserts"
    );
    run(s, "DROP INDEX later");
    for (what, query) in [
        ("rare word", "w15000"),
        ("two words", "w900 w300"),
        ("word in 4 of 10 texts", "w8"),
        ("most common word", "w1"),
        ("words that start with", "w150*"),
    ] {
        for (table, how) in [("plain", "scan"), ("docs", "index")] {
            let sql = format!("SELECT id FROM {table} WHERE MATCH(body, '{query}')");
            time(s, &format!("  {what}, {how}"), &sql);
        }
    }
    time(
        s,
        "  best 10 of two words, index",
        "SELECT id, MATCH_SCORE(body, 'w90 w30') AS score FROM docs WHERE MATCH(body, 'w90 w30') \
         ORDER BY score DESC LIMIT 10",
    );

    println!("{VECTORS} vectors of {NUMBERS} numbers");
    let mut vector = || {
        let numbers = (0..NUMBERS).map(|_| ((random.next() % 2000) as f64 / 1e3 - 1.0).to_string());
        format!("[{}]", numbers.collect::<Vec<_>>().join(","))
    };
    run(
        s,
        &format!("CREATE TABLE v (id INTEGER PRIMARY KEY, v VECTOR({NUMBERS}))"),
    );
    let query = vector();
    fill(s, "  insert", "v", VECTORS, |i| {
        format!("({i}, '{}')", vector())
    });
    for f in ["L2_DISTANCE", "COSINE_DISTANCE"] {
        let sql = format!("SELECT id, {f}(v, '{query}') AS d FROM v ORDER BY d LIMIT 10");
        time(s, &format!("  nearest 10, {f}"), &sql);
    }

    println!("Views and triggers");
    run(
        s,
        "CREATE VIEW short AS SELECT id, body FROM plain WHERE id >= 0",
    );
    run(
        s,
        "CREATE VIEW counted AS SELECT id, COUNT(*) AS n FROM plain GROUP BY id",
    );
    time(
        s,
        "  one row by its key, table",
        "SELECT body FROM plain WHERE id = 777",
    );
    time(
        s,
        "  one row by its key, view",
        "SELECT body FROM short WHERE id = 777",
    );
    time(
        s,
        "  one row of a grouped view",
        "SELECT n FROM counted WHERE id = 777",
    );
    run(s, "CREATE TABLE a (n INTEGER)");
    run(s, "CREATE TABLE b (n INTEGER)");
    run(s, "CREATE TABLE log (n INTEGER)");
    run(
        s,
        "CREATE TRIGGER t AFTER INSERT ON b DO INSERT INTO log VALUES (new.n)",
    );
    fill(s, "  insert, no trigger", "a", 50_000, |i| format!("({i})"));
    fill(s, "  insert, trigger that inserts too", "b", 50_000, |i| {
        format!("({i})")
    });

    s.close().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}
