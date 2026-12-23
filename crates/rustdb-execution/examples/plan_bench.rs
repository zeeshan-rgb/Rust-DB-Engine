//! Benchmark of the optimizer (Phase 8): `cargo run --release -p rustdb-execution
//! --example plan_bench`. Results: docs/phase8/BENCHMARKS.md.
//!
//! Part 1 times each kind of step alone. The constants in `src/cost.rs` are these times
//! divided by the time a table scan needs for a row.
//!
//! Part 2 runs queries with the chosen plan, with the plans of Phase 7, and with many
//! plans drawn at random, and compares the chosen plan with the fastest one found.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use rustdb_catalog::{Database, Value};
use rustdb_common::Result;
use rustdb_execution::binder::{JoinKind, SortKey};
use rustdb_execution::expr::{BoundExpr, Env};
use rustdb_execution::planner::{estimate, Limit};
use rustdb_execution::{
    bind, execute, executor, plan_select_with, BoundStatement, IndexRange, JoinMethod, Optimizer,
    Plan,
};
use rustdb_sql::BinaryOp;

/// Different plans timed per query, at most.
const MOST_PLANS: usize = 40;

fn run(db: &mut Database, sql: &str) -> Result<()> {
    for statement in rustdb_sql::parse(sql)? {
        let bound = bind(&statement, db)?;
        execute(&bound, db)?;
    }
    Ok(())
}

/// The numbers 0 to n - 1, scattered.
fn scattered(n: u64) -> impl Iterator<Item = u64> {
    (0..n).map(move |i| (i * 7919 + 13) % n)
}

fn load(db: &mut Database, table: &str, rows: impl Iterator<Item = String>) -> Result<()> {
    run(db, "BEGIN")?;
    let rows: Vec<String> = rows.collect();
    for part in rows.chunks(500) {
        run(
            db,
            &format!("INSERT INTO {table} VALUES {}", part.join(", ")),
        )?;
    }
    run(db, "COMMIT")
}

fn fill(db: &mut Database) -> Result<()> {
    run(
        db,
        "CREATE TABLE customers (id INTEGER, city TEXT, vip BOOLEAN);
         CREATE TABLE products (id INTEGER, kind INTEGER, name TEXT);
         CREATE TABLE orders (id INTEGER, customer INTEGER, amount INTEGER, note TEXT);
         CREATE TABLE items (id INTEGER, order_id INTEGER, product INTEGER, quantity INTEGER);
         CREATE TABLE wide (id INTEGER, filler TEXT);
         CREATE TABLE small (id INTEGER, other INTEGER, note TEXT);",
    )?;
    load(
        db,
        "customers",
        scattered(1_000).map(|i| format!("({i}, 'city {}', {})", i % 50, i % 20 == 0)),
    )?;
    load(
        db,
        "products",
        scattered(500).map(|i| format!("({i}, {}, 'product {i}')", i % 10)),
    )?;
    load(
        db,
        "orders",
        (0..50_000u64).map(|i| {
            let (customer, amount) = ((i * 7919) % 1_000, (i * 104_729) % 10_000);
            format!("({i}, {customer}, {amount}, 'note for order {i}')")
        }),
    )?;
    load(
        db,
        "items",
        scattered(100_000).map(|i| format!("({i}, {}, {}, {})", i / 2, i % 499, i % 7)),
    )?;
    let filler = "x".repeat(1_800);
    load(db, "wide", (0..2_000).map(|i| format!("({i}, '{filler}')")))?;
    load(
        db,
        "small",
        scattered(5_000).map(|i| format!("({i}, {}, 'note for order {i}')", i / 5)),
    )?;
    run(
        db,
        "CREATE UNIQUE INDEX customers_id ON customers (id);
         CREATE INDEX customers_city ON customers (city);
         CREATE UNIQUE INDEX products_id ON products (id);
         CREATE INDEX products_kind ON products (kind);
         CREATE UNIQUE INDEX orders_id ON orders (id);
         CREATE INDEX orders_customer ON orders (customer, amount);
         CREATE INDEX orders_amount ON orders (amount);
         CREATE UNIQUE INDEX items_id ON items (id);
         CREATE INDEX items_order ON items (order_id);
         CREATE INDEX items_product ON items (product);
         CREATE UNIQUE INDEX small_id ON small (id);
         CREATE INDEX small_other ON small (other);
         ANALYZE;",
    )
}

