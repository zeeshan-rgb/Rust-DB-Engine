//! Phase 4b part 2, step 3: joins end to end, through a `Session` on a real file.
//!
//! The data: orders 13 and 14 have no customer (NULL, and a customer that does not
//! exist), customers 3 and 4 have no orders, and customer 1 has two.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use rustdb_common::Error;
use rustdb_execution::{Session, StatementResult};

struct Db {
    dir: PathBuf,
    s: Session,
}

impl Drop for Db {
    fn drop(&mut self) {
        let _ = self.s.close();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn db() -> Db {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("rustdb-joins-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut s = Session::new();
    s.open(dir.join("j.rdb")).unwrap();
    let mut db = Db { dir, s };
    ok(
        &mut db,
        "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, city TEXT);
         INSERT INTO customers VALUES (1, 'ada', 'oslo'), (2, 'bob', 'lima'),
             (3, 'cy', NULL), (4, 'di', 'oslo');
         CREATE TABLE orders (id INTEGER PRIMARY KEY, customer INTEGER, amount INTEGER);
         INSERT INTO orders VALUES (10, 1, 50), (11, 2, 20), (12, 1, 30), (13, NULL, 99),
             (14, 9, 5);
         CREATE TABLE staff (id INTEGER PRIMARY KEY, name TEXT, boss INTEGER);
         INSERT INTO staff VALUES (1, 'boss', NULL), (2, 'ann', 1), (3, 'cat', 2);
         CREATE TABLE empty (x INTEGER);",
    );
    db
}

fn ok(db: &mut Db, sql: &str) -> Vec<StatementResult> {
    db.s.execute(sql)
        .into_iter()
        .map(|r| r.unwrap_or_else(|e| panic!("{sql}: {e}")))
        .collect()
}

fn fails(db: &mut Db, sql: &str) -> Error {
    match db.s.execute(sql).pop() {
        Some(Err(e)) => e,
        other => panic!("{sql} should fail, got {other:?}"),
    }
}

/// The rows of a SELECT, each value printed as SQL.
fn rows(db: &mut Db, sql: &str) -> Vec<String> {
    match ok(db, sql).pop() {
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

#[test]
fn inner_join_keeps_matching_pairs() {
    let mut db = db();
    assert_eq!(
        rows(
            &mut db,
            "SELECT o.id, c.name, o.amount FROM orders o JOIN customers c \
             ON c.id = o.customer ORDER BY o.id"
        ),
        ["10, 'ada', 50", "11, 'bob', 20", "12, 'ada', 30"]
    );
    // INNER JOIN is the same; the tables the other way round give the same pairs.
    assert_eq!(
        rows(
            &mut db,
            "SELECT o.id, c.name FROM customers c INNER JOIN orders o \
             ON o.customer = c.id ORDER BY o.id"
        ),
        ["10, 'ada'", "11, 'bob'", "12, 'ada'"]
    );
    // Many matches on both sides; NULL keys never match, not even each other.
    assert_eq!(
        rows(
            &mut db,
            "SELECT COUNT(*) FROM orders a JOIN orders b ON a.customer = b.customer"
        ),
        ["6"]
    );
}

#[test]
fn left_join_pads_unmatched_rows_with_null() {
    let mut db = db();
    assert_eq!(
        rows(
            &mut db,
            "SELECT o.id, c.name FROM orders o LEFT JOIN customers c ON c.id = o.customer \
             ORDER BY o.id"
        ),
        [
            "10, 'ada'",
            "11, 'bob'",
            "12, 'ada'",
            "13, NULL",
            "14, NULL"
        ]
    );
    // The padding is NULL even in a NOT NULL column (customers.name).
    assert_eq!(
        rows(
            &mut db,
            "SELECT o.id FROM orders o LEFT OUTER JOIN customers c ON c.id = o.customer \
             WHERE c.name IS NULL ORDER BY o.id"
        ),
        ["13", "14"]
    );
    // Customers with no orders count 0; their SUM is NULL.
    assert_eq!(
        rows(
            &mut db,
            "SELECT c.name, COUNT(o.id) AS n, SUM(o.amount) FROM customers c \
             LEFT JOIN orders o ON o.customer = c.id GROUP BY c.name ORDER BY n DESC, c.name"
        ),
        [
            "'ada', 2, 80",
            "'bob', 1, 20",
            "'cy', 0, NULL",
            "'di', 0, NULL"
        ]
    );
}

#[test]
fn a_condition_in_on_is_not_the_same_as_in_where() {
    // In ON, amount > 25 decides which orders match; customers without one stay.
    let mut db = db();
    assert_eq!(
        rows(
            &mut db,
            "SELECT c.name, o.id FROM customers c LEFT JOIN orders o \
             ON o.customer = c.id AND o.amount > 25 ORDER BY c.id, o.id"
        ),
        [
            "'ada', 10",
            "'ada', 12",
            "'bob', NULL",
            "'cy', NULL",
            "'di', NULL"
        ]
    );
    // In WHERE it runs after the join, and drops the padded rows (NULL > 25 is NULL).
    assert_eq!(
        rows(
            &mut db,
            "SELECT c.name, o.id FROM customers c LEFT JOIN orders o \
             ON o.customer = c.id WHERE o.amount > 25 ORDER BY c.id, o.id"
        ),
        ["'ada', 10", "'ada', 12"]
    );
}

#[test]
fn cross_join_and_empty_tables() {
    let mut db = db();
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM customers CROSS JOIN orders"),
        ["20"]
    );
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM customers CROSS JOIN empty"),
        ["0"]
    );
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM empty JOIN customers ON TRUE"),
        ["0"]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT COUNT(*) FROM empty LEFT JOIN customers ON TRUE"
        ),
        ["0"]
    );
    // An empty right table: LEFT keeps every left row, padded.
    assert_eq!(
        rows(
            &mut db,
            "SELECT c.id, e.x FROM customers c LEFT JOIN empty e ON e.x = c.id ORDER BY c.id"
        ),
        ["1, NULL", "2, NULL", "3, NULL", "4, NULL"]
    );
    // ON that is never TRUE: INNER gives nothing, LEFT pads everything.
    assert!(rows(
        &mut db,
        "SELECT c.id FROM customers c JOIN orders o ON NULL"
    )
    .is_empty());
    assert_eq!(
        rows(
            &mut db,
            "SELECT COUNT(*), COUNT(o.id) FROM customers c LEFT JOIN orders o ON FALSE"
        ),
        ["4, 0"]
    );
}

#[test]
fn self_join_and_three_tables() {
    let mut db = db();
    assert_eq!(
        rows(
            &mut db,
            "SELECT e.name, m.name AS manager FROM staff e LEFT JOIN staff m \
             ON m.id = e.boss ORDER BY e.id"
        ),
        ["'boss', NULL", "'ann', 'boss'", "'cat', 'ann'"]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT o.id, c.name, s.name FROM orders o JOIN customers c ON c.id = o.customer \
             JOIN staff s ON s.id = c.id ORDER BY o.id"
        ),
        ["10, 'ada', 'boss'", "11, 'bob', 'ann'", "12, 'ada', 'boss'"]
    );
    // The second ON can use all three tables.
    assert_eq!(
        rows(
            &mut db,
            "SELECT o.id, s.name FROM orders o LEFT JOIN customers c ON c.id = o.customer \
             LEFT JOIN staff s ON s.id = o.id - 9 AND c.city = 'oslo' ORDER BY o.id"
        ),
        [
            "10, 'boss'",
            "11, NULL",
            "12, 'cat'",
            "13, NULL",
            "14, NULL"
        ]
    );
}

