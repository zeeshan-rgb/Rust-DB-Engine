//! What a backup costs the clients of a server (Phase 11):
//! `cargo run --release -p rustdb-server --example backup_bench`. Takes about a minute.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rustdb_catalog::Database;
use rustdb_common::Result;
use rustdb_execution::Engine;
use rustdb_protocol::{Client, Login};
use rustdb_server::{Backups, Config, Server};

const ROWS: i64 = 400_000;
const TIME: Duration = Duration::from_secs(8);

fn main() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("rustdb-backup-bench-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("backups"))?;
    let result = run(&dir);
    std::fs::remove_dir_all(&dir)?;
    result
}

fn run(dir: &Path) -> Result<()> {
    let file = dir.join("bench.rdb");
    let engine = Engine::create(&file)?;
    let mut owner = rustdb_execution::Session::connect(&engine);
    execute(
        &mut owner,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER, s TEXT)",
    )?;
    let text = "x".repeat(200);
    execute(&mut owner, "BEGIN")?;
    for start in (0..ROWS).step_by(1000) {
        let rows: Vec<String> = (start..start + 1000)
            .map(|id| format!("({id}, 0, '{text}')"))
            .collect();
        execute(
            &mut owner,
            &format!("INSERT INTO t VALUES {}", rows.join(", ")),
        )?;
        if start % 100_000 == 0 {
            execute(&mut owner, "COMMIT; BEGIN")?;
        }
    }
    execute(&mut owner, "COMMIT")?;
    drop(owner);
    let size = engine.facts().file_bytes;
    println!("{ROWS} rows, {} MB", size / 1024 / 1024);

    let config = Config {
        address: "127.0.0.1:0".parse().expect("an address"),
        backups: Some(Backups {
            folder: dir.join("backups"),
            every: None,
            keep: None,
        }),
        ..Config::default()
    };
    let server = Server::start(engine, config)?;
    let address = server.address().to_string();
    println!("| Clients | Backup | Statements per second | Median ms | 99% ms | Longest ms |");
    println!("|---|---|---|---|---|---|");
    for (what, readers, writers) in [
        ("4 reading", 4, 0),
        ("3 reading, 1 changing rows", 3, 1),
        ("4 changing rows", 0, 4),
    ] {
        for backup in [false, true] {
            measure(&address, what, readers, writers, backup, dir)?;
        }
    }
    server.stop()?;

    let time = |what: &str, f: &mut dyn FnMut() -> Result<()>| -> Result<()> {
        let start = Instant::now();
        f()?;
        println!("{what}: {:.2} s", start.elapsed().as_secs_f32());
        Ok(())
    };
    let mut n = 0;
    time("rustdb backup, nobody else", &mut || {
        n += 1;
        let target = dir.join(format!("copy{n}.rdb"));
        rustdb_catalog::copy_file(&rustdb_storage::OsFs, &file, &target).map(|_| ())
    })?;
    let mut db = Database::open(&file)?;
    time("rustdb dump, to a file", &mut || {
        let mut out = std::io::BufWriter::new(std::fs::File::create(dir.join("dump.sql"))?);
        db.dump(&mut out)
    })?;
    db.close()?;
    time("rustdb compact, nothing to gain", &mut || {
        let report = Database::compact(&file)?;
        println!("{} -> {} bytes", report.bytes_before, report.bytes_after);
        Ok(())
    })
}

fn execute(session: &mut rustdb_execution::Session, sql: &str) -> Result<()> {
    session
        .execute(sql)
        .into_iter()
        .try_for_each(|r| r.map(|_| ()))
}

fn measure(
    address: &str,
    what: &str,
    readers: usize,
    writers: usize,
    backup: bool,
    dir: &Path,
) -> Result<()> {
    let done = AtomicBool::new(false);
    let mut times: Vec<Duration> = Vec::new();
    let mut backups = Vec::new();
    let mut again = Duration::ZERO;
    thread::scope(|scope| -> Result<()> {
        let clients: Vec<_> = (0..readers + writers)
            .map(|client| {
                let done = &done;
                scope.spawn(move || -> Result<Vec<Duration>> {
                    let mut server = Client::connect(address, &Login::default())?;
                    let mut times = Vec::new();
                    let mut n = client as i64;
                    while !done.load(Ordering::Relaxed) {
                        n = (n * 7_919 + 104_729) % ROWS;
                        let sql = if client < readers {
                            format!("SELECT * FROM t WHERE id = {n}")
                        } else {
                            format!("UPDATE t SET n = n + 1 WHERE id = {n}")
                        };
                        let start = Instant::now();
                        server.execute(&sql)?.pop().expect("one result")?;
                        times.push(start.elapsed());
                    }
                    Ok(times)
                })
            })
            .collect();
        let start = Instant::now();
        let mut admin = Client::connect(address, &Login::default())?;
        let mut result = Ok(());
        while start.elapsed() < TIME && result.is_ok() {
            if backup {
                let start = Instant::now();
                result = admin
                    .execute("BACKUP TO 'bench'")
                    .and_then(|mut r| r.pop().expect("one result"))
                    .map(|_| ());
                backups.push(start.elapsed());
                std::fs::remove_file(dir.join("backups/bench.rdb"))?;
            } else {
                thread::sleep(Duration::from_millis(50));
            }
        }
        again = start.elapsed();
        done.store(true, Ordering::Relaxed);
        for client in clients {
            times.extend(client.join().expect("no panic")?);
        }
        result
    })?;
    times.sort_unstable();
    let ms = |part: f64| {
        let at = ((times.len() - 1) as f64 * part) as usize;
        times[at].as_secs_f64() * 1000.0
    };
    let all: Duration = backups.iter().sum();
    let shown = match backups.len() {
        0 => "none".to_string(),
        n => format!(
            "one after another, {:.1} s each",
            all.as_secs_f32() / n as f32
        ),
    };
    println!(
        "| {what} | {shown} | {:.0} | {:.2} | {:.2} | {:.0} |",
        times.len() as f64 / again.as_secs_f64(),
        ms(0.5),
        ms(0.99),
        ms(1.0)
    );
    Ok(())
}
