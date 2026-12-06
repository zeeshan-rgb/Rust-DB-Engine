//! Phase 4b part 3: subqueries and IN, end to end through a `Session` against a real
//! database file. Step 3 brings IN lists; step 4 the subqueries themselves.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use rustdb_common::Error;
use rustdb_execution::{Session, StatementResult};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rustdb-subq-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A session on a new database, with `setup` run.
fn session(setup: &str) -> (TempDir, Session) {
    let dir = TempDir::new();
    let mut s = Session::new();
    s.open(dir.0.join("main.rdb")).unwrap();
    ok(&mut s, setup);
    (dir, s)
}

fn ok(s: &mut Session, sql: &str) -> Vec<StatementResult> {
    s.execute(sql)
        .into_iter()
        .map(|r| r.unwrap_or_else(|e| panic!("{sql}: {e}")))
        .collect()
}

fn fails(s: &mut Session, sql: &str) -> Error {
    match s.execute(sql).pop() {
        Some(Err(e)) => e,
        other => panic!("{sql} should fail, got {other:?}"),
    }
}

/// The rows of a SELECT, each value printed as SQL, a row's values joined by ", ".
fn rows(s: &mut Session, sql: &str) -> Vec<String> {
    match ok(s, sql).pop() {
        Some(StatementResult::Rows { rows, .. }) => rows
            .iter()
            .map(|r| {
                r.iter()
                    .map(|v| v.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .collect(),
        other => panic!("{sql}: {other:?}"),
    }
}

fn affected(s: &mut Session, sql: &str) -> u64 {
    match ok(s, sql).pop() {
        Some(StatementResult::Affected { count }) => count,
        other => panic!("{sql}: {other:?}"),
    }
}

const XS: &str = "
    CREATE TABLE t (id INTEGER PRIMARY KEY, x INTEGER, s TEXT, b BOOLEAN);
    INSERT INTO t VALUES (1, 1, 'a', TRUE), (2, NULL, NULL, NULL), (3, 5, 'é', FALSE);";

#[test]
fn in_lists_follow_the_null_rules() {
    let (_dir, mut s) = session(XS);
    // Decision D5, row by row: x = 1, x = NULL, x = 5.
    assert_eq!(
        rows(
            &mut s,
            "SELECT x IN (1, 2), x NOT IN (1, 2), x IN (1, NULL), x NOT IN (1, NULL), \
             x IN (2, NULL), x NOT IN (2, NULL) FROM t ORDER BY id"
        ),
        [
            "TRUE, FALSE, TRUE, FALSE, NULL, NULL",
            "NULL, NULL, NULL, NULL, NULL, NULL",
            "FALSE, TRUE, NULL, NULL, NULL, NULL",
        ]
    );
    // So NOT IN with a NULL in the list keeps no row at all.
    assert!(rows(&mut s, "SELECT id FROM t WHERE x NOT IN (1, NULL)").is_empty());
    assert_eq!(
        rows(&mut s, "SELECT id FROM t WHERE x IN (5, 1)"),
        ["1", "3"]
    );
    assert_eq!(rows(&mut s, "SELECT id FROM t WHERE x NOT IN (5)"), ["1"]);
    assert_eq!(
        rows(&mut s, "SELECT id FROM t WHERE x IS NULL OR x IN (5)"),
        ["2", "3"]
    );
}

#[test]
fn in_lists_of_every_type_and_of_expressions() {
    let (_dir, mut s) = session(XS);
    assert_eq!(
        rows(&mut s, "SELECT id FROM t WHERE s IN ('é', 'A')"),
        ["3"]
    );
    assert_eq!(
        rows(&mut s, "SELECT id FROM t WHERE s IN ('A')").len(),
        0,
        "case matters"
    );
    assert_eq!(rows(&mut s, "SELECT id FROM t WHERE b IN (FALSE)"), ["3"]);
    assert_eq!(
        rows(&mut s, "SELECT id FROM t WHERE b NOT IN (FALSE)"),
        ["1"]
    );
    // The values can read the row: 1 IN (1, 5) and 5 IN (3, 7).
    assert_eq!(
        rows(&mut s, "SELECT id, x IN (id, id + 4) FROM t ORDER BY id"),
        ["1, TRUE", "2, NULL", "3, FALSE"]
    );
    // In the select list, under NOT and in ORDER BY through an alias.
    assert_eq!(
        rows(
            &mut s,
            "SELECT id, NOT (x IN (5)) AS small FROM t WHERE x IS NOT NULL ORDER BY small"
        ),
        ["3, FALSE", "1, TRUE"]
    );
}

#[test]
fn in_list_values_are_evaluated_until_one_matches() {
    let (_dir, mut s) = session(XS);
    // For x = 1 the first value matches, so 1 / 0 is never evaluated.
    assert_eq!(
        rows(&mut s, "SELECT id FROM t WHERE id = 1 AND x IN (1, 1 / 0)"),
        ["1"]
    );
    // For x = 5 it is.
    let e = fails(&mut s, "SELECT id FROM t WHERE x IN (1, 1 / 0)");
    assert_eq!(e.to_string(), "invalid input: division by zero: 1 / 0");
    // A NULL x matches nothing, so no value is evaluated for it.
    assert_eq!(
        rows(&mut s, "SELECT id FROM t WHERE id = 2 AND x IN (1 / 0)").len(),
        0
    );
}

#[test]
fn in_lists_in_update_delete_on_and_having() {
    let (_dir, mut s) = session(XS);
    assert_eq!(
        affected(&mut s, "UPDATE t SET s = 'in' WHERE id IN (1, 2)"),
        2
    );
    assert_eq!(
        rows(&mut s, "SELECT s FROM t ORDER BY id"),
        ["'in'", "'in'", "'é'"]
    );
    ok(
        &mut s,
        "CREATE TABLE u (k INTEGER); INSERT INTO u VALUES (1), (3), (3), (4);",
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT t.id, u.k FROM t JOIN u ON u.k IN (t.id, t.x) ORDER BY t.id"
        ),
        ["1, 1", "3, 3", "3, 3"]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT k, COUNT(*) FROM u GROUP BY k HAVING COUNT(*) IN (2, 5)"
        ),
        ["3, 2"]
    );
    assert_eq!(affected(&mut s, "DELETE FROM t WHERE id NOT IN (2)"), 2);
    assert_eq!(rows(&mut s, "SELECT id FROM t"), ["2"]);
}

// ----- Step 4: subqueries run -----

/// Customers and orders. Order 13 has no customer (NULL), order 14 a customer that
/// does not exist (9). cy has no city.
const SHOP: &str = "
    CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, city TEXT, vip BOOLEAN);
    INSERT INTO customers VALUES
        (1, 'ada', 'oslo', FALSE), (2, 'bob', 'lima', FALSE),
        (3, 'cy', NULL, FALSE), (4, 'di', 'oslo', FALSE);
    CREATE TABLE orders (id INTEGER PRIMARY KEY, customer INTEGER, amount INTEGER);
    INSERT INTO orders VALUES
        (10, 1, 500), (11, 1, 700), (12, 2, 50), (13, NULL, 5), (14, 9, 40);";

