//! Step 4 end to end: SQL text through a `Session` against a real database file.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use rustdb_common::Error;
use rustdb_execution::{Session, StatementResult};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rustdb-session-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A session on a new database in a new folder.
fn session() -> (TempDir, Session) {
    let dir = TempDir::new();
    let mut s = Session::new();
    s.open(dir.file("main.rdb")).unwrap();
    (dir, s)
}

/// Runs `sql`; every statement must succeed.
fn ok(s: &mut Session, sql: &str) -> Vec<StatementResult> {
    s.execute(sql)
        .into_iter()
        .map(|r| r.unwrap_or_else(|e| panic!("{sql}: {e}")))
        .collect()
}

/// Runs `sql`; the last statement must fail. Returns its error.
fn fails(s: &mut Session, sql: &str) -> Error {
    match s.execute(sql).pop() {
        Some(Err(e)) => e,
        other => panic!("{sql} should fail, got {other:?}"),
    }
}

/// The rows of a SELECT, each value printed as SQL (`1`, `'a'`, `NULL`).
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

const PEOPLE: &str = "
    CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT NOT NULL, age INTEGER, team TEXT);
    INSERT INTO people VALUES
        (1, 'ada', 36, 'red'),
        (2, 'bob', NULL, 'blue'),
        (3, 'cy', 17, 'red'),
        (4, 'di', 52, NULL),
        (5, 'ed', 17, 'blue');";

fn people() -> (TempDir, Session) {
    let (dir, mut s) = session();
    ok(&mut s, PEOPLE);
    (dir, s)
}

#[test]
fn create_insert_select_update_delete_and_reopen() {
    let (dir, mut s) = session();
    let results = ok(&mut s, PEOPLE);
    assert_eq!(
        results,
        [
            StatementResult::Done {
                message: "created table people".into()
            },
            StatementResult::Affected { count: 5 },
        ]
    );
    assert_eq!(
        affected(&mut s, "UPDATE people SET age = age + 1 WHERE team = 'red'"),
        2
    );
    assert_eq!(affected(&mut s, "DELETE FROM people WHERE id = 4"), 1);
    let before = rows(&mut s, "SELECT * FROM people ORDER BY id");
    assert_eq!(
        before,
        [
            "1, 'ada', 37, 'red'",
            "2, 'bob', NULL, 'blue'",
            "3, 'cy', 18, 'red'",
            "5, 'ed', 17, 'blue'"
        ]
    );
    // Close, reopen: everything is still there.
    s.close().unwrap();
    assert!(s.path().is_none());
    s.open(dir.file("main.rdb")).unwrap();
    assert_eq!(rows(&mut s, "SELECT * FROM people ORDER BY id"), before);
    s.close().unwrap();
}