/// Runs a plan to its end; `None` if it takes longer than `limit`.
fn time(db: &mut Database, plan: &Plan, limit: Duration) -> Result<Option<(Duration, u64)>> {
    let begin = Instant::now();
    let mut env = Env::new(db);
    let mut op = executor::start(plan, env.db()?)?;
    let mut rows = 0;
    while op.next(&mut env)?.is_some() {
        rows += 1;
        if rows % 64 == 0 && begin.elapsed() > limit {
            return Ok(None);
        }
    }
    Ok(Some((begin.elapsed(), rows)))
}

/// The fastest of several runs, in microseconds: the least disturbed one.
fn micros(db: &mut Database, plan: &Plan, runs: usize) -> Result<f64> {
    let mut best = f64::MAX;
    for _ in 0..runs {
        let (took, _) = time(db, plan, Duration::MAX)?.expect("no limit");
        best = best.min(took.as_secs_f64() * 1e6);
    }
    Ok(best)
}

fn scan(table: &str) -> Plan {
    Plan::Scan {
        table: table.into(),
    }
}

fn index_scan(table: &str, index: &str, below: Option<i64>) -> Plan {
    Plan::IndexScan {
        table: table.into(),
        range: IndexRange {
            index: index.into(),
            next: below.map(|_| 0),
            upper: below.map(|v| Limit {
                value: BoundExpr::Literal(Value::Integer(v)),
                inclusive: false,
            }),
            ..IndexRange::default()
        },
        backwards: false,
    }
}

fn equal(a: usize, b: usize) -> BoundExpr {
    BoundExpr::Binary {
        op: BinaryOp::Eq,
        left: Box::new(BoundExpr::Column(a)),
        right: Box::new(BoundExpr::Column(b)),
    }
}

fn join(left: Plan, on: BoundExpr, offset: usize, width: usize, method: JoinMethod) -> Plan {
    Plan::Join {
        left: Box::new(left),
        left_offset: 0,
        kind: JoinKind::Inner,
        on: Some(on),
        offset,
        width,
        method,
    }
}