/// Every table's rows, to show a refused statement changed nothing.
fn snapshot(s: &mut Session) -> Vec<String> {
    let mut all = rows(s, "SELECT * FROM customers ORDER BY id");
    all.extend(rows(s, "SELECT * FROM orders ORDER BY id"));
    all
}

#[test]
fn scalar_subqueries() {
    let (_dir, mut s) = session(SHOP);
    // Orders larger than customer 2's largest.
    assert_eq!(
        rows(
            &mut s,
            "SELECT id, amount FROM orders \
             WHERE amount > (SELECT MAX(amount) FROM orders WHERE customer = 2) ORDER BY id"
        ),
        ["10, 500", "11, 700"]
    );
    // No rows gives NULL; a NULL value is NULL.
    assert_eq!(
        rows(
            &mut s,
            "SELECT (SELECT amount FROM orders WHERE id = 99), \
             (SELECT customer FROM orders WHERE id = 13) FROM customers WHERE id = 1"
        ),
        ["NULL, NULL"]
    );
    // More than one row is an error, found when it happens.
    let e = fails(&mut s, "SELECT (SELECT amount FROM orders) FROM customers");
    assert_eq!(
        e.to_string(),
        "invalid input: a subquery used as a value returned more than one row"
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT (SELECT amount FROM orders WHERE id > 99) FROM customers"
        )
        .len(),
        4
    );
    // Correlated, with ORDER BY and LIMIT inside: each customer's latest order.
    assert_eq!(
        rows(
            &mut s,
            "SELECT c.name, (SELECT o.amount FROM orders o WHERE o.customer = c.id \
             ORDER BY o.id DESC LIMIT 1) AS latest FROM customers c ORDER BY c.id"
        ),
        ["'ada', 700", "'bob', 50", "'cy', NULL", "'di', NULL"]
    );
    // Inside arithmetic, and sorted on through an alias.
    assert_eq!(
        rows(
            &mut s,
            "SELECT c.name, (SELECT COUNT(*) FROM orders o WHERE o.customer = c.id) * 10 AS n \
             FROM customers c ORDER BY n DESC, c.id"
        ),
        ["'ada', 20", "'bob', 10", "'cy', 0", "'di', 0"]
    );
}