#[test]
fn select_columns_where_order_and_limit() {
    let (_dir, mut s) = people();
    // Column names: as written, the alias, or the expression's SQL.
    match ok(
        &mut s,
        "SELECT name, age * 2, age + 1 AS next FROM people LIMIT 1",
    )
    .pop()
    {
        Some(StatementResult::Rows { columns, rows }) => {
            assert_eq!(columns, ["name", "age * 2", "next"]);
            assert_eq!(rows.len(), 1);
        }
        other => panic!("{other:?}"),
    }
    match ok(&mut s, "SELECT * FROM people").pop() {
        Some(StatementResult::Rows { columns, .. }) => {
            assert_eq!(columns, ["id", "name", "age", "team"]);
        }
        other => panic!("{other:?}"),
    }
    // WHERE keeps only TRUE: NULL ages are not > 18 and not <= 18.
    assert_eq!(
        rows(&mut s, "SELECT name FROM people WHERE age > 18 ORDER BY id"),
        ["'ada'", "'di'"]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT name FROM people WHERE age <= 18 ORDER BY id"
        ),
        ["'cy'", "'ed'"]
    );
    assert_eq!(
        rows(&mut s, "SELECT name FROM people WHERE age IS NULL"),
        ["'bob'"]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT name FROM people WHERE NOT (age > 18) ORDER BY id"
        ),
        ["'cy'", "'ed'"]
    );
    assert!(rows(&mut s, "SELECT name FROM people WHERE NULL").is_empty());
    assert!(rows(&mut s, "SELECT name FROM people WHERE age = NULL").is_empty());
    // Early-stopping AND guards a division.
    assert_eq!(
        rows(
            &mut s,
            "SELECT name FROM people WHERE age <> 17 AND 100 / (age - 17) > 3 ORDER BY id"
        ),
        ["'ada'"]
    );
    // ORDER BY: NULL first ascending, last descending; ties keep insertion order.
    assert_eq!(
        rows(&mut s, "SELECT name FROM people ORDER BY age"),
        ["'bob'", "'cy'", "'ed'", "'ada'", "'di'"]
    );
    assert_eq!(
        rows(&mut s, "SELECT name FROM people ORDER BY age DESC"),
        ["'di'", "'ada'", "'cy'", "'ed'", "'bob'"]
    );
    assert_eq!(
        rows(&mut s, "SELECT name FROM people ORDER BY team, age DESC"),
        ["'di'", "'ed'", "'bob'", "'ada'", "'cy'"]
    );
    // ORDER BY a column that is not selected; TEXT sorts byte-wise.
    assert_eq!(
        rows(&mut s, "SELECT id FROM people ORDER BY name DESC LIMIT 2"),
        ["5", "4"]
    );
    // LIMIT.
    assert!(rows(&mut s, "SELECT id FROM people LIMIT 0").is_empty());
    assert_eq!(
        rows(&mut s, "SELECT id FROM people ORDER BY id LIMIT 2"),
        ["1", "2"]
    );
    assert_eq!(
        rows(&mut s, "SELECT id FROM people LIMIT 18446744073709551615").len(),
        5
    );
    // Expressions in the select list, including NULL arithmetic.
    assert_eq!(
        rows(&mut s, "SELECT id * 10, age + 1, name = 'ada', age IS NULL FROM people WHERE id <= 2 ORDER BY id"),
        ["10, 37, TRUE, FALSE", "20, NULL, FALSE, TRUE"]
    );
    // An empty table.
    ok(&mut s, "CREATE TABLE empty (a INTEGER)");
    assert!(rows(&mut s, "SELECT * FROM empty ORDER BY a LIMIT 5").is_empty());
}

#[test]
fn runtime_errors_in_select_report_cleanly() {
    let (_dir, mut s) = people();
    let e = fails(&mut s, "SELECT 100 / (age - 17) FROM people");
    assert_eq!(e.to_string(), "invalid input: division by zero: 100 / 0");
    let e = fails(
        &mut s,
        "SELECT age * 9223372036854775807 FROM people WHERE age IS NOT NULL",
    );
    assert!(e.to_string().contains("integer overflow"), "{e}");
}

/// Number of rows, and a fingerprint of the whole table.
fn snapshot(s: &mut Session) -> Vec<String> {
    rows(s, "SELECT * FROM people ORDER BY id")
}

#[test]
fn insert_checks_every_row_before_writing_any() {
    let (_dir, mut s) = people();
    let before = snapshot(&mut s);
    for (sql, constraint, msg) in [
        // The bad row is the second one each time: the first must not be stored.
        ("INSERT INTO people VALUES (10, 'x', 1, NULL), (11, NULL, 1, NULL)", true, "column people.name cannot be NULL"),
        ("INSERT INTO people VALUES (10, 'x', 1, NULL), (NULL, 'y', 1, NULL)", true, "column people.id cannot be NULL"),
        ("INSERT INTO people VALUES (10, 'x', 1, NULL), (1, 'y', 1, NULL)", true, "duplicate PRIMARY KEY people.id = 1: another row already has it"),
        ("INSERT INTO people VALUES (10, 'x', 1, NULL), (10, 'y', 1, NULL)", true, "people.id = 10: the INSERT gives it twice"),
        ("INSERT INTO people VALUES (10, 'x', 1, NULL), (11, 'y', 9223372036854775807 + 1, NULL)", false, "integer overflow"),
        ("INSERT INTO people VALUES (10, 'x', 1, NULL), (11, 'y', 1 / 0, NULL)", false, "division by zero"),
        ("INSERT INTO people VALUES (10, 'x', 1, NULL), (11, 'y', 'old', NULL)", false, "people.age is INTEGER, but 'old' is TEXT"),
        ("INSERT INTO people (id, age) VALUES (10, 1)", true, "people.name cannot be NULL, and the INSERT gives no value"),
        ("INSERT INTO nobody VALUES (1)", false, "no table named nobody"),
    ] {
        let e = fails(&mut s, sql);
        assert_eq!(matches!(e, Error::Constraint(_)), constraint, "{sql}: {e}");
        assert!(e.to_string().contains(msg), "{sql}\n  got: {e}\n  want: {msg}");
        assert_eq!(snapshot(&mut s), before, "{sql} changed the table");
    }
    // And a good multi-row insert, with a column list, works.
    assert_eq!(
        affected(
            &mut s,
            "INSERT INTO people (name, id) VALUES ('fay', 6), ('gus', 7)"
        ),
        2
    );
    assert_eq!(
        rows(&mut s, "SELECT age, team FROM people WHERE id = 7"),
        ["NULL, NULL"]
    );
}

