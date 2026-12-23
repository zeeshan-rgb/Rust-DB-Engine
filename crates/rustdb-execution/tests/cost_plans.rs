//! Phase 8: which plan is chosen, with and without statistics, and what EXPLAIN and
//! EXPLAIN ANALYZE say about it. That every plan gives the same rows is tested in
//! `forced_plans.rs`.

use std::path::PathBuf;

use rustdb_execution::{Session, StatementResult};

struct Db {
    session: Session,
    file: PathBuf,
}

impl Db {
    fn new(name: &str) -> Db {
        let file = format!("rustdb-cost-{}-{name}.rdb", std::process::id());
        let file = std::env::temp_dir().join(file);
        let _ = std::fs::remove_file(&file);
        let mut session = Session::new();
        session.open(&file).unwrap();
        Db { session, file }
    }

    /// 200 customers, 4,000 orders (20 each), 40 cities, no statistics yet.
    fn shop(name: &str) -> Db {
        let mut db = Db::new(name);
        db.run(
            "CREATE TABLE customers (id INTEGER PRIMARY KEY, city INTEGER);
             CREATE TABLE orders (id INTEGER PRIMARY KEY, customer INTEGER, amount INTEGER);
             CREATE TABLE cities (id INTEGER, name TEXT);
             CREATE INDEX orders_customer ON orders (customer);
             CREATE INDEX orders_amount ON orders (amount);",
        );
        db.insert("customers", 200, |i| format!("({i}, {})", i % 40));
        db.insert("orders", 4_000, |i| {
            format!("({i}, {}, {})", i * 7 % 200, i * 37 % 4_000)
        });
        db.insert("cities", 40, |i| format!("({i}, 'city {i}')"));
        db
    }

    fn analyzed(name: &str) -> Db {
        let mut db = Db::shop(name);
        db.run("ANALYZE");
        db
    }

    fn insert(&mut self, table: &str, n: usize, row: impl Fn(usize) -> String) {
        let rows: Vec<String> = (0..n).map(row).collect();
        for part in rows.chunks(500) {
            self.run(&format!("INSERT INTO {table} VALUES {}", part.join(", ")));
        }
    }

    fn run(&mut self, sql: &str) -> StatementResult {
        let results = self.session.execute(sql);
        let mut results = results
            .into_iter()
            .map(|r| r.unwrap_or_else(|e| panic!("{sql}: {e}")));
        results.next_back().unwrap()
    }

    fn explain(&mut self, sql: &str) -> String {
        match self.run(&format!("EXPLAIN {sql}")) {
            StatementResult::Explain { plan } => plan,
            other => panic!("{other:?}"),
        }
    }

    /// The steps of the plan, without Project and the estimates, joined by ` < `.
    fn steps(&mut self, sql: &str) -> String {
        let plan = self.explain(sql);
        let steps = plan.lines().map(|l| l.split("  (rows").next().unwrap());
        let steps = steps.map(str::trim).filter(|l| !l.starts_with("Project"));
        steps.collect::<Vec<_>>().join(" < ")
    }

    fn count(&mut self, sql: &str) -> usize {
        match self.run(sql) {
            StatementResult::Rows { rows, .. } => rows.len(),
            other => panic!("{other:?}"),
        }
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        let _ = self.session.close();
        let _ = std::fs::remove_file(&self.file);
    }
}

#[test]
fn a_range_uses_the_index_only_when_it_is_narrow() {
    let mut db = Db::shop("range");
    // Without statistics: whenever an index fits, as in Phase 5.
    assert_eq!(
        db.steps("SELECT * FROM orders WHERE amount >= 0"),
        "Filter (#2 >= 0) < IndexScan orders using orders_amount (#2 >= 0)"
    );
    assert!(!db.explain("SELECT * FROM orders").contains("rows"));
    db.run("ANALYZE");
    assert_eq!(
        db.steps("SELECT * FROM orders WHERE amount >= 0"),
        "Filter (#2 >= 0) < Scan orders"
    );
    assert_eq!(
        db.steps("SELECT * FROM orders WHERE amount >= 3990"),
        "Filter (#2 >= 3990) < IndexScan orders using orders_amount (#2 >= 3990)"
    );
    // UPDATE and DELETE find their rows the same way.
    assert_eq!(
        db.steps("DELETE FROM orders WHERE amount < 3990"),
        "Delete orders < Filter (#2 < 3990) < Scan orders"
    );
    assert_eq!(
        db.steps("UPDATE orders SET amount = 1 WHERE amount < 9"),
        "Update orders < Filter (#2 < 9) < IndexScan orders using orders_amount (#2 < 9)"
    );
}

