//! Phase 7: several SQL sessions on one database (design note §5), driven step by
//! step in one thread. A busy timeout of 0 turns "waits" into `busy` errors.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use rustdb_common::Error;
use rustdb_execution::{Engine, Session, StatementResult};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rustdb-sessions-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Two sessions on one new database with table t (1 row), neither waiting.
fn two_sessions() -> (TempDir, Engine, Session, Session) {
    let dir = TempDir::new();
    let engine = Engine::create(dir.0.join("db.rdb")).unwrap();
    let mut a = Session::connect(&engine);
    let mut b = Session::connect(&engine);
    a.set_busy_timeout(Duration::ZERO);
    b.set_busy_timeout(Duration::ZERO);
    ok(&mut a, "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)");
    ok(&mut a, "INSERT INTO t VALUES (1, 10)");
    (dir, engine, a, b)
}

fn ok(s: &mut Session, sql: &str) -> StatementResult {
    let mut results = s.execute(sql);
    assert_eq!(results.len(), 1, "{sql}");
    results
        .pop()
        .unwrap()
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn err(s: &mut Session, sql: &str) -> Error {
    match s.execute(sql).pop().unwrap() {
        Ok(r) => panic!("{sql} should fail, gave {r:?}"),
        Err(e) => e,
    }
}

/// The values of one column, as text.
fn column(s: &mut Session, sql: &str) -> Vec<String> {
    match ok(s, sql) {
        StatementResult::Rows { rows, .. } => rows.iter().map(|r| r[0].to_string()).collect(),
        other => panic!("{sql}: {other:?}"),
    }
}

#[test]
fn a_reader_never_sees_an_open_transaction_and_does_not_wait() {
    let (_dir, _engine, mut a, mut b) = two_sessions();
    ok(&mut a, "BEGIN");
    ok(&mut a, "UPDATE t SET v = 99");
    ok(&mut a, "INSERT INTO t VALUES (2, 20)");
    ok(&mut a, "CREATE TABLE secret (x INTEGER)");
    assert_eq!(
        column(&mut a, "SELECT v FROM t ORDER BY id"),
        vec!["99", "20"]
    );
    assert_eq!(column(&mut b, "SELECT v FROM t ORDER BY id"), vec!["10"]);
    let e = err(&mut b, "SELECT * FROM secret");
    assert!(e.to_string().contains("no table named secret"), "{e}");
    assert!(b
        .read_database(|db| Ok(db.tables().len()))
        .is_ok_and(|n| n == 1));
    // EXPLAIN reads too.
    ok(&mut b, "EXPLAIN SELECT * FROM t WHERE id = 1");
    ok(&mut a, "COMMIT");
    assert_eq!(
        column(&mut b, "SELECT v FROM t ORDER BY id"),
        vec!["99", "20"]
    );
    ok(&mut b, "SELECT * FROM secret");
}

#[test]
fn a_second_writer_is_busy_until_the_first_commits_or_rolls_back() {
    let (_dir, _engine, mut a, mut b) = two_sessions();
    ok(&mut a, "BEGIN");
    for sql in [
        "INSERT INTO t VALUES (3, 30)",
        "UPDATE t SET v = 0",
        "DELETE FROM t",
        "CREATE TABLE u (x INTEGER)",
        "BEGIN",
    ] {
        let e = err(&mut b, sql);
        assert!(matches!(e, Error::Busy(_)), "{sql}: {e}");
        assert!(e
            .to_string()
            .contains("another session has an open transaction"));
    }
    assert!(!b.in_transaction());
    assert!(matches!(b.check_tables(), Err(Error::Busy(_))));
    ok(&mut a, "ROLLBACK");
    ok(&mut b, "INSERT INTO t VALUES (3, 30)");
    ok(&mut b, "BEGIN");
    assert!(matches!(err(&mut a, "UPDATE t SET v = 1"), Error::Busy(_)));
    ok(&mut b, "COMMIT");
    ok(&mut a, "UPDATE t SET v = 1");
    assert_eq!(
        column(&mut b, "SELECT v FROM t ORDER BY id"),
        vec!["1", "1"]
    );
    b.check_tables().unwrap();
}

#[test]
fn each_statement_outside_begin_sees_the_latest_commit() {
    let (_dir, _engine, mut a, mut b) = two_sessions();
    assert_eq!(column(&mut b, "SELECT v FROM t"), vec!["10"]);
    ok(&mut a, "UPDATE t SET v = 11");
    assert_eq!(column(&mut b, "SELECT v FROM t"), vec!["11"]);
    // Inside BEGIN, B holds the token: nobody commits between its reads.
    ok(&mut b, "BEGIN");
    assert_eq!(column(&mut b, "SELECT v FROM t"), vec!["11"]);
    assert!(matches!(err(&mut a, "UPDATE t SET v = 12"), Error::Busy(_)));
    assert_eq!(column(&mut b, "SELECT v FROM t"), vec!["11"]);
    ok(&mut b, "COMMIT");
}

#[test]
fn closing_a_session_rolls_back_its_transaction_and_frees_the_writer() {
    let (_dir, engine, mut a, mut b) = two_sessions();
    ok(&mut a, "BEGIN");
    ok(&mut a, "DELETE FROM t");
    a.close().unwrap();
    assert_eq!(column(&mut b, "SELECT COUNT(*) FROM t"), vec!["1"]);
    ok(&mut b, "INSERT INTO t VALUES (2, 20)");
    // A third session joins and leaves by being dropped mid-transaction.
    {
        let mut c = Session::connect(&engine);
        ok(&mut c, "BEGIN");
        ok(&mut c, "DELETE FROM t");
    }
    assert_eq!(column(&mut b, "SELECT COUNT(*) FROM t"), vec!["2"]);
    b.close().unwrap();
}

#[test]
fn the_database_closes_when_the_last_session_and_engine_handle_go() {
    let dir = TempDir::new();
    let path = dir.0.join("db.rdb");
    {
        let engine = Engine::create(&path).unwrap();
        let mut a = Session::connect(&engine);
        ok(&mut a, "CREATE TABLE t (id INTEGER)");
        let mut b = Session::connect(&engine);
        drop(engine);
        a.close().unwrap(); // b still uses it
        ok(&mut b, "INSERT INTO t VALUES (1)");
        b.close().unwrap(); // the last: closed
    }
    let mut s = Session::new();
    s.open(&path).unwrap();
    assert_eq!(column(&mut s, "SELECT COUNT(*) FROM t"), vec!["1"]);
}

#[test]
fn sessions_in_threads_never_see_half_a_transaction() {
    // Writer threads move value between two rows inside transactions; reader threads
    // check in single statements that the sum never changes.
    let dir = TempDir::new();
    let engine = Engine::create(dir.0.join("db.rdb")).unwrap();
    let mut setup = Session::connect(&engine);
    ok(
        &mut setup,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
    );
    ok(&mut setup, "INSERT INTO t VALUES (1, 500), (2, 500)");
    let mut threads = Vec::new();
    for w in 0..3 {
        let engine = engine.clone();
        threads.push(std::thread::spawn(move || {
            let mut s = Session::connect(&engine);
            s.set_busy_timeout(Duration::from_secs(30));
            for n in 0..40 {
                let k = (w * 7 + n) % 5 + 1;
                ok(&mut s, "BEGIN");
                ok(&mut s, &format!("UPDATE t SET v = v - {k} WHERE id = 1"));
                ok(&mut s, &format!("UPDATE t SET v = v + {k} WHERE id = 2"));
                ok(&mut s, if n % 4 == 0 { "ROLLBACK" } else { "COMMIT" });
            }
        }));
    }
    for _ in 0..2 {
        let engine = engine.clone();
        threads.push(std::thread::spawn(move || {
            let mut s = Session::connect(&engine);
            for _ in 0..200 {
                assert_eq!(column(&mut s, "SELECT SUM(v) FROM t"), vec!["1000"]);
            }
        }));
    }
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(column(&mut setup, "SELECT SUM(v) FROM t"), vec!["1000"]);
    setup.check_tables().unwrap();
}