#[test]
fn update_checks_every_row_before_writing_any() {
    let (_dir, mut s) = people();
    let before = snapshot(&mut s);
    for (sql, constraint, msg) in [
        (
            "UPDATE people SET age = age * 9223372036854775807",
            false,
            "integer overflow",
        ),
        (
            "UPDATE people SET name = NULL WHERE id > 3",
            true,
            "column people.name cannot be NULL",
        ),
        (
            "UPDATE people SET id = 3 WHERE id = 1",
            true,
            "people.id = 3: another row already has it",
        ),
        (
            "UPDATE people SET id = 9 WHERE team = 'red'",
            true,
            "people.id = 9: the UPDATE gives it to two rows",
        ),
        // Each new key is free once the old ones are gone, but writing one row at a
        // time would clash half way. Refused before anything is written.
        (
            "UPDATE people SET id = id + 1",
            true,
            "moving a key between rows in one statement needs transactions",
        ),
        (
            "UPDATE people SET id = 6 - id WHERE id = 1 OR id = 5",
            true,
            "moving a key",
        ),
        ("UPDATE people SET age = 'x'", false, "type error"),
        ("UPDATE people SET nope = 1", false, "no column named nope"),
    ] {
        let e = fails(&mut s, sql);
        assert_eq!(matches!(e, Error::Constraint(_)), constraint, "{sql}: {e}");
        assert!(
            e.to_string().contains(msg),
            "{sql}\n  got: {e}\n  want: {msg}"
        );
        assert_eq!(snapshot(&mut s), before, "{sql} changed the table");
    }
    // These work: new keys that no row has, a key set to itself, no matching rows.
    assert_eq!(affected(&mut s, "UPDATE people SET id = id + 100"), 5);
    assert_eq!(
        affected(
            &mut s,
            "UPDATE people SET id = id, name = name WHERE id = 101"
        ),
        1
    );
    assert_eq!(
        affected(&mut s, "UPDATE people SET age = 0 WHERE id = 1"),
        0
    );
    assert_eq!(
        rows(&mut s, "SELECT id FROM people ORDER BY id"),
        ["101", "102", "103", "104", "105"]
    );
    // SET reads the old row: a swap of two columns works.
    ok(
        &mut s,
        "CREATE TABLE pair (a INTEGER, b INTEGER); INSERT INTO pair VALUES (1, 2)",
    );
    ok(&mut s, "UPDATE pair SET a = b, b = a");
    assert_eq!(rows(&mut s, "SELECT a, b FROM pair"), ["2, 1"]);
}

#[test]
fn update_changes_each_row_once_even_when_rows_move() {
    // Growing every row makes rows move to other pages while the UPDATE runs. If the
    // scan ran during the writes it could meet a moved row again (Halloween problem).
    let (_dir, mut s) = session();
    ok(
        &mut s,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER, pad TEXT)",
    );
    let values: Vec<String> = (0..400).map(|i| format!("({i}, {i}, 'x')")).collect();
    ok(
        &mut s,
        &format!("INSERT INTO t VALUES {}", values.join(", ")),
    );
    let long = "y".repeat(300);
    assert_eq!(
        affected(
            &mut s,
            &format!("UPDATE t SET n = n + 1000, pad = '{long}'")
        ),
        400
    );
    let wrong = rows(&mut s, "SELECT id FROM t WHERE n <> id + 1000");
    assert!(
        wrong.is_empty(),
        "rows changed twice or not at all: {wrong:?}"
    );
    assert_eq!(rows(&mut s, "SELECT id FROM t").len(), 400);
}