#[test]
fn explain_shows_estimates_close_to_the_truth() {
    let mut db = Db::analyzed("estimates");
    let mut rows = |sql: &str| {
        let plan = db.explain(sql);
        let first = plan.lines().next().unwrap().to_string();
        let at = first.find("(rows ").expect("an estimate") + 6;
        let estimate: f64 = first[at..].split(',').next().unwrap().parse().unwrap();
        (estimate, db.count(sql) as f64)
    };
    for sql in [
        "SELECT * FROM orders",
        "SELECT * FROM orders WHERE id = 77",
        "SELECT * FROM orders WHERE customer = 3",
        "SELECT * FROM orders WHERE amount > 1000 AND amount <= 2000",
        "SELECT * FROM orders WHERE customer IN (1, 2, 3)",
        "SELECT * FROM orders WHERE customer IS NOT NULL",
        "SELECT * FROM orders o JOIN customers c ON o.customer = c.id",
        "SELECT * FROM orders o JOIN customers c ON o.customer = c.id WHERE c.city = 4",
        "SELECT * FROM customers c LEFT JOIN cities t ON t.id = c.city AND t.id < 0",
        "SELECT customer, COUNT(*) FROM orders GROUP BY customer",
        "SELECT * FROM orders ORDER BY amount LIMIT 7",
    ] {
        let (estimate, actual) = rows(sql);
        assert!(
            estimate <= actual * 1.5 + 1.0 && estimate >= actual / 1.5 - 1.0,
            "{sql}: estimated {estimate}, found {actual}"
        );
    }
}

#[test]
fn joins_start_with_the_smallest_side() {
    let mut db = Db::analyzed("order");
    // One customer: look the customer up, then its orders, whatever is written first.
    for from in [
        "orders o JOIN customers c ON o.customer = c.id",
        "customers c JOIN orders o ON o.customer = c.id",
    ] {
        let steps = db.steps(&format!("SELECT * FROM {from} WHERE c.id = 5"));
        assert!(steps.contains("IndexJoin INNER orders using orders_customer"));
        assert!(
            steps.ends_with("customers using customers_pkey (#3 = 5)")
                || steps.ends_with("customers using customers_pkey (#0 = 5)"),
            "{steps}"
        );
    }
    // All of both: read each once.
    let steps = db.steps("SELECT * FROM orders o JOIN customers c ON o.customer = c.id");
    assert!(steps.starts_with("HashJoin INNER"), "{steps}");
    // A LEFT JOIN keeps its sides.
    let steps =
        db.steps("SELECT * FROM orders o LEFT JOIN customers c ON o.customer = c.id AND c.id = 5");
    assert!(steps.starts_with("HashJoin LEFT"), "{steps}");
    assert!(steps.contains("< Scan orders <"), "{steps}");
    // An ON that can fail keeps the written order: the rows it sees must not change.
    let steps = db.steps(
        "SELECT * FROM orders o JOIN customers c ON o.customer = c.id AND 9 / c.id = 1 \
         WHERE c.id = 5",
    );
    assert!(
        steps.contains("Scan orders") && !steps.contains("IndexJoin INNER orders"),
        "{steps}"
    );
}

#[test]
fn without_statistics_an_index_join_needs_a_single_left_row() {
    let mut db = Db::shop("rules");
    let join = "FROM customers c JOIN orders o ON o.customer = c.id";
    assert_eq!(
        db.steps(&format!("SELECT * {join} WHERE c.id = 5")),
        "Filter (#0 = 5) < IndexJoin INNER orders using orders_customer (#3 = #0) on (#3 = #0) \
         < Filter (#0 = 5) < IndexScan customers using customers_pkey (#0 = 5)"
    );
    let steps = db.steps(&format!("SELECT * {join} WHERE c.city = 5"));
    assert!(steps.contains("HashJoin"), "{steps}");
}