#[test]
fn row_order_star_names_and_limit() {
    let mut db = db();
    // Without ORDER BY (unspecified for users): left rows in scan order, and for each
    // its matches in the right table's scan order.
    assert_eq!(
        rows(
            &mut db,
            "SELECT o.id, c.id FROM orders o CROSS JOIN customers c LIMIT 5"
        ),
        ["10, 1", "10, 2", "10, 3", "10, 4", "11, 1"]
    );
    // `*` gives every column of both tables, so names can repeat.
    match ok(
        &mut db,
        "SELECT * FROM staff a JOIN staff b ON b.id = a.boss",
    )
    .pop()
    {
        Some(StatementResult::Rows { columns, rows }) => {
            assert_eq!(columns, ["id", "name", "boss", "id", "name", "boss"]);
            assert_eq!(rows.len(), 2);
        }
        other => panic!("{other:?}"),
    }
    // ORDER BY and LIMIT over joined rows, by a column of each table.
    assert_eq!(
        rows(
            &mut db,
            "SELECT c.city, o.amount FROM orders o JOIN customers c ON c.id = o.customer \
             ORDER BY c.city DESC, o.amount LIMIT 2"
        ),
        ["'oslo', 30", "'oslo', 50"]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT c.city, SUM(o.amount) AS total FROM orders o JOIN customers c \
             ON c.id = o.customer GROUP BY c.city HAVING SUM(o.amount) > 30 ORDER BY total"
        ),
        ["'oslo', 80"]
    );
}