#[test]
fn delete() {
    let (_dir, mut s) = people();
    assert_eq!(
        affected(&mut s, "DELETE FROM people WHERE team = 'nobody'"),
        0
    );
    assert_eq!(
        affected(&mut s, "DELETE FROM people WHERE age < 20 OR age IS NULL"),
        3
    );
    assert_eq!(
        rows(&mut s, "SELECT name FROM people ORDER BY id"),
        ["'ada'", "'di'"]
    );
    // A deleted key can be used again.
    assert_eq!(
        affected(&mut s, "INSERT INTO people VALUES (3, 'cy2', NULL, NULL)"),
        1
    );
    assert_eq!(affected(&mut s, "DELETE FROM people"), 3);
    assert!(rows(&mut s, "SELECT * FROM people").is_empty());
    assert!(fails(&mut s, "DELETE FROM people WHERE age")
        .to_string()
        .contains("WHERE needs a BOOLEAN"));
}

#[test]
fn statements_stop_at_the_first_error() {
    let (_dir, mut s) = session();
    let results = s.execute(
        "CREATE TABLE t (a INTEGER PRIMARY KEY);
         INSERT INTO t VALUES (1);
         INSERT INTO t VALUES (1);
         INSERT INTO t VALUES (2);",
    );
    assert_eq!(results.len(), 3, "the fourth statement must not run");
    assert!(results[0].is_ok() && results[1].is_ok());
    assert!(matches!(results[2], Err(Error::Constraint(_))));
    assert_eq!(
        rows(&mut s, "SELECT a FROM t"),
        ["1"],
        "earlier statements stay done"
    );
    // A syntax error anywhere runs nothing at all.
    let results = s.execute("INSERT INTO t VALUES (5); SELEC a FROM t");
    assert_eq!(results.len(), 1);
    assert!(matches!(results[0], Err(Error::Syntax(_))));
    assert_eq!(rows(&mut s, "SELECT a FROM t"), ["1"]);
    // Empty input runs nothing and is not an error.
    assert!(s.execute("  ; -- nothing").is_empty());
}

#[test]
fn tables_are_created_and_dropped() {
    let (_dir, mut s) = session();
    assert_eq!(
        ok(&mut s, "CREATE TABLE Things (a INTEGER); DROP TABLE things"),
        [
            StatementResult::Done {
                message: "created table things".into()
            },
            StatementResult::Done {
                message: "dropped table things".into()
            }
        ]
    );
    assert!(fails(&mut s, "SELECT * FROM things")
        .to_string()
        .contains("no table named things"));
    assert!(fails(&mut s, "DROP TABLE things")
        .to_string()
        .contains("no table named things"));
    ok(&mut s, "CREATE TABLE things (a INTEGER)");
    assert!(fails(&mut s, "CREATE TABLE things (b TEXT)")
        .to_string()
        .contains("already"));
    // The catalog's rules apply: one primary key, no duplicate column names.
    assert!(fails(
        &mut s,
        "CREATE TABLE two (a INTEGER PRIMARY KEY, b INTEGER PRIMARY KEY)"
    )
    .to_string()
    .contains("PRIMARY KEY"));
    assert!(fails(&mut s, "CREATE TABLE dup (a INTEGER, a TEXT)")
        .to_string()
        .contains("a"));
}

#[test]
fn create_database_makes_a_file_and_does_not_switch() {
    let (dir, mut s) = people();
    let results = ok(&mut s, "CREATE DATABASE shop");
    let shop = dir.file("shop.rdb");
    assert_eq!(
        results,
        [StatementResult::Done {
            message: format!("created database shop ({})", shop.display())
        }]
    );
    assert!(shop.exists());
    // Still on the first database.
    assert_eq!(s.path(), Some(dir.file("main.rdb").as_path()));
    assert_eq!(rows(&mut s, "SELECT id FROM people").len(), 5);
    // Not twice.
    assert!(fails(&mut s, "CREATE DATABASE shop")
        .to_string()
        .contains("already exists"));
    // Switching is explicit: the new database is empty.
    s.open(&shop).unwrap();
    assert!(fails(&mut s, "SELECT * FROM people")
        .to_string()
        .contains("no table named people"));
    s.close().unwrap();
}

