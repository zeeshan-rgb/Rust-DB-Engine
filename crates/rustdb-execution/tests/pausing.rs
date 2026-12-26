//! Long queries that let others go on (Phase 14 design note Â§3), in SQL and with real
//! threads: every answer belongs to one commit, and nobody waits for the whole query.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rustdb_catalog::{Database, Value};
use rustdb_execution::{Session, StatementResult};
use rustdb_storage::MemFs;
use rustdb_transaction::Engine;

fn run(s: &mut Session, sql: &str) {
    for result in s.execute(sql) {
        result.unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

fn row(s: &mut Session, sql: &str) -> Vec<i64> {
    match s.execute(sql).pop().unwrap() {
        Ok(StatementResult::Rows { rows, .. }) => rows[0]
            .iter()
            .map(|v| match v {
                Value::Integer(i) => *i,
                other => panic!("{sql}: {other:?}"),
            })
            .collect(),
        other => panic!("{sql}: {other:?}"),
    }
}

/// Two tables whose every row holds the number of the last commit.
fn engine(rows: i64) -> Engine {
    let path = std::path::Path::new("pause.rdb");
    let engine = Engine::new(Database::create_in(&MemFs::new(), path, 64).unwrap(), path);
    let mut s = Session::connect(&engine);
    for t in ["a", "b"] {
        run(
            &mut s,
            &format!("CREATE TABLE {t} (id INTEGER PRIMARY KEY, v INTEGER, g INTEGER)"),
        );
        for part in (0..rows).collect::<Vec<_>>().chunks(500) {
            let values: Vec<_> = part
                .iter()
                .map(|i| format!("({i}, 0, {})", i % 10))
                .collect();
            run(
                &mut s,
                &format!("INSERT INTO {t} VALUES {}", values.join(",")),
            );
        }
        run(&mut s, &format!("CREATE INDEX {t}_v ON {t} (v)"));
    }
    engine
}

#[test]
fn every_answer_belongs_to_one_commit() {
    let engine = engine(400);
    let done = Arc::new(AtomicBool::new(false));
    let commits = Arc::new(AtomicU64::new(0));
    let writer = {
        let (engine, done, commits) = (engine.clone(), Arc::clone(&done), Arc::clone(&commits));
        thread::spawn(move || {
            let mut s = Session::connect(&engine);
            while !done.load(Ordering::Relaxed) {
                // Also moves rows between pages and index places, and half of the time
                // a transaction is open while others read.
                run(&mut s, "BEGIN; UPDATE a SET v = v + 1");
                run(&mut s, "UPDATE b SET v = v + 1; COMMIT");
                commits.fetch_add(1, Ordering::Relaxed);
            }
        })
    };
    // Each gives the smallest and the largest number seen, and a count.
    let queries = [
        (
            "SELECT MIN(v), MAX(v), COUNT(*) FROM a WHERE v * 2 >= 0",
            400,
        ),
        ("SELECT MIN(v), MAX(v), COUNT(*) FROM a WHERE v >= 0", 400),
        (
            "SELECT MIN(a.v), MAX(b.v), COUNT(*) FROM a JOIN b ON a.id = b.id",
            400,
        ),
        (
            "SELECT MAX(a.v), MIN(b.v), COUNT(*) FROM a JOIN b ON a.id + 0 = b.id + 0",
            400,
        ),
        (
            "SELECT MIN(a.v + 0), MAX(b.v), COUNT(*) FROM a CROSS JOIN b WHERE a.id < 3",
            1200,
        ),
        (
            "SELECT MIN(v), (SELECT MAX(v) FROM b WHERE id * 2 >= 0), COUNT(*) FROM a",
            400,
        ),
        (
            "SELECT MIN(v), MAX(v), COUNT(*) FROM a WHERE v IN (SELECT v FROM b WHERE id >= 0)",
            400,
        ),
    ];
    let readers: Vec<_> = (0..3)
        .map(|n| {
            let engine = engine.clone();
            thread::spawn(move || {
                let mut s = Session::connect(&engine);
                s.set_turn_length(Duration::from_millis(1));
                let mut last = 0;
                for i in 0..queries.len() * 4 {
                    let (sql, count) = queries[(i + n) % queries.len()];
                    let found = row(&mut s, sql);
                    assert_eq!(found[0], found[1], "{sql}: two commits in one answer");
                    assert_eq!(found[2], count, "{sql}");
                    assert!(found[0] >= last, "{sql}: an older state than before");
                    last = found[0];
                }
            })
        })
        .collect();
    let failed = readers.into_iter().any(|r| r.join().is_err());
    done.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    assert!(!failed);
    assert!(commits.load(Ordering::Relaxed) > 3);
}

#[test]
fn others_get_their_turn_in_the_middle_of_a_long_query() {
    let engine = engine(1500);
    let running = Arc::new(AtomicBool::new(true));
    let long = {
        let (engine, running) = (engine.clone(), Arc::clone(&running));
        thread::spawn(move || {
            let mut s = Session::connect(&engine);
            let found = row(
                &mut s,
                "SELECT MIN(a.v), MAX(b.v), COUNT(*) FROM a CROSS JOIN b WHERE a.id < 700",
            );
            running.store(false, Ordering::SeqCst);
            found
        })
    };
    let mut s = Session::connect(&engine);
    let mut during = 0;
    let start = Instant::now();
    while running.load(Ordering::SeqCst) {
        run(&mut s, "UPDATE a SET v = v + 1 WHERE id = 5");
        during += 1;
        assert!(start.elapsed() < Duration::from_secs(60));
    }
    assert_eq!(long.join().unwrap(), [0, 0, 700 * 1500]);
    // One that started before the query, one waiting at its end.
    assert!(during > 5, "only {during} statements beside the long query");
}

#[test]
fn a_paused_query_can_be_stopped_and_holds_nothing() {
    let engine = engine(1500);
    let signal = rustdb_common::StopSignal::new();
    let long = {
        let (engine, signal) = (engine.clone(), signal.clone());
        thread::spawn(move || {
            let mut s = Session::connect(&engine);
            s.set_stop_signal(signal);
            s.set_turn_length(Duration::ZERO);
            let sql = "SELECT COUNT(*) FROM a x JOIN a y ON x.id <> y.id JOIN a z ON x.v = z.v";
            let result = s.execute(sql).pop().unwrap().map(|_| ());
            // The session is as good as new.
            s.set_stop_signal(rustdb_common::StopSignal::new());
            (result, row(&mut s, "SELECT COUNT(*) FROM a"))
        })
    };
    let mut s = Session::connect(&engine);
    for _ in 0..50 {
        run(&mut s, "UPDATE a SET v = v + 1 WHERE id = 5");
    }
    signal.stop();
    let (result, after) = long.join().unwrap();
    assert!(result.unwrap_err().to_string().contains("cancelled"));
    assert_eq!(after, [1500]);
    run(&mut s, "UPDATE a SET v = v + 1; DROP TABLE a");
}