/// `sql` with each `EQ(x, y)` written as `x = y`, which the planner runs as a hash
/// join, or as `NOT (x <> y)`, which means the same but the planner cannot hash, so
/// it runs as nested loops. `x` and `y` hold no brackets or commas.
fn expand(sql: &str, hash: bool) -> String {
    let mut out = String::new();
    let mut rest = sql;
    while let Some(at) = rest.find("EQ(") {
        out.push_str(&rest[..at]);
        let inner = &rest[at + 3..];
        let close = inner.find(')').unwrap();
        let (x, y) = inner[..close].split_once(", ").unwrap();
        out.push_str(&if hash {
            format!("{x} = {y}")
        } else {
            format!("NOT ({x} <> {y})")
        });
        rest = &inner[close + 1..];
    }
    out.push_str(rest);
    out
}

/// Runs `sql` both ways and checks the rows and their order are the same.
fn same_both_ways(db: &mut Db, sql: &str) -> Vec<String> {
    let hashed = rows(db, &expand(sql, true));
    let looped = rows(db, &expand(sql, false));
    assert_eq!(hashed, looped, "{sql}");
    hashed
}

#[test]
fn hash_join_and_nested_loops_agree() {
    let mut db = db();
    // Without ORDER BY too: the order must match, not only the set of rows.
    for sql in [
        "SELECT o.id, c.name FROM orders o JOIN customers c ON EQ(c.id, o.customer)",
        "SELECT o.id, c.name FROM orders o LEFT JOIN customers c ON EQ(c.id, o.customer)",
        "SELECT c.name, o.id FROM customers c LEFT JOIN orders o ON EQ(o.customer, c.id)",
        "SELECT c.name, o.id FROM customers c LEFT JOIN orders o \
         ON EQ(o.customer, c.id) AND o.amount > 25",
        "SELECT a.id, b.id FROM orders a JOIN orders b ON EQ(a.customer, b.customer)",
        "SELECT e.name, m.name FROM staff e LEFT JOIN staff m ON EQ(m.id, e.boss)",
        "SELECT a.id, b.id FROM customers a JOIN customers b \
         ON EQ(a.city, b.city) AND a.id <> b.id",
        "SELECT o.id, s.name FROM orders o LEFT JOIN customers c ON EQ(c.id, o.customer) \
         LEFT JOIN staff s ON EQ(s.id, c.id) AND c.city = 'oslo'",
        "SELECT c.id, e.x FROM customers c LEFT JOIN empty e ON EQ(e.x, c.id)",
        "SELECT c.id FROM empty e JOIN customers c ON EQ(e.x, c.id)",
        "SELECT c.city, COUNT(o.id), SUM(o.amount) FROM customers c \
         LEFT JOIN orders o ON EQ(o.customer, c.id) GROUP BY c.city",
        "SELECT o.id FROM orders o JOIN customers c ON EQ(c.id, o.customer) \
         ORDER BY c.name DESC LIMIT 2",
    ] {
        same_both_ways(&mut db, sql);
    }
    // Two keys at once.
    assert_eq!(
        same_both_ways(
            &mut db,
            "SELECT a.id, b.id FROM customers a JOIN customers b \
             ON EQ(a.city, b.city) AND EQ(b.name, a.name)"
        ),
        ["1, 1", "2, 2", "4, 4"]
    );
}