#[test]
fn in_and_not_in_subqueries_follow_the_null_rules() {
    let (_dir, mut s) = session(SHOP);
    assert_eq!(
        rows(
            &mut s,
            "SELECT name FROM customers WHERE id IN (SELECT customer FROM orders) ORDER BY id"
        ),
        ["'ada'", "'bob'"]
    );
    // One order has a NULL customer, so NOT IN is never TRUE (design note §5) ...
    assert!(rows(
        &mut s,
        "SELECT name FROM customers WHERE id NOT IN (SELECT customer FROM orders)"
    )
    .is_empty());
    // ... unless the NULLs are left out; NOT EXISTS is the safe form.
    assert_eq!(
        rows(
            &mut s,
            "SELECT name FROM customers WHERE id NOT IN \
             (SELECT customer FROM orders WHERE customer IS NOT NULL) ORDER BY id"
        ),
        ["'cy'", "'di'"]
    );
    // An empty set: IN is FALSE and NOT IN TRUE, even for a NULL x.
    assert_eq!(
        rows(
            &mut s,
            "SELECT id, city IN (SELECT city FROM customers WHERE id = 99), \
             city NOT IN (SELECT city FROM customers WHERE id = 99), \
             city IN (SELECT city FROM customers WHERE id = 1) FROM customers ORDER BY id"
        ),
        [
            "1, FALSE, TRUE, TRUE",
            "2, FALSE, TRUE, FALSE",
            "3, FALSE, TRUE, NULL",
            "4, FALSE, TRUE, TRUE",
        ]
    );
    // Correlated, without and with a NULL in the set.
    assert_eq!(
        rows(
            &mut s,
            "SELECT c.id, \
             c.id IN (SELECT o.customer FROM orders o WHERE o.amount >= c.id * 10), \
             c.id IN (SELECT o.customer FROM orders o WHERE o.amount >= c.id) \
             FROM customers c ORDER BY c.id"
        ),
        [
            "1, TRUE, TRUE",
            "2, TRUE, TRUE",
            "3, FALSE, NULL",
            "4, FALSE, NULL"
        ]
    );
    // Correlated, with a NULL x (cy) and an empty set.
    assert_eq!(
        rows(
            &mut s,
            "SELECT c.id, c.city IN (SELECT k.city FROM customers k WHERE k.id <> c.id), \
             c.city NOT IN (SELECT k.city FROM customers k WHERE k.id <> c.id), \
             c.city IN (SELECT k.city FROM customers k WHERE k.id > c.id + 10) \
             FROM customers c ORDER BY c.id"
        ),
        [
            "1, TRUE, FALSE, FALSE",
            "2, NULL, NULL, FALSE",
            "3, NULL, NULL, FALSE",
            "4, TRUE, FALSE, FALSE"
        ]
    );
}

