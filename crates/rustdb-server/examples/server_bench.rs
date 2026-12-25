//! What the server costs, compared with sessions in one program
//! (docs/phase9/BENCHMARKS.md):
//!
//! ```text
//! cargo run --release -p rustdb-server --example server_bench
//! ```

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use rustdb_execution::{Engine, Session, StatementResult};
use rustdb_protocol::{Client, Login};
use rustdb_server::{Config, Server};

const ROWS: usize = 100_000;

type Run = Box<dyn FnMut(&str) + Send>;

fn check(results: Vec<rustdb_common::Result<StatementResult>>) {
    for result in results {
        result.unwrap();
    }
}

/// `(statements per second, median, 99th percentile and longest, in ms)` of `clients`
/// each running statements one after the other.
fn load(clients: usize, connect: &dyn Fn() -> Run, sql: fn(usize) -> String) -> [f64; 4] {
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let threads: Vec<_> = (0..clients)
        .map(|c| {
            let (mut run, stop, tx) = (connect(), Arc::clone(&stop), tx.clone());
            thread::spawn(move || {
                let (mut times, mut i) = (Vec::new(), c * 37);
                while !stop.load(Ordering::Relaxed) {
                    let sql = sql(i);
                    let start = Instant::now();
                    run(&sql);
                    times.push(start.elapsed().as_secs_f64() * 1e3);
                    i += 7919;
                }
                tx.send(times).unwrap();
            })
        })
        .collect();
    let time = Duration::from_millis(2500);
    thread::sleep(time);
    stop.store(true, Ordering::Relaxed);
    for t in threads {
        t.join().unwrap();
    }
    drop(tx);
    let mut times: Vec<f64> = rx.iter().flatten().collect();
    times.sort_by(f64::total_cmp);
    let n = times.len();
    [
        n as f64 / time.as_secs_f64(),
        times[n / 2],
        times[n * 99 / 100],
        times[n - 1],
    ]
}

fn main() {
    let dir = std::env::temp_dir().join(format!("rustdb-server-bench-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    bench(&dir);
    std::fs::remove_dir_all(&dir).unwrap();
}

fn bench(dir: &Path) {
    let engine = Engine::create(dir.join("bench.rdb")).unwrap();
    let mut session = Session::connect(&engine);
    check(session.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER, n TEXT); BEGIN"));
    for start in (0..ROWS).step_by(500) {
        let rows: Vec<String> = (start..start + 500)
            .map(|i| format!("({i}, {}, 'some text for a row')", i % 500))
            .collect();
        check(session.execute(&format!("INSERT INTO t VALUES {}", rows.join(","))));
    }
    check(session.execute("COMMIT; ANALYZE"));
    drop(session);
    let config = Config {
        address: "127.0.0.1:0".parse().unwrap(),
        max_connections: 300,
        ..Config::default()
    };
    let server = Server::start(engine.clone(), config).unwrap();
    let address = server.address().to_string();
    let here = || -> Run {
        let mut session = Session::connect(&engine);
        Box::new(move |sql| check(session.execute(sql)))
    };
    let there = || -> Run {
        let mut client = Client::connect(&address, &Login::default()).unwrap();
        Box::new(move |sql| check(client.execute(sql).unwrap()))
    };

    let lookup = |i: usize| format!("SELECT * FROM t WHERE id = {}", i % ROWS);
    let update = |i: usize| format!("UPDATE t SET v = {} WHERE id = {}", i % 900, i % ROWS);
    println!("| Statement | Clients | Where | Per second | Median ms | 99% ms | Longest ms |");
    println!("|---|---:|---|---:|---:|---:|---:|");
    for (name, sql, clients) in [
        ("lookup", lookup as fn(usize) -> String, 1),
        ("lookup", lookup, 16),
        ("lookup", lookup, 200),
        ("update", update, 1),
        ("update", update, 16),
    ] {
        for (place, connect) in [
            ("one program", &here as &dyn Fn() -> Run),
            ("server", &there),
        ] {
            let [rate, median, most, longest] = load(clients, connect, sql);
            println!(
                "| {name} | {clients} | {place} | {rate:.0} | {median:.2} | {most:.2} | {longest:.1} |"
            );
        }
    }
    let time = |run: &mut Run, sql: &str| {
        let mut times: Vec<f64> = (0..7)
            .map(|_| {
                let start = Instant::now();
                run(sql);
                start.elapsed().as_secs_f64() * 1e3
            })
            .collect();
        times.sort_by(f64::total_cmp);
        times[3]
    };
    let all = "SELECT * FROM t";
    println!(
        "\nall {ROWS} rows: one program {:.0} ms, server {:.0} ms",
        time(&mut here(), all),
        time(&mut there(), all)
    );
    let start = Instant::now();
    for _ in 0..200 {
        drop(there());
    }
    println!(
        "connecting: {:.2} ms",
        start.elapsed().as_secs_f64() * 1e3 / 200.0
    );
    // A lookup beside a client that repeats a full scan.
    let stop = Arc::new(AtomicBool::new(false));
    let scan = "SELECT COUNT(*) FROM t WHERE v + 1 = 0";
    let alone = time(&mut there(), scan);
    let (mut run, stopping) = (there(), Arc::clone(&stop));
    let scanning = thread::spawn(move || {
        while !stopping.load(Ordering::Relaxed) {
            run(scan);
        }
    });
    let [_, median, most, longest] = load(1, &there, lookup);
    stop.store(true, Ordering::Relaxed);
    scanning.join().unwrap();
    println!(
        "a lookup beside a scan of {alone:.0} ms: median {median:.1}, 99% {most:.1}, longest \
         {longest:.1} ms"
    );
    server.stop().unwrap();
    engine.close().unwrap();
}