#[test]
fn order_by_reads_an_index_when_that_pays() {
    let mut db = Db::shop("sorted");
    for analyzed in [false, true] {
        if analyzed {
            db.run("ANALYZE");
        }
        assert_eq!(
            db.steps("SELECT * FROM orders ORDER BY amount LIMIT 3"),
            "Limit 3 < IndexScan orders using orders_amount"
        );
        assert_eq!(
            db.steps("SELECT * FROM orders ORDER BY amount DESC LIMIT 3"),
            "Limit 3 < IndexScan orders using orders_amount backwards"
        );
        // Other keys, or more than one direction, are sorted.
        assert_eq!(
            db.steps("SELECT * FROM orders ORDER BY amount, id DESC LIMIT 3"),
            "TopN 3 by #2, #0 DESC < Scan orders"
        );
        // All rows: a sort costs less than 4,000 lookups.
        assert_eq!(
            db.steps("SELECT * FROM orders ORDER BY amount"),
            "Sort #2 < Scan orders"
        );
    }
    // A column with an equality has one value and does not count.
    db.run("CREATE INDEX oca ON orders (customer, amount); ANALYZE");
    assert_eq!(
        db.steps("SELECT * FROM orders WHERE customer = 3 ORDER BY customer, amount DESC LIMIT 2"),
        "Limit 2 < Filter (#1 = 3) < IndexScan orders using oca (#1 = 3) backwards"
    );
    // The order of the first table lasts through the joins.
    let steps = db.steps(
        "SELECT * FROM orders o JOIN customers c ON c.id = o.customer ORDER BY o.amount LIMIT 2",
    );
    assert!(!steps.contains("TopN"), "{steps}");
    assert!(
        steps.ends_with("IndexScan orders using orders_amount"),
        "{steps}"
    );
}

#[test]
fn min_and_max_read_the_ends_of_an_index() {
    let mut db = Db::shop("ends");
    assert_eq!(
        db.steps("SELECT MAX(amount), MIN(id), MIN(amount) FROM orders HAVING MIN(id) = 0"),
        "Filter (#1 = 0) < IndexEnds orders MAX(#2) using orders_amount, \
         MIN(#0) using orders_pkey, MIN(#2) using orders_amount"
    );
    // Everything else reads the table.
    for sql in [
        "SELECT MIN(amount), COUNT(*) FROM orders",
        "SELECT MIN(amount) FROM orders WHERE id > 5",
        "SELECT MIN(amount) FROM orders GROUP BY customer",
        "SELECT MIN(name) FROM cities",
        "SELECT MIN(amount + 1) FROM orders",
    ] {
        assert!(db.steps(sql).contains("Aggregate"), "{sql}");
    }
    // NULLs come first in an index, and neither MIN nor MAX sees them.
    db.run("CREATE TABLE n (x INTEGER); CREATE INDEX nx ON n (x);");
    let ends = "SELECT MIN(x), MAX(x) FROM n";
    let rows = |db: &mut Db| match db.run(ends) {
        StatementResult::Rows { rows, .. } => format!("{rows:?}"),
        other => panic!("{other:?}"),
    };
    assert!(db.steps(ends).contains("IndexEnds"));
    assert_eq!(rows(&mut db), "[[Null, Null]]");
    db.run("INSERT INTO n VALUES (NULL), (NULL)");
    assert_eq!(rows(&mut db), "[[Null, Null]]");
    db.run("INSERT INTO n VALUES (7), (-2), (NULL)");
    assert_eq!(rows(&mut db), "[[Integer(-2), Integer(7)]]");
}

/// Without the times, which are different every run.
fn untimed(plan: &str) -> Vec<String> {
    let line = |l: &str| match (l.find("(actual rows"), l.find(" ms")) {
        (Some(from), Some(to)) => {
            let comma = l[from..].find(',').unwrap() + from;
            format!("{}{}", &l[from..comma], &l[to + 3..])
        }
        _ => l.trim().to_string(),
    };
    plan.lines().map(line).collect()
}