#[test]
fn exists_and_not_exists() {
    let (_dir, mut s) = session(SHOP);
    assert_eq!(
        rows(
            &mut s,
            "SELECT c.name FROM customers c \
             WHERE NOT EXISTS (SELECT 1 FROM orders o WHERE o.customer = c.id) ORDER BY c.id"
        ),
        ["'cy'", "'di'"]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT COUNT(*) FROM customers WHERE EXISTS (SELECT 1 FROM orders WHERE amount > 600)"
        ),
        ["4"]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT COUNT(*) FROM customers WHERE EXISTS (SELECT * FROM orders WHERE amount > 9999)"
        ),
        ["0"]
    );
    // EXISTS is never NULL, even when the row it finds is all NULL.
    assert_eq!(
        rows(
            &mut s,
            "SELECT EXISTS (SELECT customer FROM orders WHERE customer IS NULL) \
             FROM customers WHERE id = 1"
        ),
        ["TRUE"]
    );
}

#[test]
fn exists_and_scalar_subqueries_stop_reading_early() {
    let (_dir, mut s) = session("CREATE TABLE n (v INTEGER); INSERT INTO n VALUES (1), (2), (3);");
    // The second row would divide by zero: EXISTS never reads it.
    assert_eq!(
        rows(
            &mut s,
            "SELECT EXISTS (SELECT 10 / (2 - v) FROM n) FROM n WHERE v = 1"
        ),
        ["TRUE"]
    );
    // The third row would: a scalar subquery reads two rows, then reports.
    let e = fails(&mut s, "SELECT (SELECT 10 / (3 - v) FROM n) FROM n");
    assert_eq!(
        e.to_string(),
        "invalid input: a subquery used as a value returned more than one row"
    );
    // An IN subquery reads all its rows, so here the error comes through.
    let e = fails(
        &mut s,
        "SELECT v FROM n WHERE v IN (SELECT 10 / (3 - v) FROM n)",
    );
    assert_eq!(e.to_string(), "invalid input: division by zero: 10 / 0");
}

#[test]
fn nested_grouped_and_joined() {
    let (_dir, mut s) = session(SHOP);
    // Two levels out: customers with two orders of different amounts.
    assert_eq!(
        rows(
            &mut s,
            "SELECT c.name FROM customers c WHERE EXISTS (SELECT 1 FROM orders o \
             WHERE o.customer = c.id AND EXISTS \
             (SELECT 1 FROM orders p WHERE p.customer = c.id AND p.amount > o.amount))"
        ),
        ["'ada'"]
    );
    // The middle subquery uses no outer column itself, only through its own subquery:
    // it must still run for each customer, not once.
    assert_eq!(
        rows(
            &mut s,
            "SELECT c.id FROM customers c WHERE EXISTS (SELECT 1 FROM orders o WHERE EXISTS \
             (SELECT 1 FROM customers k WHERE k.id = c.id AND k.id = o.customer)) ORDER BY c.id"
        ),
        ["1", "2"]
    );
    // In HAVING.
    assert_eq!(
        rows(
            &mut s,
            "SELECT customer, SUM(amount) FROM orders WHERE customer IS NOT NULL \
             GROUP BY customer HAVING SUM(amount) > (SELECT amount FROM orders WHERE id = 12) \
             ORDER BY customer"
        ),
        ["1, 1200"]
    );
    // In a grouped select list and HAVING, reading the group's GROUP BY value.
    assert_eq!(
        rows(
            &mut s,
            "SELECT o.customer, (SELECT c.name FROM customers c WHERE c.id = o.customer) AS who, \
             COUNT(*) FROM orders o GROUP BY o.customer ORDER BY o.customer"
        ),
        ["NULL, NULL, 1", "1, 'ada', 2", "2, 'bob', 1", "9, NULL, 1"]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT o.customer FROM orders o GROUP BY o.customer HAVING EXISTS \
             (SELECT 1 FROM customers c WHERE c.id = o.customer AND c.city = 'oslo')"
        ),
        ["1"]
    );
    // A join inside a subquery, and an ON there that reads the outer row.
    assert_eq!(
        rows(
            &mut s,
            "SELECT c.name FROM customers c WHERE c.id IN (SELECT o.customer FROM orders o \
             JOIN customers k ON k.id = o.customer WHERE k.city = 'lima')"
        ),
        ["'bob'"]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT c.name FROM customers c WHERE EXISTS (SELECT 1 FROM orders o \
             JOIN customers k ON k.id = o.customer AND k.id = c.id) ORDER BY c.id"
        ),
        ["'ada'", "'bob'"]
    );
    // A subquery in the WHERE of a join.
    assert_eq!(
        rows(
            &mut s,
            "SELECT c.name, o.amount FROM customers c JOIN orders o ON o.customer = c.id \
             WHERE o.amount = (SELECT MAX(p.amount) FROM orders p WHERE p.customer = c.id) \
             ORDER BY c.id"
        ),
        ["'ada', 700", "'bob', 50"]
    );
}