#[test]
fn without_an_open_database() {
    let mut s = Session::new();
    assert!(s.path().is_none());
    assert!(s.database().is_none());
    let e = fails(&mut s, "SELECT 1 FROM t");
    assert!(matches!(e, Error::InvalidInput(_)));
    assert!(e.to_string().contains("no database is open"), "{e}");
    assert!(s.close().is_ok(), "closing nothing is fine");
}

#[test]
fn reopening_the_same_file_and_opening_another() {
    let (dir, mut s) = people();
    let main = dir.file("main.rdb");
    // Opening the open file again closes it first, so this is not "locked".
    s.open(&main).unwrap();
    assert_eq!(rows(&mut s, "SELECT id FROM people").len(), 5);
    s.open(dir.file("other.rdb")).unwrap();
    assert!(Path::new(&dir.file("other.rdb")).exists());
    assert!(fails(&mut s, "SELECT * FROM people")
        .to_string()
        .contains("no table named"));
    s.open(&main).unwrap();
    assert_eq!(rows(&mut s, "SELECT id FROM people").len(), 5);
}

#[test]
fn order_by_an_alias() {
    // Phase 4b decision D4: ORDER BY may name a select-list alias, which wins over a
    // table column of the same name.
    let (_dir, mut s) = people();
    assert_eq!(
        rows(
            &mut s,
            "SELECT name, age * -1 AS neg FROM people WHERE age IS NOT NULL ORDER BY neg LIMIT 2"
        ),
        ["'di', -52", "'ada', -36"]
    );
    assert_eq!(
        rows(&mut s, "SELECT id, -id AS age FROM people ORDER BY age"),
        ["5, -5", "4, -4", "3, -3", "2, -2", "1, -1"],
        "the alias age, not the column age"
    );
    // Sort keys are computed for every row, so an error in one is reported even if
    // LIMIT would not have shown that row.
    let e = fails(
        &mut s,
        "SELECT 100 / (age - 17) AS x FROM people ORDER BY x LIMIT 1",
    );
    assert!(e.to_string().contains("division by zero"), "{e}");
}

#[test]
fn group_by_and_aggregates() {
    // Phase 4b part 1. The people: (1 ada 36 red) (2 bob NULL blue) (3 cy 17 red)
    // (4 di 52 NULL) (5 ed 17 blue).
    let (_dir, mut s) = people();
    // NULLs are skipped by everything but COUNT(*); NULL teams are one group, and
    // sort first.
    assert_eq!(
        rows(
            &mut s,
            "SELECT team, COUNT(*), COUNT(age), SUM(age), MIN(age), MAX(name) \
             FROM people GROUP BY team ORDER BY team"
        ),
        [
            "NULL, 1, 1, 52, 52, 'di'",
            "'blue', 2, 1, 17, 17, 'ed'",
            "'red', 2, 2, 53, 17, 'cy'",
        ]
    );
    // Groups come out in the order they were first seen (not promised to users).
    assert_eq!(
        rows(&mut s, "SELECT team FROM people GROUP BY team"),
        ["'red'", "'blue'", "NULL"]
    );
    // Two GROUP BY columns.
    assert_eq!(
        rows(
            &mut s,
            "SELECT age, team, COUNT(*) FROM people GROUP BY age, team ORDER BY age, team"
        ),
        [
            "NULL, 'blue', 1",
            "17, 'blue', 1",
            "17, 'red', 1",
            "36, 'red', 1",
            "52, NULL, 1",
        ]
    );
    // A group whose values are all NULL: SUM, MIN, MAX are NULL, COUNT is 0.
    assert_eq!(
        rows(
            &mut s,
            "SELECT team, SUM(age), MIN(age), MAX(age), COUNT(age), COUNT(*) \
             FROM people WHERE id = 2 GROUP BY team"
        ),
        ["'blue', NULL, NULL, NULL, 0, 1"]
    );
    // Columns are named as written, and a call written twice is computed once.
    match ok(
        &mut s,
        "SELECT team, COUNT(*), count(*) AS n FROM people GROUP BY team",
    )
    .pop()
    {
        Some(StatementResult::Rows { columns, rows }) => {
            assert_eq!(columns, ["team", "COUNT(*)", "n"]);
            assert!(rows.iter().all(|r| r[1] == r[2]));
        }
        other => panic!("{other:?}"),
    }
    // Expressions over aggregates, and an aggregate over an expression.
    assert_eq!(
        rows(
            &mut s,
            "SELECT SUM(age) * 2, COUNT(*) + 1, MAX(age - id) FROM people"
        ),
        ["244, 6, 48"]
    );
    // MIN and MAX work on TEXT and BOOLEAN too.
    assert_eq!(
        rows(
            &mut s,
            "SELECT MIN(name), MAX(name), MIN(age > 20), MAX(age > 20) FROM people"
        ),
        ["'ada', 'ed', FALSE, TRUE"]
    );
}