#[test]
fn explain_analyze_runs_the_query_and_counts() {
    let mut db = Db::analyzed("measured");
    let plan = |db: &mut Db, sql: &str| match db.run(&format!("EXPLAIN ANALYZE {sql}")) {
        StatementResult::Explain { plan } => plan,
        other => panic!("{other:?}"),
    };
    let text = plan(
        &mut db,
        "SELECT * FROM orders WHERE amount < 3 AND customer < 200",
    );
    assert_eq!(
        untimed(&text),
        [
            "(actual rows 3)",
            "(actual rows 3)",
            "(actual rows 3)",
            "3 rows"
        ],
        "{text}"
    );
    assert!(text.contains("(rows ") && text.contains(" ms)"), "{text}");
    // A NULL in an IN list is not looked up: it would find the NULLs of the index.
    db.run("CREATE TABLE n (x INTEGER); CREATE INDEX nx ON n (x)");
    db.run("INSERT INTO n VALUES (7), (NULL), (NULL)");
    let text = plan(&mut db, "SELECT x FROM n WHERE x IN (7, NULL)");
    assert!(text.contains("IndexScan n using nx"), "{text}");
    assert_eq!(untimed(&text)[2], "(actual rows 1)", "{text}");
    // One run of the subquery per customer; LIMIT stops the scan early.
    let text = plan(
        &mut db,
        "SELECT id FROM customers c WHERE EXISTS (SELECT 1 FROM orders o WHERE \
         o.customer = c.id AND o.amount < 0) OR c.id < 2 LIMIT 1",
    );
    let lines = untimed(&text);
    assert_eq!(lines[0], "(actual rows 1)", "{text}");
    assert_eq!(lines[3], "(actual rows 1)", "{text}");
    assert_eq!(lines[4], "$1 (correlated: runs per row)", "{text}");
    assert_eq!(lines[5], "(actual rows 0)", "{text}");
    // A subquery that is not needed does not run.
    let text = plan(
        &mut db,
        "SELECT id FROM cities WHERE id < 0 AND id IN (SELECT city FROM customers)",
    );
    assert_eq!(text.matches("(never run)").count(), 2, "{text}");
    assert!(text.ends_with("\n0 rows\n"), "{text}");
    // Nothing is changed by looking at a plan.
    let refused = db.session.execute("EXPLAIN ANALYZE DELETE FROM cities");
    assert!(refused[0].is_err());
    assert_eq!(db.count("SELECT * FROM cities"), 40);
}

/// Decision D6: no plan makes a query fail that works without the optimizer.
#[test]
fn conditions_that_can_fail_come_last() {
    let mut db = Db::new("errors");
    db.run(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER);
         CREATE INDEX tb ON t (b);
         INSERT INTO t VALUES (1, 0, 5), (2, 0, 6), (3, 2, 7);",
    );
    let few_rows_so_a_scan = "SELECT id FROM t WHERE 4 / a = 2 AND id = 3";
    let two_keys_one_in_an_index = "SELECT x.id FROM t x JOIN t y ON 4 / y.a = 2 AND \
        y.id > x.id - 9 AND x.id = y.id AND x.a = y.a AND y.a > 0";
    let value_that_can_fail = "SELECT id FROM t WHERE 4 / a = 2 AND id = 1 + 2";
    for analyzed in [false, true] {
        if analyzed {
            db.run("ANALYZE");
            assert_eq!(
                db.steps(few_rows_so_a_scan),
                "Filter ((#0 = 3) AND ((4 / #1) = 2)) < Scan t"
            );
        }
        for sql in [
            few_rows_so_a_scan,
            two_keys_one_in_an_index,
            value_that_can_fail,
        ] {
            assert_eq!(db.count(sql), 1, "{sql}");
        }
        assert!(db
            .steps(value_that_can_fail)
            .contains("IndexScan t using t_pkey"));
        // Without a condition that keeps the 0 away it still fails.
        assert!(db.session.execute("SELECT id FROM t WHERE 4 / a = 2")[0].is_err());
    }
}

/// WHERE sees the NULLs of a LEFT JOIN. Tested while the table is read, `IS NULL` would
/// drop the matches, and then keep the padded rows it made itself.
#[test]
fn where_on_a_left_joined_table_waits_for_the_join() {
    let mut db = Db::shop("padded");
    for analyzed in [false, true] {
        if analyzed {
            db.run("ANALYZE");
        }
        let join = "FROM customers c LEFT JOIN orders o ON o.customer = c.id";
        // Every customer has 20 orders, none without an amount.
        assert_eq!(
            db.count(&format!("SELECT * {join} WHERE o.amount IS NULL")),
            0
        );
        // In ON the same condition does belong to the table.
        assert_eq!(
            db.count(&format!("SELECT * {join} AND o.amount IS NULL")),
            200
        );
    }
}

#[test]
fn many_tables_are_planned_quickly() {
    let mut db = Db::analyzed("many");
    for tables in [8, 14] {
        let mut from = "customers c0".to_string();
        for i in 1..tables {
            from += &format!(" JOIN customers c{i} ON c{i}.id = c{}.id", i - 1);
        }
        let sql = format!("SELECT c0.id FROM {from} WHERE c{}.id = 7", tables - 1);
        let begin = std::time::Instant::now();
        assert_eq!(db.count(&sql), 1);
        assert!(
            begin.elapsed().as_secs() < 5,
            "{tables}: {:?}",
            begin.elapsed()
        );
        println!("{tables} tables: {:?}", begin.elapsed());
        assert_eq!(db.steps(&sql).matches("IndexJoin").count(), tables - 1);
    }
}
