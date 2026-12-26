//! What a history and a copy cost, and how far a copy is behind (Phase 14).
//! `cargo run --release -p rustdb-server --example copy_bench`, about a minute.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustdb_catalog::{copy_file, restore, Value};
use rustdb_execution::{Engine, StatementResult};
use rustdb_protocol::{Client, Login};
use rustdb_server::{fetch_copy, Config, Follow, Server};
use rustdb_storage::{HistoryOptions, OsFs};

const COMMITS: usize = 1000;
const LOADS: usize = 40;

fn start(engine: Engine, follow: Option<Follow>) -> Server {
    let config = Config {
        address: "127.0.0.1:0".parse().expect("an address"),
        log: Arc::new(|_| {}),
        follow,
        ..Config::default()
    };
    Server::start(engine, config).expect("a server")
}

fn connect(server: &Server) -> Client {
    Client::connect(&server.address().to_string(), &Login::default()).expect("a client")
}

fn run(client: &mut Client, sql: &str) -> StatementResult {
    let mut results = client.execute(sql).expect("an answer");
    results.pop().expect("a result").expect("no error")
}

fn number(client: &mut Client, sql: &str) -> i64 {
    match run(client, sql) {
        StatementResult::Rows { rows, .. } => match rows[0][0] {
            Value::Integer(n) => n,
            _ => -1,
        },
        _ => -1,
    }
}

fn milliseconds(mut times: Vec<Duration>) -> String {
    times.sort();
    let ms = |t: Duration| t.as_secs_f64() * 1000.0;
    format!(
        "median {:.2} ms, 99 of 100 below {:.2} ms, longest {:.1} ms",
        ms(times[times.len() / 2]),
        ms(times[times.len() * 99 / 100]),
        ms(times[times.len() - 1])
    )
}

fn size(dir: &Path) -> f64 {
    let files = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let bytes: u64 = files.map(|f| f.metadata().map_or(0, |m| m.len())).sum();
    bytes as f64 / 1e6
}

fn measure(dir: &Path, name: &str, with_history: bool, with_copy: bool) {
    let file = |end: &str| -> PathBuf { dir.join(format!("{name}{end}")) };
    println!("\n{name}");
    drop(Engine::create(file(".rdb")).expect("a database"));
    let history = file("-history");
    let engine = if with_history {
        let options = HistoryOptions::new(&history, Duration::from_secs(86_400));
        Engine::open_with_history(file(".rdb"), options)
    } else {
        Engine::open(file(".rdb"))
    };
    let main = start(engine.expect("opened"), None);
    let mut client = connect(&main);
    let table = "(id INTEGER PRIMARY KEY, v INTEGER, s TEXT)";
    run(&mut client, &format!("CREATE TABLE t {table}"));
    run(&mut client, "CREATE INDEX by_v ON t (v)");
    let from = Follow {
        address: main.address().to_string(),
        login: Login::default(),
    };
    let copy = with_copy.then(|| {
        fetch_copy(&file("-copy.rdb"), &from).expect("a copy");
        let engine = Engine::open(file("-copy.rdb")).expect("opened");
        start(engine, Some(from.clone()))
    });
    let backup = file("-backup.rdb");
    if with_history && !with_copy {
        // A backup of a copy is one of the main database.
        fetch_copy(&file("-fetched.rdb"), &from).expect("a copy");
        copy_file(&OsFs, &file("-fetched.rdb"), &backup).expect("a backup");
    }

    let begun = Instant::now();
    for part in 0..LOADS {
        let row = |i: usize| format!("({i}, {}, 'name of {i}')", i * 7919 % 20_000);
        let rows: Vec<_> = (part * 500..part * 500 + 500).map(row).collect();
        run(
            &mut client,
            &format!("INSERT INTO t VALUES {}", rows.join(",")),
        );
    }
    let took = begun.elapsed().as_secs_f64();
    println!("  loading 20,000 rows, 500 at a time: {took:.1} s");
    let loaded = size(&history);
    let mut times = Vec::new();
    for n in 0..COMMITS {
        let at = Instant::now();
        let id = n * 7919 % 20_000;
        run(
            &mut client,
            &format!("UPDATE t SET v = {n} WHERE id = {id}"),
        );
        times.push(at.elapsed());
    }
    println!("  one UPDATE per commit: {}", milliseconds(times));
    if with_history {
        println!(
            "  history: {loaded:.1} MB for the load, {:.2} KB per UPDATE",
            (size(&history) - loaded) * 1000.0 / COMMITS as f64
        );
    }
    if let Some(copy) = &copy {
        let mut there = connect(copy);
        let last = format!("SELECT COUNT(*) FROM t WHERE v = {}", COMMITS - 1);
        let at = Instant::now();
        while number(&mut there, &last) != number(&mut client, &last) {
            std::thread::sleep(Duration::from_millis(1));
        }
        println!(
            "  the copy had everything {:.0} ms after the last commit",
            at.elapsed().as_secs_f64() * 1000.0
        );
        // From the confirmed commit to the copy's answer that shows it.
        let mut times = Vec::new();
        for n in 0..500 {
            run(
                &mut client,
                &format!("INSERT INTO t VALUES ({}, -1, 'x')", 200_000 + n),
            );
            let at = Instant::now();
            let look = format!("SELECT COUNT(*) FROM t WHERE id = {}", 200_000 + n);
            while number(&mut there, &look) == 0 {}
            times.push(at.elapsed());
        }
        println!(
            "  a commit is seen on the copy after: {}",
            milliseconds(times)
        );
    }
    drop(client);
    if let Some(copy) = copy {
        copy.stop().expect("stopped");
    }
    main.stop().expect("stopped");
    if with_history && !with_copy {
        let at = Instant::now();
        let target = file("-restored.rdb");
        let report = restore(&OsFs, &backup, &target, &history, None).expect("restored");
        println!(
            "  restoring all {} commits: {:.1} s",
            report.commits,
            at.elapsed().as_secs_f64()
        );
    }
}

fn main() {
    let dir = std::env::temp_dir().join(format!("rustdb-copy-bench-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a folder");
    measure(&dir, "plain", false, false);
    measure(&dir, "with a history", true, false);
    measure(&dir, "with a history and a copy", true, true);
    let _ = std::fs::remove_dir_all(&dir);
}