#[test]
fn grouping_empty_input() {
    let (_dir, mut s) = people();
    // Without GROUP BY: always exactly one row.
    assert_eq!(
        rows(
            &mut s,
            "SELECT COUNT(*), COUNT(age), SUM(age), MIN(name), MAX(age) FROM people \
             WHERE id > 99"
        ),
        ["0, 0, NULL, NULL, NULL"]
    );
    ok(&mut s, "CREATE TABLE empty (n INTEGER)");
    assert_eq!(
        rows(&mut s, "SELECT COUNT(*), SUM(n) FROM empty"),
        ["0, NULL"]
    );
    // HAVING can still drop that one row.
    assert!(rows(&mut s, "SELECT COUNT(*) FROM empty HAVING COUNT(*) > 0").is_empty());
    // With GROUP BY: no groups, no rows.
    assert!(rows(&mut s, "SELECT n, COUNT(*) FROM empty GROUP BY n").is_empty());
    assert!(rows(
        &mut s,
        "SELECT team, COUNT(*) FROM people WHERE id > 99 GROUP BY team"
    )
    .is_empty());
}

#[test]
fn having_order_by_and_limit_over_groups() {
    let (_dir, mut s) = people();
    assert_eq!(
        rows(
            &mut s,
            "SELECT team, COUNT(*) AS n FROM people GROUP BY team HAVING COUNT(*) > 1 \
             ORDER BY team"
        ),
        ["'blue', 2", "'red', 2"]
    );
    // HAVING keeps only TRUE: blue's 17 > 20 is FALSE; nothing here is NULL.
    assert_eq!(
        rows(
            &mut s,
            "SELECT team FROM people GROUP BY team HAVING SUM(age) > 20 ORDER BY team"
        ),
        ["NULL", "'red'"]
    );
    // HAVING may use an aggregate the select list does not show, and a key column.
    assert_eq!(
        rows(
            &mut s,
            "SELECT team FROM people GROUP BY team HAVING MIN(age) = 17 AND team <> 'red'"
        ),
        ["'blue'"]
    );
    // ORDER BY an aggregate's alias, then LIMIT the groups.
    assert_eq!(
        rows(
            &mut s,
            "SELECT team, SUM(age) AS total FROM people GROUP BY team \
             ORDER BY total DESC LIMIT 2"
        ),
        ["'red', 53", "NULL, 52"]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT age, COUNT(*) AS n FROM people WHERE age IS NOT NULL GROUP BY age \
             ORDER BY n DESC, age LIMIT 1"
        ),
        ["17, 2"]
    );
}

