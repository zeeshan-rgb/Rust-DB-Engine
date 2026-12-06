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