#[test]
fn update_and_delete_see_the_table_as_before() {
    let (_dir, mut s) = session(SHOP);
    assert_eq!(
        affected(
            &mut s,
            "UPDATE customers SET vip = TRUE WHERE id IN \
             (SELECT customer FROM orders GROUP BY customer HAVING SUM(amount) > 1000)"
        ),
        1
    );
    assert_eq!(rows(&mut s, "SELECT id FROM customers WHERE vip"), ["1"]);
    // Every SET reads the old rows: each customer takes the city the previous one had.
    // Written row by row, customer 2 would read customer 1's new city (NULL).
    assert_eq!(
        affected(
            &mut s,
            "UPDATE customers SET city = \
             (SELECT k.city FROM customers k WHERE k.id = customers.id - 1)"
        ),
        4
    );
    assert_eq!(
        rows(&mut s, "SELECT city FROM customers ORDER BY id"),
        ["NULL", "'oslo'", "'lima'", "NULL"]
    );
    // The subquery runs once, before any write: every amount grows by the old maximum.
    assert_eq!(
        affected(
            &mut s,
            "UPDATE orders SET amount = amount + (SELECT MAX(amount) FROM orders)"
        ),
        5
    );
    assert_eq!(
        rows(&mut s, "SELECT amount FROM orders ORDER BY id"),
        ["1200", "1400", "750", "705", "740"]
    );
    // Only the row that was the smallest when the DELETE started goes.
    assert_eq!(
        affected(
            &mut s,
            "DELETE FROM orders WHERE amount = (SELECT MIN(o.amount) FROM orders o)"
        ),
        1
    );
    // NOT IN: order 14's customer (9) is not a customer; order 13's NULL stays.
    assert_eq!(
        affected(
            &mut s,
            "DELETE FROM orders WHERE customer NOT IN (SELECT id FROM customers)"
        ),
        1
    );
    assert_eq!(
        rows(&mut s, "SELECT id FROM orders ORDER BY id"),
        ["10", "11", "12"]
    );
    // A statement refused while its subqueries run changes nothing.
    let before = snapshot(&mut s);
    let e = fails(
        &mut s,
        "UPDATE customers SET city = (SELECT city FROM customers)",
    );
    assert!(e.to_string().contains("more than one row"), "{e}");
    let e = fails(
        &mut s,
        "DELETE FROM orders WHERE id = (SELECT id FROM orders WHERE amount > 0)",
    );
    assert!(e.to_string().contains("more than one row"), "{e}");
    assert_eq!(snapshot(&mut s), before);
}