#[test]
fn aggregate_errors() {
    let (_dir, mut s) = people();
    ok(
        &mut s,
        "CREATE TABLE big (g INTEGER, n INTEGER);
         INSERT INTO big VALUES (1, 9223372036854775807), (2, 1), (1, NULL), (1, 1);",
    );
    // SUM overflow is an error (decision D2), named after the call as written.
    let e = fails(&mut s, "SELECT g, sum(n) FROM big GROUP BY g");
    assert_eq!(e.to_string(), "invalid input: integer overflow in SUM(n)");
    let e = fails(&mut s, "SELECT SUM(n) FROM big");
    assert_eq!(e.to_string(), "invalid input: integer overflow in SUM(n)");
    // Up to the limit is fine, and the NULL is skipped.
    assert_eq!(
        rows(&mut s, "SELECT SUM(n) FROM big WHERE g = 1 AND n > 1"),
        ["9223372036854775807"]
    );
    // An error in an aggregate's argument stops the query.
    let e = fails(&mut s, "SELECT SUM(10 / (age - 17)) FROM people");
    assert!(e.to_string().contains("division by zero"), "{e}");
    // Grouping changes nothing: UPDATE and DELETE still work as before.
    assert_eq!(affected(&mut s, "DELETE FROM big WHERE g = 1"), 3);
    assert_eq!(rows(&mut s, "SELECT COUNT(*), SUM(n) FROM big"), ["1, 1"]);
}

#[test]
fn aliases_and_qualified_names_on_one_table() {
    // Phase 4b part 2 step 2: the binder resolves aliases, t.c and t.*. On one table
    // they run already; joins run from step 3 on.
    let (_dir, mut s) = people();
    assert_eq!(
        rows(
            &mut s,
            "SELECT p.name, p.age + 1 AS next FROM people p WHERE p.age > 20 ORDER BY p.age"
        ),
        ["'ada', 37", "'di', 53"]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT people.team, COUNT(*) FROM people GROUP BY people.team \
             ORDER BY people.team"
        ),
        ["NULL, 1", "'blue', 2", "'red', 2"]
    );
    match ok(
        &mut s,
        "SELECT p.*, id AS again FROM people AS p WHERE id = 1",
    )
    .pop()
    {
        Some(StatementResult::Rows { columns, rows }) => {
            assert_eq!(columns, ["id", "name", "age", "team", "again"]);
            assert_eq!(rows.len(), 1);
        }
        other => panic!("{other:?}"),
    }
    // Once aliased, the table's own name no longer works (decision D4).
    let e = fails(&mut s, "SELECT people.id FROM people p");
    assert_eq!(
        e.to_string(),
        "invalid input: no table named people in FROM (it is called p here)"
    );
    // Joins run since step 3 (tests/joins.rs has the details); teams is empty here.
    ok(
        &mut s,
        "CREATE TABLE teams (name TEXT PRIMARY KEY, city TEXT)",
    );
    for (sql, n) in [
        (
            "SELECT * FROM people JOIN teams ON people.team = teams.name",
            0,
        ),
        (
            "SELECT p.name, t.city FROM people p LEFT JOIN teams t ON t.name = p.team",
            5,
        ),
        ("SELECT * FROM people CROSS JOIN teams", 0),
    ] {
        assert_eq!(rows(&mut s, sql).len(), n, "{sql}");
    }
}

/// Phase 4b part 3, step 1: the new syntax parses, and the binder answers
/// "not implemented yet" with the step that brings it, without changing anything.
#[test]
fn subqueries_parse_but_are_not_run_yet() {
    let (_dir, mut s) = people();
    let before = snapshot(&mut s);
    for (sql, step) in [
        (
            "SELECT (SELECT age FROM people) FROM people",
            "subqueries (Phase 4b part 3, step 3)",
        ),
        (
            "SELECT * FROM people WHERE EXISTS (SELECT * FROM people)",
            "subqueries (Phase 4b part 3, step 3)",
        ),
        (
            "SELECT * FROM people WHERE id IN (SELECT id FROM people)",
            "subqueries (Phase 4b part 3, step 3)",
        ),
        (
            "DELETE FROM people WHERE id NOT IN (1, 2)",
            "IN (...) lists (Phase 4b part 3, step 3)",
        ),
        (
            "UPDATE people SET age = (SELECT age FROM people) WHERE id = 1",
            "subqueries (Phase 4b part 3, step 3)",
        ),
        (
            "INSERT INTO people SELECT * FROM people",
            "INSERT ... SELECT (Phase 4b part 3, step 4)",
        ),
    ] {
        match fails(&mut s, sql) {
            Error::NotImplemented(what) => assert_eq!(what, step, "{sql}"),
            other => panic!("{sql}: {other:?}"),
        }
    }
    assert_eq!(snapshot(&mut s), before);
}