fn steps(db: &mut Database) -> Result<()> {
    let pages =
        |table: &str| -> Result<f64> { Ok(db.statistics(table)?.expect("analyzed").pages as f64) };
    let (orders_pages, wide_pages, items_pages) =
        (pages("orders")?, pages("wide")?, pages("items")?);
    let small = || Box::new(scan("small"));
    let keys = vec![SortKey {
        expr: BoundExpr::Column(0),
        descending: false,
    }];
    let hash = |left: &str, right: &str| {
        let right = Box::new(scan(right));
        let keys = vec![(0, 3)];
        join(
            scan(left),
            equal(0, 3),
            3,
            3,
            JoinMethod::Hash { right, keys },
        )
    };
    let lookup = JoinMethod::Index {
        table: "small".into(),
        lookup: Box::new(IndexRange {
            index: "small_id".into(),
            equal: vec![(0, BoundExpr::Column(0))],
            ..IndexRange::default()
        }),
        filter: None,
    };
    let plans = [
        ("orders", scan("orders")),
        ("wide", scan("wide")),
        ("small", scan("small")),
        ("customers", scan("customers")),
        ("products", scan("products")),
        // `orders` is stored in id order, `small` scattered but within the cache,
        // `items` scattered over more pages than the cache has.
        ("in order", index_scan("orders", "orders_id", Some(5_000))),
        ("in memory", index_scan("small", "small_id", None)),
        ("from file", index_scan("items", "items_id", Some(5_000))),
        // Steps on top of a scan of `small`.
        (
            "filter",
            Plan::Filter {
                input: small(),
                predicate: equal(0, 1),
            },
        ),
        (
            "project",
            Plan::Project {
                input: small(),
                columns: (0..3).map(BoundExpr::Column).collect(),
            },
        ),
        (
            "group",
            Plan::Aggregate {
                input: small(),
                keys: vec![1],
                aggregates: Vec::new(),
            },
        ),
        (
            "sort",
            Plan::Sort {
                input: small(),
                keys: keys.clone(),
            },
        ),
        (
            "top",
            Plan::TopN {
                input: small(),
                keys,
                limit: 10,
            },
        ),
        // `small` with itself: every row matches one row.
        ("lookups", join(scan("small"), equal(0, 3), 3, 3, lookup)),
        ("build", hash("customers", "small")),
        ("probe", hash("small", "customers")),
        // 1,000 x 500 pairs.
        (
            "pairs",
            join(
                scan("customers"),
                equal(0, 3),
                3,
                3,
                JoinMethod::NestedLoop {
                    right: Box::new(scan("products")),
                },
            ),
        ),
    ];
    // In rounds, so that a slow moment of the machine does not hit one step only.
    let mut best: BTreeMap<&str, f64> = BTreeMap::new();
    for _ in 0..12 {
        for (name, plan) in &plans {
            let us = micros(db, plan, 2)?;
            let to = best.entry(name).or_insert(f64::MAX);
            *to = to.min(us);
        }
    }
    let t = |name: &str| best[name];

    // Two tables, two unknowns: many rows on few pages, few rows on many pages.
    let part = 2_000.0 / 50_000.0;
    let page = (t("wide") - t("orders") * part) / (wide_pages - orders_pages * part);
    let row = (t("orders") - orders_pages * page) / 50_000.0;
    let n: f64 = 5_000.0;
    let on_small = |name: &str| (t(name) - t("small")) / n;
    let (in_order, in_memory) = (t("in order") / n, t("in memory") / n);
    let pair = (t("pairs") - t("customers") - t("products")) / 500_000.0;
    // build = 5000 b + 1000 p + 1000 pair; probe = 1000 b + 5000 p + 1000 pair
    let both = t("customers") + t("small") + 1_000.0 * pair;
    let (x, y) = (t("build") - both, t("probe") - both);
    let build = (5.0 * x - y) / 24_000.0;
    let out = [
        ("SCAN_ROW", row),
        ("SCAN_PAGE", page),
        ("LOOKUP", on_small("lookups") - in_memory - pair),
        ("INDEX_ROW", in_order),
        ("PAGE_IN_MEMORY", in_memory - in_order),
        (
            "PAGE_FROM_FILE",
            (t("from file") / n - in_memory) / (1.0 - 256.0 / items_pages),
        ),
        ("TEST", on_small("filter")),
        ("HASH_BUILD", build),
        ("HASH_PROBE", (y - 1_000.0 * build) / n),
        ("PAIR", pair),
        ("GROUP", on_small("group")),
        ("SORT", on_small("sort") / n.log2()),
        ("TOP", on_small("top")),
        ("PROJECT", on_small("project")),
    ];
    println!("step             microseconds   in scanned rows");
    for (name, us) in out {
        println!("{name:<16} {us:>12.3} {:>17.2}", us / row);
    }
    Ok(())
}

const QUERIES: [&str; 22] = [
    "SELECT * FROM orders WHERE id = 4242",
    "SELECT * FROM orders WHERE customer = 77",
    "SELECT * FROM orders WHERE id >= 30000 AND id < 30500",
    "SELECT * FROM orders WHERE id >= 25000",
    "SELECT * FROM orders WHERE amount < 50",
    "SELECT * FROM orders WHERE amount < 1000",
    "SELECT * FROM orders WHERE amount >= 0",
    "SELECT * FROM orders WHERE id IN (5, 700, 41000, 9, 12345)",
    "SELECT * FROM items WHERE product = 7",
    "SELECT * FROM orders ORDER BY amount DESC LIMIT 10",
    "SELECT * FROM orders ORDER BY amount LIMIT 5000",
    "SELECT * FROM orders ORDER BY note LIMIT 10",
    "SELECT MIN(amount), MAX(amount) FROM orders",
    "SELECT * FROM orders o JOIN customers c ON o.customer = c.id WHERE c.id = 5",
    "SELECT * FROM orders o JOIN customers c ON o.customer = c.id WHERE c.city = 'city 7'",
    "SELECT * FROM orders o JOIN customers c ON o.customer = c.id",
    "SELECT * FROM items i JOIN orders o ON i.order_id = o.id WHERE o.customer = 9",
    "SELECT c.city, COUNT(*) FROM items i JOIN orders o ON i.order_id = o.id \
     JOIN customers c ON o.customer = c.id JOIN products p ON i.product = p.id \
     WHERE p.kind = 3 AND c.vip GROUP BY c.city",
    "SELECT * FROM products p JOIN items i ON i.product = p.id JOIN orders o \
     ON o.id = i.order_id JOIN customers c ON c.id = o.customer WHERE c.id = 12",
    "SELECT * FROM orders o JOIN items i ON i.order_id = o.id LIMIT 10",
    "SELECT * FROM orders o JOIN items i ON i.order_id = o.id ORDER BY o.amount LIMIT 10",
    "SELECT * FROM customers c LEFT JOIN orders o ON o.customer = c.id AND o.amount < 100",
];

