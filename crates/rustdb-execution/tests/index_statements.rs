//! Phase 5 step 3: index statements through SQL, and statements that check unique
//! keys through indexes before writing anything.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use rustdb_common::Error;
use rustdb_execution::{Session, StatementResult};

struct Temp(PathBuf);

impl Temp {
    fn new() -> Temp {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rustdb-index-sql-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Temp(dir)
    }

    fn session(&self) -> Session {
        let mut s = Session::new();
        s.open(self.0.join("a.rdb")).unwrap();
        s
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(s: &mut Session, sql: &str) -> Result<StatementResult, Error> {
    let mut results = s.execute(sql);
    assert_eq!(results.len(), 1, "{sql}");
    results.pop().unwrap()
}

fn ok(s: &mut Session, sql: &str) -> StatementResult {
    run(s, sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn err(s: &mut Session, sql: &str) -> String {
    match run(s, sql) {
        Ok(r) => panic!("{sql} worked: {r:?}"),
        Err(e) => e.to_string(),
    }
}

fn rows(s: &mut Session, sql: &str) -> Vec<Vec<String>> {
    match ok(s, sql) {
        StatementResult::Rows { rows, .. } => rows
            .iter()
            .map(|r| r.iter().map(|v| v.to_string()).collect())
            .collect(),
        other => panic!("{sql}: {other:?}"),
    }
}

fn check(s: &mut Session) {
    let report = s.database().unwrap().check_tables().unwrap();
    assert_eq!(report.unreachable_pages, 0);
}

#[test]
fn a_refused_statement_writes_no_row() {
    let t = Temp::new();
    let mut s = t.session();
    ok(
        &mut s,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, note TEXT, src TEXT)",
    );
    ok(&mut s, "CREATE INDEX t_note ON t (note)");
    // The third row's key is over the limit: the first two are not written either.
    let long = "x".repeat(988);
    let e = err(
        &mut s,
        &format!("INSERT INTO t VALUES (1, 'a', 'c'), (2, 'b', 'd'), (3, '{long}', NULL)"),
    );
    assert!(e.contains("t_note"), "{e}");
    assert!(rows(&mut s, "SELECT * FROM t").is_empty());
    // The same for UPDATE: row 1's new key fits, row 2's does not, so row 1 must not
    // be written either.
    ok(
        &mut s,
        &format!("INSERT INTO t VALUES (1, 'a', 'c'), (2, 'b', '{long}')"),
    );
    let e = err(&mut s, "UPDATE t SET note = src");
    assert!(e.contains("t_note"), "{e}");
    assert_eq!(
        rows(&mut s, "SELECT note FROM t ORDER BY id"),
        [["'a'"], ["'b'"]]
    );
    // The largest key that fits.
    ok(
        &mut s,
        &format!("UPDATE t SET note = '{}' WHERE id = 1", "y".repeat(987)),
    );
    check(&mut s);
}

#[test]
fn a_two_column_unique_index_is_checked_when_either_column_changes() {
    let t = Temp::new();
    let mut s = t.session();
    ok(
        &mut s,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b TEXT, c INTEGER)",
    );
    ok(&mut s, "CREATE UNIQUE INDEX t_ab ON t (a, b)");
    ok(
        &mut s,
        "INSERT INTO t VALUES (1, 1, 'x', 0), (2, 1, 'y', 0), (3, NULL, 'x', 0), (4, 2, 'x', 0)",
    );
    // Changing either column into a taken pair is refused.
    let e = err(&mut s, "UPDATE t SET b = 'x' WHERE id = 2");
    assert!(
        e.contains(
            "duplicate key in unique index t_ab: (a, b) = (1, 'x'): another row already has it"
        ),
        "{e}"
    );
    let e = err(&mut s, "UPDATE t SET a = 1 WHERE id = 3");
    assert!(e.contains("(a, b) = (1, 'x')"), "{e}");
    // Two rows moving onto the same new pair.
    let e = err(&mut s, "UPDATE t SET a = 5, b = 'z' WHERE id IN (1, 2)");
    assert!(e.contains("the UPDATE gives it to two rows"), "{e}");
    // Row 1 takes (2, 'x') from row 4, which moves on in the same UPDATE: allowed
    // since Phase 7 (D7). Then moved back.
    ok(&mut s, "UPDATE t SET a = a + 1 WHERE b = 'x'");
    s.database().unwrap().check_tables().unwrap();
    ok(&mut s, "UPDATE t SET a = a - 1 WHERE b = 'x'");
    let e = err(&mut s, "UPDATE t SET b = 'y' WHERE id = 1");
    assert!(e.contains("another row already has it"), "{e}");
    // A pair with a NULL never clashes.
    ok(&mut s, "UPDATE t SET a = NULL");
    ok(&mut s, "UPDATE t SET b = 'same'");
    // Setting a column no unique index uses checks nothing and works.
    ok(&mut s, "UPDATE t SET c = c + 1");
    assert_eq!(rows(&mut s, "SELECT COUNT(*) FROM t WHERE c = 1"), [["4"]]);
    check(&mut s);
}

#[test]
fn index_statements_survive_a_restart() {
    let t = Temp::new();
    {
        let mut s = t.session();
        ok(
            &mut s,
            "CREATE TABLE t (id INTEGER PRIMARY KEY, email TEXT)",
        );
        ok(&mut s, "CREATE UNIQUE INDEX t_email ON t (email)");
        ok(&mut s, "INSERT INTO t VALUES (1, 'a'), (2, 'b')");
        s.close().unwrap();
    }
    let mut s = t.session();
    assert!(err(&mut s, "INSERT INTO t VALUES (3, 'a')").contains("t_email"));
    ok(&mut s, "DROP INDEX t_email");
    ok(&mut s, "INSERT INTO t VALUES (3, 'a')");
    let e = err(&mut s, "CREATE UNIQUE INDEX t_email ON t (email)");
    assert!(e.contains("cannot create unique index t_email"), "{e}");
    ok(&mut s, "CREATE INDEX t_email ON t (email)");
    ok(&mut s, "REINDEX t");
    check(&mut s);
}

/// Random INSERT, UPDATE and DELETE statements against a model of a table with a
/// PRIMARY KEY and a unique email: the engine must refuse exactly what the model
/// refuses, write nothing when it refuses, and keep every index right.
#[test]
fn statements_agree_with_a_model() {
    for seed in [5_u64, 99, 2_024] {
        let t = Temp::new();
        let mut s = t.session();
        ok(
            &mut s,
            "CREATE TABLE p (id INTEGER PRIMARY KEY, email TEXT, n INTEGER)",
        );
        ok(&mut s, "CREATE UNIQUE INDEX p_email ON p (email)");
        ok(&mut s, "CREATE INDEX p_n ON p (n)");
        let mut model: BTreeMap<i64, (Option<String>, i64)> = BTreeMap::new();
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = |m: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % m
        };
        let email = |v: u64| match v {
            0 => None,
            v => Some(format!("e{v}")),
        };
        let sql_email = |e: &Option<String>| match e {
            None => "NULL".to_string(),
            Some(e) => format!("'{e}'"),
        };
        for step in 0..600 {
            match next(4) {
                0 | 1 => {
                    // INSERT one or two rows.
                    let count = 1 + next(2) as usize;
                    let new: Vec<(i64, Option<String>, i64)> = (0..count)
                        .map(|_| (next(40) as i64, email(next(30)), next(5) as i64))
                        .collect();
                    let values: Vec<String> = new
                        .iter()
                        .map(|(id, e, n)| format!("({id}, {}, {n})", sql_email(e)))
                        .collect();
                    let sql = format!("INSERT INTO p VALUES {}", values.join(", "));
                    let mut ids = HashSet::new();
                    let mut emails = HashSet::new();
                    let refused = new.iter().any(|(id, e, _)| {
                        model.contains_key(id)
                            || !ids.insert(*id)
                            || e.as_ref().is_some_and(|e| {
                                !emails.insert(e.clone())
                                    || model.values().any(|(m, _)| m.as_ref() == Some(e))
                            })
                    });
                    match (run(&mut s, &sql), refused) {
                        (Ok(_), false) => {
                            for (id, e, n) in new {
                                model.insert(id, (e, n));
                            }
                        }
                        (Err(Error::Constraint(_)), true) => {}
                        (got, _) => panic!("seed {seed} step {step}: {sql}: {got:?}"),
                    }
                }
                2 => {
                    // UPDATE the email of rows with one n value.
                    let n = next(5) as i64;
                    let e = email(next(30));
                    let sql = format!("UPDATE p SET email = {} WHERE n = {n}", sql_email(&e));
                    let hit: Vec<i64> = model
                        .iter()
                        .filter(|(_, (_, m))| *m == n)
                        .map(|(id, _)| *id)
                        .collect();
                    // An UPDATE that matches no row changes nothing, so cannot clash.
                    let refused = !hit.is_empty()
                        && e.as_ref().is_some_and(|e| {
                            hit.len() > 1
                                || model
                                    .iter()
                                    .any(|(id, (m, _))| m.as_ref() == Some(e) && !hit.contains(id))
                        });
                    match (run(&mut s, &sql), refused) {
                        (Ok(_), false) => {
                            for id in hit {
                                model.get_mut(&id).unwrap().0 = e.clone();
                            }
                        }
                        (Err(Error::Constraint(_)), true) => {}
                        (got, _) => panic!("seed {seed} step {step}: {sql}: {got:?}"),
                    }
                }
                _ => {
                    let id = next(40) as i64;
                    ok(&mut s, &format!("DELETE FROM p WHERE id = {id}"));
                    model.remove(&id);
                }
            }
            if step % 100 == 99 {
                let got = rows(&mut s, "SELECT id, email, n FROM p ORDER BY id");
                let want: Vec<Vec<String>> = model
                    .iter()
                    .map(|(id, (e, n))| vec![id.to_string(), sql_email(e), n.to_string()])
                    .collect();
                assert_eq!(got, want, "seed {seed} step {step}");
                let report = s.database().unwrap().check_tables().unwrap();
                assert_eq!(report.index_entries, 3 * model.len() as u64);
            }
        }
    }
}

#[test]
fn the_primary_key_is_checked_before_other_unique_indexes() {
    let t = Temp::new();
    let mut s = t.session();
    ok(
        &mut s,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, email TEXT)",
    );
    // `a_email` sorts before `t_pkey`; the PRIMARY KEY still comes first.
    ok(&mut s, "CREATE UNIQUE INDEX a_email ON t (email)");
    ok(&mut s, "INSERT INTO t VALUES (1, 'a'), (2, 'b')");
    let e = err(&mut s, "INSERT INTO t VALUES (1, 'a')");
    assert!(e.contains("duplicate PRIMARY KEY t.id = 1"), "{e}");
    let e = err(&mut s, "UPDATE t SET id = 1, email = 'a' WHERE id = 2");
    assert!(e.contains("duplicate PRIMARY KEY t.id = 1"), "{e}");
    // Within one row, the indexes after it are still checked.
    let e = err(&mut s, "INSERT INTO t VALUES (3, 'a')");
    assert!(e.contains("unique index a_email"), "{e}");
}
