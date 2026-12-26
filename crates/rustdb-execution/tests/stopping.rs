//! Statements stopped while they run (Phase 9 design note §6): by a signal and by a
//! time limit, in every kind of loop, and what is left afterwards.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use rustdb_common::{Error, StopSignal};
use rustdb_execution::{Session, StatementResult};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("rustdb-stop-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(s: &mut Session, sql: &str) -> StatementResult {
    s.execute(sql).pop().unwrap().unwrap()
}

/// 1,000 rows.
fn session(dir: &Dir) -> Session {
    let mut s = Session::new();
    s.open(dir.0.join("t.rdb")).unwrap();
    run(
        &mut s,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER NOT NULL)",
    );
    let rows: Vec<String> = (0..1000).map(|i| format!("({i}, {})", i % 7)).collect();
    run(&mut s, &format!("INSERT INTO t VALUES {}", rows.join(",")));
    s
}

fn stopped(s: &mut Session, sql: &str) {
    match s.execute(sql).pop().unwrap() {
        Err(Error::Stopped(_)) => {}
        other => panic!("{sql}: {other:?}"),
    }
}

#[test]
fn every_kind_of_statement_that_reads_or_writes_rows_stops() {
    let dir = Dir::new("kinds");
    let mut s = session(&dir);
    let before = run(&mut s, "SELECT * FROM t");
    let signal = StopSignal::new();
    s.set_stop_signal(signal.clone());
    signal.stop();
    for sql in [
        "SELECT * FROM t",
        "SELECT * FROM t WHERE id = 5",
        "SELECT COUNT(*) FROM t",
        "SELECT * FROM t ORDER BY n, id LIMIT 3",
        "SELECT COUNT(*) FROM t a JOIN t b ON a.n < b.n",
        "SELECT * FROM t WHERE n IN (SELECT id FROM t)",
        "EXPLAIN ANALYZE SELECT * FROM t",
        "INSERT INTO t VALUES (5000, 1)",
        "INSERT INTO t SELECT id + 5000, n FROM t",
        "UPDATE t SET n = n + 1",
        "DELETE FROM t WHERE n = 3",
        "CREATE INDEX by_n ON t (n)",
        "REINDEX t",
        "ANALYZE",
    ] {
        stopped(&mut s, sql);
    }
    s.set_stop_signal(StopSignal::new());
    assert_eq!(run(&mut s, "SELECT * FROM t"), before);
    s.check_tables().unwrap();
    s.close().unwrap();
}

#[test]
fn a_long_join_ends_soon_after_the_signal_and_at_the_limit() {
    let dir = Dir::new("join");
    let mut s = session(&dir);
    // A thousand million pairs: hours, if nothing stops it.
    let endless = "SELECT COUNT(*) FROM t a JOIN t b ON a.n <= b.n + 7 JOIN t c ON b.n <= c.n + 7";
    let signal = StopSignal::new();
    s.set_stop_signal(signal.clone());
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        signal.stop();
    });
    let start = Instant::now();
    stopped(&mut s, endless);
    stopper.join().unwrap();
    assert!(start.elapsed() < Duration::from_secs(10));

    s.set_stop_signal(StopSignal::new());
    s.set_time_limit(Some(Duration::from_millis(100)));
    let start = Instant::now();
    stopped(&mut s, endless);
    assert!(start.elapsed() >= Duration::from_millis(100));
    assert!(start.elapsed() < Duration::from_secs(10));
    s.set_time_limit(None);
    run(&mut s, "SELECT * FROM t");
    s.close().unwrap();
}

#[test]
fn a_stopped_change_leaves_the_transaction_open_and_unchanged() {
    let dir = Dir::new("transaction");
    let mut s = session(&dir);
    run(&mut s, "BEGIN; UPDATE t SET n = 100 WHERE id = 1");
    s.set_time_limit(Some(Duration::ZERO));
    stopped(&mut s, "UPDATE t SET n = 200");
    stopped(&mut s, "DELETE FROM t");
    assert!(s.in_transaction());
    // COMMIT has no time limit.
    run(&mut s, "COMMIT");
    s.set_time_limit(None);
    let count = |s: &mut Session, sql: &str| match run(s, sql) {
        StatementResult::Rows { rows, .. } => rows.len(),
        other => panic!("{other:?}"),
    };
    assert_eq!(count(&mut s, "SELECT id FROM t WHERE n = 100"), 1);
    assert_eq!(count(&mut s, "SELECT id FROM t WHERE n = 200"), 0);
    assert_eq!(count(&mut s, "SELECT id FROM t"), 1000);
    s.check_tables().unwrap();
    s.close().unwrap();
}

#[test]
fn results_are_handed_over_one_by_one() {
    let dir = Dir::new("each");
    let mut s = session(&dir);
    let mut seen = 0;
    s.execute_each(
        "INSERT INTO t VALUES (2000, 1); INSERT INTO t VALUES (2001, 1); INSERT INTO t VALUES (2002, ?)",
        &[rustdb_catalog::Value::Integer(1)],
        |result| {
            result.unwrap();
            seen += 1;
            seen < 2
        },
    );
    assert_eq!(seen, 2);
    let StatementResult::Rows { rows, .. } = run(&mut s, "SELECT id FROM t WHERE id >= 2000")
    else {
        panic!()
    };
    assert_eq!(rows.len(), 2, "the third did not run");
    s.close().unwrap();
}

#[test]
fn a_statement_over_its_memory_limit_fails_and_others_do_not() {
    let dir = Dir::new("memory");
    let mut s = session(&dir);
    // Room for about 2,000 rows of two numbers.
    s.set_max_memory(Some(150_000));
    let too_much = |s: &mut Session, sql: &str| {
        let err = s.execute(sql).pop().unwrap().unwrap_err().to_string();
        assert!(err.contains("more memory than the server allows"), "{err}");
    };
    too_much(&mut s, "SELECT * FROM t a CROSS JOIN t b");
    too_much(
        &mut s,
        "SELECT a.n + b.n AS x FROM t a CROSS JOIN t b ORDER BY x",
    );
    too_much(
        &mut s,
        "SELECT a.id, b.id, COUNT(*) FROM t a CROSS JOIN t b GROUP BY a.id, b.id LIMIT 1",
    );
    too_much(
        &mut s,
        "INSERT INTO t SELECT a.id * 1000 + b.id + 5000, 1 FROM t a CROSS JOIN t b",
    );
    // Many rows pass through, few are kept.
    for sql in [
        "SELECT * FROM t",
        "SELECT COUNT(*) FROM t a CROSS JOIN t b",
        "SELECT a.n + b.n AS x FROM t a CROSS JOIN t b ORDER BY x LIMIT 5",
        // A subquery run a thousand times, each keeping rows of its own.
        "SELECT COUNT(*) FROM t a WHERE a.id IN (SELECT MAX(b.id) FROM t b WHERE b.n = a.n GROUP BY b.id)",
        "UPDATE t SET n = n + 1",
        // Every row is better than all before it.
        "SELECT a.id * 1000 + b.id AS x FROM t a CROSS JOIN t b ORDER BY x DESC LIMIT 5",
    ] {
        run(&mut s, sql);
    }
    // The table a join holds counts, though the result is one row.
    s.set_max_memory(Some(20_000));
    too_much(&mut s, "SELECT COUNT(*) FROM t a CROSS JOIN t b");
    s.check_tables().unwrap();
    s.close().unwrap();
}