#[test]
fn insert_select() {
    let (_dir, mut s) = session(SHOP);
    ok(
        &mut s,
        "CREATE TABLE archive (id INTEGER PRIMARY KEY, customer INTEGER, amount INTEGER);
         CREATE TABLE names (n TEXT NOT NULL, id INTEGER);
         CREATE TABLE seq (n INTEGER);
         INSERT INTO seq VALUES (1), (2);",
    );
    assert_eq!(
        affected(
            &mut s,
            "INSERT INTO archive SELECT * FROM orders WHERE amount < 100"
        ),
        3
    );
    assert_eq!(
        rows(&mut s, "SELECT * FROM archive ORDER BY id"),
        ["12, 2, 50", "13, NULL, 5", "14, 9, 40"]
    );
    // A column list, in another order; unlisted columns are NULL.
    assert_eq!(
        affected(
            &mut s,
            "INSERT INTO names (id, n) SELECT id, name FROM customers WHERE city = 'oslo'"
        ),
        2
    );
    assert_eq!(rows(&mut s, "SELECT * FROM names"), ["'ada', 1", "'di', 4"]);
    assert_eq!(
        affected(&mut s, "INSERT INTO names (n) SELECT 'x' FROM seq"),
        2
    );
    assert_eq!(
        rows(&mut s, "SELECT * FROM names WHERE id IS NULL"),
        ["'x', NULL", "'x', NULL"]
    );
    // From the table itself: every row is read first, so each is copied once.
    assert_eq!(
        affected(&mut s, "INSERT INTO seq SELECT n + 10 FROM seq"),
        2
    );
    assert_eq!(
        affected(&mut s, "INSERT INTO seq SELECT n + 100 FROM seq"),
        4
    );
    assert_eq!(
        rows(&mut s, "SELECT n FROM seq ORDER BY n"),
        ["1", "2", "11", "12", "101", "102", "111", "112"]
    );
    // With grouping and a subquery.
    assert_eq!(
        affected(
            &mut s,
            "INSERT INTO archive SELECT customer + 100, customer, SUM(amount) FROM orders \
             WHERE customer IN (SELECT id FROM customers) GROUP BY customer"
        ),
        2
    );
    assert_eq!(
        rows(&mut s, "SELECT * FROM archive WHERE id > 100 ORDER BY id"),
        ["101, 1, 1200", "102, 2, 50"]
    );

    // Refused rows change nothing.
    let count = |s: &mut Session| rows(s, "SELECT COUNT(*) FROM archive")[0].clone();
    let before = count(&mut s);
    let e = fails(&mut s, "INSERT INTO archive SELECT * FROM orders");
    assert!(matches!(e, Error::Constraint(_)), "{e}");
    assert!(e.to_string().contains("another row already has it"), "{e}");
    let e = fails(
        &mut s,
        "INSERT INTO archive SELECT 500, customer, amount FROM orders",
    );
    assert!(e.to_string().contains("the INSERT gives it twice"), "{e}");
    assert_eq!(count(&mut s), before);
    let e = fails(
        &mut s,
        "INSERT INTO names (n, id) SELECT city, id FROM customers",
    );
    assert!(matches!(e, Error::Constraint(_)), "{e}");
    assert_eq!(rows(&mut s, "SELECT COUNT(*) FROM names"), ["4"]);

    // Checked before any row is read.
    for (sql, message) in [
        (
            "INSERT INTO archive SELECT id, customer FROM orders",
            "invalid input: the SELECT gives 2 columns, but 3 columns are being filled",
        ),
        (
            "INSERT INTO archive SELECT id, name, id FROM customers",
            "invalid input: type error: column archive.customer is INTEGER, but the SELECT's \
             column name is TEXT",
        ),
        (
            "INSERT INTO names (id) SELECT id FROM customers",
            "constraint violated: column names.n cannot be NULL, and the INSERT gives no \
             value for it",
        ),
    ] {
        assert_eq!(fails(&mut s, sql).to_string(), message, "{sql}");
    }
}

/// The deepest subqueries the parser accepts run on a 1 MiB stack (a Windows main
/// thread), in a debug build: 16 levels, each correlated with the one around it.
#[test]
fn the_deepest_subqueries_run_on_a_small_stack() {
    std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(|| {
            let (_dir, mut s) =
                session("CREATE TABLE t (id INTEGER); INSERT INTO t VALUES (1), (2);");
            let levels = rustdb_sql::MAX_SUBQUERY_DEPTH;
            // t0 is the outer query; t1 .. t16 the subqueries, each matching its row to
            // the row around it, the innermost giving 7.
            let mut sql = "SELECT 7 FROM t t16 WHERE t16.id = t15.id".to_string();
            for level in (1..levels).rev() {
                sql = format!(
                    "SELECT ({sql}) FROM t t{level} WHERE t{level}.id = t{}.id",
                    level - 1
                );
            }
            let sql = format!("SELECT t0.id, ({sql}) FROM t t0 ORDER BY t0.id");
            assert_eq!(rows(&mut s, &sql), ["1, 7", "2, 7"]);
            // The same, not correlated: each level runs once.
            let mut sql = "SELECT MAX(id) FROM t".to_string();
            for _ in 1..levels {
                sql = format!("SELECT ({sql}) FROM t LIMIT 1");
            }
            assert_eq!(rows(&mut s, &format!("SELECT ({sql}) FROM t")), ["2", "2"]);
        })
        .unwrap()
        .join()
        .unwrap();
}
