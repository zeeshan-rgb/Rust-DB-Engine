//! How long short statements wait beside a long query (Phase 14 design note §3).
//! `cargo run --release -p rustdb-execution --example pause_bench`, about 40 s.
//! With `whole` as an argument, queries do not pause (as before Phase 14).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rustdb_execution::Session;
use rustdb_transaction::Engine;

fn run(s: &mut Session, sql: &str) {
    for r in s.execute(sql) {
        r.unwrap();
    }
}

fn main() {
    let whole = std::env::args().any(|a| a == "whole");
    let dir = std::env::temp_dir().join(format!("rustdb-pause-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let engine = Engine::create(dir.join("b.rdb")).unwrap();
    let connect = |engine: &Engine| {
        let mut s = Session::connect(engine);
        if whole {
            s.set_turn_length(Duration::from_secs(3600));
        }
        s
    };
    let mut s = connect(&engine);
    run(
        &mut s,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER, s TEXT)",
    );
    for part in 0..200 {
        let rows: Vec<_> = (part * 500..part * 500 + 500)
            .map(|i| format!("({i}, {}, 'name of {i}')", i % 1000))
            .collect();
        run(&mut s, &format!("INSERT INTO t VALUES {}", rows.join(",")));
    }
    let longs = [
        ("nothing", ""),
        ("a scan", "SELECT COUNT(*) FROM t WHERE v + 1 = 0"),
        ("a sort", "SELECT s FROM t ORDER BY s DESC LIMIT 1"),
        (
            "a join",
            "SELECT COUNT(*) FROM t a JOIN t b ON a.id = b.id WHERE a.v < 990",
        ),
        (
            "pairs",
            "SELECT COUNT(*) FROM t a CROSS JOIN t b WHERE a.id < 20 AND a.v * b.v = 7",
        ),
    ];
    for (name, long) in longs {
        for (kind, short) in [
            ("lookup", "SELECT s FROM t WHERE id = 777"),
            ("update", "UPDATE t SET v = v + 1 WHERE id = 777"),
        ] {
            let stop = Arc::new(AtomicBool::new(false));
            let beside = (!long.is_empty()).then(|| {
                let (stop, mut s) = (Arc::clone(&stop), connect(&engine));
                thread::spawn(move || {
                    let mut times = Vec::new();
                    while !stop.load(Ordering::Relaxed) {
                        let t = Instant::now();
                        run(&mut s, long);
                        times.push(t.elapsed());
                    }
                    times
                })
            });
            thread::sleep(Duration::from_millis(20));
            let start = Instant::now();
            let mut waits = Vec::new();
            while start.elapsed() < Duration::from_secs(2) {
                let t = Instant::now();
                run(&mut s, short);
                waits.push(t.elapsed().as_secs_f64() * 1000.0);
            }
            stop.store(true, Ordering::Relaxed);
            let times = beside.map(|b| b.join().unwrap()).unwrap_or_default();
            waits.sort_by(f64::total_cmp);
            let long_time =
                times.iter().sum::<Duration>().as_secs_f64() * 1000.0 / times.len().max(1) as f64;
            println!(
                "beside {name:8} {kind}: {:6} done, median {:7.2} ms, longest {:7.1} ms; the \
                 long one took {long_time:.0} ms",
                waits.len(),
                waits[waits.len() / 2],
                waits[waits.len() - 1],
            );
        }
    }
    drop(s);
    engine.close().unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}