fn queries(db: &mut Database) -> Result<()> {
    println!("\n chosen ms   best ms  ratio  Phase 7 ms  plans  query");
    let mut worst: f64 = 0.0;
    for sql in QUERIES {
        let statement = rustdb_sql::parse(sql)?.pop().expect("one statement");
        let BoundStatement::Select(select) = bind(&statement, db)? else {
            unreachable!()
        };
        let begin = Instant::now();
        let chosen = plan_select_with(&select, &Optimizer::Auto);
        let planning = begin.elapsed().as_secs_f64() * 1e3;
        // Different plans, by their text.
        let mut plans = BTreeMap::new();
        for seed in 0..150 {
            let plan = plan_select_with(&select, &Optimizer::random(seed));
            plans.insert(plan.to_string(), plan);
        }
        plans.insert(chosen.to_string(), chosen.clone());
        // Nested loops over whole tables can take minutes and are never the best plan
        // when there is a key.
        plans.retain(|text, _| !text.contains("NestedLoop"));
        // A plan gives up its time only between rows, and one that groups has none until
        // the end: leave out those that would run for very long.
        let cost = |plan: &Plan| estimate(&select, plan).expect("analyzed").cost;
        let most = cost(&chosen) * 20.0 + 10_000.0;
        plans.retain(|_, plan| cost(plan) <= most);
        while plans.len() > MOST_PLANS {
            let step = plans.len().div_ceil(plans.len() - MOST_PLANS).max(2);
            let mut i = 0;
            plans.retain(|_, _| {
                i += 1;
                i % step != 0
            });
        }
        // A candidate three times as slow as the chosen plan is not the best one.
        let (first, _) = time(db, &chosen, Duration::MAX)?.expect("no limit");
        let mut limit = first * 3 + Duration::from_millis(2);
        let mut timed = Vec::new();
        for (text, plan) in &plans {
            if let Some((took, _)) = time(db, plan, limit)? {
                limit = limit.min(took * 3 + Duration::from_millis(2));
                timed.push((took, text));
            }
        }
        // Again, for a fair comparison of the fast ones.
        timed.sort();
        timed.truncate(6);
        let mut best = (f64::MAX, String::new());
        for (_, text) in timed {
            let ms = micros(db, &plans[text], 4)? / 1e3;
            if ms < best.0 {
                best = (ms, text.clone());
            }
        }
        let ms = micros(db, &chosen, 4)? / 1e3;
        let off = plan_select_with(&select, &Optimizer::Off);
        let before = match time(db, &off, Duration::from_secs(15))? {
            Some((took, _)) => format!("{:.2}", took.as_secs_f64() * 1e3),
            None => "> 15000".into(),
        };
        let ratio = ms / best.0;
        worst = worst.max(ratio);
        println!(
            "{ms:>10.2} {:>9.2} {ratio:>6.2} {before:>11} {:>6}  {sql}",
            best.0,
            plans.len()
        );
        if planning > 2.0 {
            println!("           planning took {planning:.1} ms");
        }
        if ratio > 1.3 {
            println!("--- chosen\n{chosen}--- best\n{}", best.1);
        }
    }
    println!("worst ratio: {worst:.2}");
    Ok(())
}

fn main() -> Result<()> {
    let file = std::env::temp_dir().join(format!("rustdb-plan-bench-{}.rdb", std::process::id()));
    let mut db = Database::create(&file)?;
    let begin = Instant::now();
    fill(&mut db)?;
    println!("loaded in {:.1} s\n", begin.elapsed().as_secs_f64());
    steps(&mut db)?;
    queries(&mut db)?;
    db.close()?;
    std::fs::remove_file(&file)?;
    std::fs::remove_file(format!("{}-wal", file.display()))?;
    Ok(())
}