#[test]
fn hash_join_keys_compare_like_equals() {
    // NULL keys never match (not even each other) and TEXT is case-sensitive.
    let mut db = db();
    ok(
        &mut db,
        "CREATE TABLE l (k TEXT, n INTEGER); CREATE TABLE r (k TEXT, n INTEGER);
         INSERT INTO l VALUES ('a', 1), ('A', 2), (NULL, 3), ('1', 4), ('', 5);
         INSERT INTO r VALUES (NULL, 10), ('a', 11), ('1', 12), ('a', 13), ('', 14);",
    );
    assert_eq!(
        same_both_ways(
            &mut db,
            "SELECT l.n, r.n FROM l LEFT JOIN r ON EQ(r.k, l.k)"
        ),
        ["1, 11", "1, 13", "2, NULL", "3, NULL", "4, 12", "5, 14"]
    );
    // TEXT = INTEGER never reaches the hash map: the binder refuses it.
    let e = fails(&mut db, "SELECT * FROM l JOIN r ON l.k = r.n");
    assert!(e.to_string().contains("type error"), "{e}");
}

/// A small random number generator (xorshift), so the test needs no extra crate and
/// a failure can be repeated from its seed.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len() as u64) as usize]
    }
}

#[test]
fn hash_join_and_nested_loops_agree_on_random_data() {
    let cols = ["a", "b", "c"];
    for seed in [1u64, 7, 42, 2026] {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut db = db();
        // Small values, so keys repeat; NULL in about one value of five.
        let value = |rng: &mut Rng| match rng.below(5) {
            0 => "NULL".to_string(),
            _ => rng.below(4).to_string(),
        };
        for t in ["p", "q", "s"] {
            let mut sql = format!("CREATE TABLE {t} (a INTEGER, b INTEGER, c INTEGER);");
            for _ in 0..rng.below(12) {
                let (a, b, c) = (value(&mut rng), value(&mut rng), value(&mut rng));
                sql.push_str(&format!("INSERT INTO {t} VALUES ({a}, {b}, {c});"));
            }
            ok(&mut db, &sql);
        }
        let kind = |rng: &mut Rng| rng.pick(&["JOIN", "LEFT JOIN"]);
        let eq = |rng: &mut Rng, l: &str, r: &str| {
            format!("EQ({l}.{}, {r}.{})", rng.pick(&cols), rng.pick(&cols))
        };
        let extra = |rng: &mut Rng, t: &str| match rng.below(3) {
            0 => String::new(),
            1 => format!(" AND {t}.{} > 1", rng.pick(&cols)),
            _ => format!(" AND {t}.{} IS NOT NULL", rng.pick(&cols)),
        };
        for _ in 0..40 {
            let mut sql = format!(
                "SELECT * FROM p {} q ON {}{}",
                kind(&mut rng),
                eq(&mut rng, "p", "q"),
                extra(&mut rng, "q")
            );
            if rng.below(2) == 0 {
                sql.push_str(&format!(" AND {}", eq(&mut rng, "q", "p")));
            }
            if rng.below(2) == 0 {
                let left = rng.pick(&["p", "q"]);
                sql.push_str(&format!(
                    " {} s ON {}{}",
                    kind(&mut rng),
                    eq(&mut rng, "s", left),
                    extra(&mut rng, "p")
                ));
            }
            if rng.below(3) == 0 {
                sql.push_str(" WHERE p.a IS NOT NULL");
            }
            same_both_ways(&mut db, &sql);
        }
    }
}

#[test]
fn errors_while_joining_stop_the_query() {
    let mut db = db();
    let e = fails(
        &mut db,
        "SELECT o.id FROM orders o JOIN customers c ON 100 / (c.id - 1) > 0",
    );
    assert!(e.to_string().contains("division by zero"), "{e}");
    // Tables and later statements are unaffected.
    assert_eq!(
        rows(
            &mut db,
            "SELECT COUNT(*) FROM orders o JOIN customers c ON c.id = o.customer"
        ),
        ["3"]
    );
    ok(
        &mut db,
        "UPDATE orders SET amount = amount + 1 WHERE customer = 1",
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT SUM(o.amount) FROM orders o JOIN customers c ON c.id = o.customer \
             WHERE c.name = 'ada'"
        ),
        ["82"]
    );
}
