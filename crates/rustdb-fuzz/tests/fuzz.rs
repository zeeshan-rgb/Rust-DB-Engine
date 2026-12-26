//! Runs every target on changed good input, a second each; `RUSTDB_FUZZ=60` makes it a
//! minute, and `RUSTDB_SEED` chooses other changes. Input that fails is printed.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

use rustdb_fuzz::mutate::{self, Rng};
use rustdb_fuzz::{seeds, TARGETS};

fn run(name: &str) {
    let number = |name: &str| std::env::var(name).ok().and_then(|n| n.parse::<u64>().ok());
    let time = Duration::from_secs(number("RUSTDB_FUZZ").unwrap_or(1));
    let (_, target) = TARGETS.iter().find(|(n, _)| *n == name).unwrap();
    let seeds = seeds(name);
    seeds.iter().for_each(|seed| target(seed));
    let mut rng = Rng(number("RUSTDB_SEED").unwrap_or(14) * 7919 + name.len() as u64);
    let start = Instant::now();
    let (mut runs, mut failed, mut slowest) = (0u64, 0, Duration::ZERO);
    while start.elapsed() < time {
        let data = match name {
            "sql" => mutate::sql(&mut rng, &seeds),
            _ => mutate::bytes(&mut rng, &seeds),
        };
        let since = Instant::now();
        if catch_unwind(AssertUnwindSafe(|| target(&data))).is_err() {
            failed += 1;
            let shown = String::from_utf8_lossy(&data);
            println!(
                "FAILED INPUT of {name}: {:?}",
                shown.chars().take(600).collect::<String>()
            );
            println!("BYTES: {:?}", &data[..data.len().min(120)]);
            if failed >= 5 {
                break;
            }
        }
        slowest = slowest.max(since.elapsed());
        runs += 1;
    }
    println!("{name}: {runs} inputs, slowest {slowest:?}, {failed} failed");
    assert_eq!(failed, 0);
    assert!(slowest < Duration::from_secs(20), "it hung for {slowest:?}");
}

#[test]
fn sql() {
    run("sql");
}

#[test]
fn protocol() {
    run("protocol");
}

#[test]
fn web() {
    run("web");
}

#[test]
fn json() {
    run("json");
}

#[test]
fn database() {
    run("database");
}

#[test]
fn log() {
    run("log");
}

#[test]
fn history() {
    run("history");
}
