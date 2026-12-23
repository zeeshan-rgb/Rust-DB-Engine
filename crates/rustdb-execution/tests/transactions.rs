//! Phase 6: every statement is one transaction (design note §4, decision D2).
//! Phase 7: `BEGIN` groups statements; a failed statement inside undoes only itself;
//! keys may move between the rows of one UPDATE.
//!
//! A statement that fails leaves nothing behind, and a crash at any moment leaves the
//! database as it was after some number of whole statements, never fewer than those
//! that returned. The crash tests run on the simulated disk ([`MemFs`]), failing it at
//! a chosen write or sync and then losing a random part of what it had not made
//! durable.

use std::path::Path;

use rustdb_catalog::Database;
use rustdb_common::{Error, Result};
use rustdb_execution::{bind, execute, StatementResult};
use rustdb_storage::{Crash, MemFs};

const DB: &str = "t.rdb";

fn run(db: &mut Database, sql: &str) -> Result<StatementResult> {
    let statement = &rustdb_sql::parse(sql).unwrap()[0];
    let bound = bind(statement, db)?;
    execute(&bound, db)
}

fn ok(db: &mut Database, sql: &str) -> StatementResult {
    run(db, sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

/// Rows as text, for comparing states.
fn rows(db: &mut Database, sql: &str) -> Vec<String> {
    match ok(db, sql) {
        StatementResult::Rows { rows, .. } => rows
            .iter()
            .map(|r| {
                r.iter()
                    .map(|v| v.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .collect(),
        other => panic!("{sql}: {other:?}"),
    }
}

/// Everything a reader can see: each table's rows in key order and the indexes.
fn state(db: &mut Database) -> Vec<String> {
    let mut out = Vec::new();
    let tables: Vec<String> = db.tables().iter().map(|t| t.name.clone()).collect();
    for table in tables {
        out.push(format!("table {table}"));
        out.extend(rows(db, &format!("SELECT * FROM {table} ORDER BY id")));
    }
    for index in db.indexes() {
        out.push(format!("index {}", index.name));
    }
    out
}

fn mem_db(fs: &MemFs, sql: &[&str]) -> Database {
    let mut db = Database::create_in(fs, Path::new(DB), 64).unwrap();
    for s in sql {
        ok(&mut db, s);
    }
    db
}

fn numbers(db: &mut Database, n: i64) {
    ok(
        db,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER NOT NULL, s TEXT)",
    );
    ok(db, "CREATE INDEX t_v ON t (v)");
    for i in 1..=n {
        ok(db, &format!("INSERT INTO t VALUES ({i}, {i}, 'row {i}')"));
    }
}

#[test]
fn a_statement_that_fails_part_way_changes_nothing() {
    let fs = MemFs::new();
    let mut db = mem_db(&fs, &[]);
    numbers(&mut db, 60);
    let before = state(&mut db);
    // Rows 1..29 are updated, then row 30 divides by zero.
    let err = run(&mut db, "UPDATE t SET v = v + 1000 / (30 - id)").unwrap_err();
    assert!(err.to_string().contains("division by zero"), "{err}");
    assert_eq!(state(&mut db), before);
    // A DELETE that fails after deleting some rows.
    let err = run(&mut db, "DELETE FROM t WHERE 10 / (40 - id) >= 0").unwrap_err();
    assert!(err.to_string().contains("division by zero"), "{err}");
    assert_eq!(state(&mut db), before);
    // An INSERT ... SELECT whose later rows break the PRIMARY KEY.
    let err = run(&mut db, "INSERT INTO t SELECT id + 55, v, s FROM t").unwrap_err();
    assert!(matches!(err, Error::Constraint(_)), "{err}");
    assert_eq!(state(&mut db), before);
    // The index still agrees with the table, and nothing is left unreachable.
    let report = db.check_tables().unwrap();
    assert_eq!(report.rows, 60);
    assert_eq!(report.unreachable_pages, 0);
    // And after a crash the same holds: the failed statements never reached the log.
    std::mem::forget(db);
    fs.crash(Crash::LoseAll);
    let mut db = Database::open_in(&fs, Path::new(DB), 64).unwrap();
    assert_eq!(state(&mut db), before);
}

#[test]
fn a_statement_stopped_by_a_disk_error_changes_nothing() {
    // A 4-page cache: the UPDATE must evict changed pages to read others, and the
    // disk refuses the write. The failure comes before the commit, so nothing is lost
    // and nothing half done stays.
    let fs = MemFs::new();
    let mut db = Database::create_in(&fs, Path::new(DB), 4).unwrap();
    numbers(&mut db, 300);
    let before = state(&mut db);
    fs.fail_after(0);
    let err = run(&mut db, "UPDATE t SET v = v + 1, s = 'changed'").unwrap_err();
    assert!(err.to_string().contains("simulated crash"), "{err}");
    fs.fail_never();
    assert_eq!(state(&mut db), before);
    ok(&mut db, "UPDATE t SET v = v + 1 WHERE id = 1");
    db.check_tables().unwrap();
    db.close().unwrap();
    let mut db = Database::open_in(&fs, Path::new(DB), 4).unwrap();
    assert_eq!(rows(&mut db, "SELECT v FROM t WHERE id = 1"), ["2"]);
}

#[test]
fn a_failed_statement_restores_the_catalog_in_memory() {
    let fs = MemFs::new();
    let mut db = mem_db(&fs, &[]);
    numbers(&mut db, 5);
    ok(&mut db, "INSERT INTO t VALUES (6, 5, 'same v')");
    let before = state(&mut db);
    let err = run(&mut db, "CREATE UNIQUE INDEX t_v_unique ON t (v)").unwrap_err();
    assert!(matches!(err, Error::Constraint(_)), "{err}");
    assert_eq!(state(&mut db), before);
    assert!(db.index("t_v_unique").is_err());
    // A DROP TABLE inside a transaction that is rolled back: the table is back, in
    // memory and on disk, and still works.
    db.begin().unwrap();
    db.drop_table("t").unwrap();
    assert!(db.table("t").is_err());
    db.rollback();
    assert_eq!(state(&mut db), before);
    ok(&mut db, "INSERT INTO t VALUES (7, 7, 'after')");
    db.check_tables().unwrap();
}

#[test]
fn a_statement_larger_than_the_limit_is_refused_whole() {
    let fs = MemFs::new();
    let mut db = mem_db(&fs, &[]);
    numbers(&mut db, 200);
    let before = state(&mut db);
    db.set_max_transaction_pages(8);
    let err = run(
        &mut db,
        "UPDATE t SET s = 'a much longer text than before, to move rows'",
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("the statement changes more than 8 pages (0 MiB)"),
        "{err}"
    );
    assert_eq!(state(&mut db), before);
    // A smaller statement still works.
    ok(&mut db, "UPDATE t SET s = 'x' WHERE id = 3");
    db.check_tables().unwrap();
}

#[test]
fn a_read_only_database_reads_and_refuses_changes() {
    let fs = MemFs::new();
    let mut db = mem_db(&fs, &[]);
    numbers(&mut db, 20);
    let expected = state(&mut db);
    std::mem::forget(db); // crash: the data is only in the log
    fs.crash(Crash::KeepAll);
    let data = fs.read(DB).unwrap();

    let mut db = Database::open_read_only_in(&fs, Path::new(DB), 64).unwrap();
    assert!(db.log_report().transactions >= 22);
    assert_eq!(state(&mut db), expected);
    let err = run(&mut db, "INSERT INTO t VALUES (99, 1, 'x')").unwrap_err();
    assert!(err.to_string().contains("read-only"), "{err}");
    db.check_tables().unwrap();
    db.close().unwrap();
    assert_eq!(fs.read(DB).unwrap(), data, "nothing was written");
}

/// Small deterministic random-number generator (xorshift).
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// A fixed list of statements that all succeed when run in order: inserts of many
/// rows (some long, so pages split and the file grows), updates that move rows,
/// deletes, and index and table changes.
fn workload() -> Vec<String> {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut out = vec![
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER NOT NULL, s TEXT)".to_string(),
        "CREATE INDEX t_v ON t (v)".to_string(),
    ];
    let mut next_id = 1;
    let mut u_exists = false;
    for n in 0..36 {
        let statement = match n % 9 {
            0..=2 => {
                let count = 1 + rng.below(40);
                let values: Vec<String> = (0..count)
                    .map(|_| {
                        let id = next_id;
                        next_id += 1;
                        let text = "x".repeat(rng.below(300) as usize);
                        format!("({id}, {}, '{text}')", rng.below(50))
                    })
                    .collect();
                format!("INSERT INTO t VALUES {}", values.join(", "))
            }
            3 => format!(
                "UPDATE t SET s = '{}', v = v + 1 WHERE v < {}",
                "y".repeat(rng.below(400) as usize),
                rng.below(50)
            ),
            4 => format!("DELETE FROM t WHERE v = {}", rng.below(50)),
            5 => {
                u_exists = !u_exists;
                if u_exists {
                    "CREATE TABLE u (id INTEGER PRIMARY KEY, w TEXT)".to_string()
                } else {
                    "DROP TABLE u".to_string()
                }
            }
            6 if !u_exists => format!("DELETE FROM t WHERE id = {}", rng.below(next_id)),
            6 => format!(
                "INSERT INTO u VALUES ({n}, '{}')",
                "z".repeat(rng.below(1000) as usize)
            ),
            7 if n % 18 == 7 => "CREATE INDEX t_s ON t (s)".to_string(),
            7 => "DROP INDEX t_s".to_string(),
            _ => format!("UPDATE t SET v = v - 1 WHERE id > {}", rng.below(next_id)),
        };
        out.push(statement);
    }
    out
}

/// Runs the workload on a new database. Returns how many statements returned `Ok`
/// before the first failure, or `None` if the database itself could not be created.
fn run_workload(fs: &MemFs, statements: &[String]) -> Option<usize> {
    let mut db = Database::create_in(fs, Path::new(DB), 16).ok()?;
    for (n, sql) in statements.iter().enumerate() {
        if run(&mut db, sql).is_err() {
            std::mem::forget(db); // the process dies here
            return Some(n);
        }
    }
    let _ = db.close();
    Some(statements.len())
}

#[test]
fn a_crash_at_any_moment_keeps_whole_statements() {
    let statements = workload();
    // The state after each prefix of the workload, from a run with no crash.
    let fs = MemFs::new();
    let mut db = Database::create_in(&fs, Path::new(DB), 16).unwrap();
    let mut states = vec![state(&mut db)];
    for sql in &statements {
        ok(&mut db, sql);
        states.push(state(&mut db));
    }
    db.close().unwrap();
    let total = fs.steps();
    assert!(total > 200, "the workload makes only {total} steps");

    let crashes = 80;
    let mut seen_states = std::collections::BTreeSet::new();
    for k in 0..crashes {
        let step = total * k / crashes + k % 3;
        let fs = MemFs::new();
        fs.fail_after(step);
        let Some(returned) = run_workload(&fs, &statements) else {
            continue;
        };
        // Mostly random losses and tears; every fourth crash loses the first unsynced
        // write of each file and keeps the rest (a disk that reordered them).
        fs.crash(if k % 4 == 3 {
            Crash::LoseFirst
        } else {
            Crash::Random(k + 1)
        });
        let context = format!("crash at step {step} of {total}");
        // Reads only until the next commit: `check_tables` checkpoints, which would
        // repair what that commit must cope with.
        let mut db = Database::open_in(&fs, Path::new(DB), 16)
            .unwrap_or_else(|e| panic!("{context}: open failed: {e}"));
        let now = state(&mut db);
        // The state after every statement that returned; the statement that was
        // running may also have committed (a failure after its log reached the disk),
        // but never one after it. (Two neighbouring states can be equal: a statement
        // that matches no rows changes nothing.)
        let at = [returned, returned + 1]
            .into_iter()
            .find(|&at| states.get(at) == Some(&now))
            .unwrap_or_else(|| {
                let other = states.iter().position(|s| *s == now);
                panic!("{context}: {returned} statements returned, state after {other:?}")
            });
        seen_states.insert(at);
        // The database keeps working: a statement right after recovery survives the
        // next crash, and then every table and index checks out.
        ok(&mut db, "CREATE TABLE after_crash (id INTEGER PRIMARY KEY)");
        ok(&mut db, "INSERT INTO after_crash VALUES (1)");
        std::mem::forget(db);
        fs.crash(Crash::LoseAll);
        let mut db = Database::open_in(&fs, Path::new(DB), 16)
            .unwrap_or_else(|e| panic!("{context}: open after the next crash: {e}"));
        assert_eq!(
            rows(&mut db, "SELECT id FROM after_crash"),
            ["1"],
            "{context}"
        );
        let report = db
            .check_tables()
            .unwrap_or_else(|e| panic!("{context}: check failed: {e}"));
        assert_eq!(report.unreachable_pages, 0, "{context}: pages leaked");
        db.close().unwrap();
    }
    assert!(
        seen_states.len() > statements.len() / 2,
        "crashes landed after only {} different statements",
        seen_states.len()
    );
}

#[test]
fn keys_move_between_rows_that_also_move_to_other_pages() {
    let fs = MemFs::new();
    let mut db = mem_db(
        &fs,
        &[
            "CREATE TABLE t (id INTEGER PRIMARY KEY, code INTEGER, pad TEXT)",
            "CREATE UNIQUE INDEX t_code ON t (code)",
        ],
    );
    for id in 1..=60 {
        ok(
            &mut db,
            &format!("INSERT INTO t VALUES ({id}, {}, 'p')", 1000 + id),
        );
    }
    // Every key and code moves to the next row's, and every row grows past what its
    // page can hold, so rows move (new row ids) while their keys move.
    let pad = "x".repeat(300);
    ok(
        &mut db,
        &format!("UPDATE t SET id = id + 1, code = code - 1, pad = '{pad}'"),
    );
    db.check_tables().unwrap();
    assert_eq!(
        rows(
            &mut db,
            "SELECT MIN(id), MAX(id), MIN(code), MAX(code) FROM t"
        ),
        vec!["2,61,1000,1059"]
    );
    // Swap the first and last code inside a transaction, with a failed statement in
    // between that must not disturb it.
    ok(&mut db, "BEGIN");
    ok(
        &mut db,
        "UPDATE t SET code = 2059 - code WHERE id = 2 OR id = 61",
    );
    let err = run(&mut db, "UPDATE t SET code = 1002 WHERE id = 3").unwrap_err();
    assert!(matches!(err, Error::Constraint(_)), "{err}");
    ok(&mut db, "COMMIT");
    assert_eq!(
        rows(
            &mut db,
            "SELECT id, code FROM t WHERE id = 2 OR id = 61 ORDER BY id"
        ),
        vec!["2,1059", "61,1000"]
    );
    db.check_tables().unwrap();
    db.close().unwrap();
    let mut db = Database::open_in(&fs, Path::new(DB), 64).unwrap();
    db.check_tables().unwrap();
    assert_eq!(rows(&mut db, "SELECT COUNT(*) FROM t"), vec!["60"]);
}

#[test]
fn begin_groups_statements_and_rollback_drops_them_all() {
    let fs = MemFs::new();
    let mut db = mem_db(&fs, &["CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)"]);
    ok(&mut db, "INSERT INTO t VALUES (1, 1)");
    let before = state(&mut db);
    ok(&mut db, "BEGIN");
    for id in 2..200 {
        ok(&mut db, &format!("INSERT INTO t VALUES ({id}, {id})"));
    }
    ok(&mut db, "CREATE TABLE u (id INTEGER PRIMARY KEY)");
    ok(&mut db, "UPDATE t SET v = 0");
    ok(&mut db, "ROLLBACK");
    assert_eq!(state(&mut db), before);
    // Committed: one fsync for the whole transaction.
    let syncs = fs.steps();
    ok(&mut db, "BEGIN");
    for id in 2..50 {
        ok(&mut db, &format!("INSERT INTO t VALUES ({id}, {id})"));
    }
    let during = fs.steps();
    assert_eq!(during, syncs, "nothing written before COMMIT");
    ok(&mut db, "COMMIT");
    assert!(fs.steps() > during);
    drop(db);
    let mut db = Database::open_in(&fs, Path::new(DB), 64).unwrap();
    assert_eq!(rows(&mut db, "SELECT COUNT(*) FROM t"), vec!["49"]);
}

/// Transactions of several statements, some of which fail on purpose (a duplicate
/// key, a division by zero); each ends with COMMIT, or ROLLBACK every fifth.
fn transaction_workload() -> Vec<Vec<String>> {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let mut groups = vec![vec![
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER NOT NULL, s TEXT)".to_string(),
        "CREATE UNIQUE INDEX t_v ON t (v)".to_string(),
    ]];
    let mut next_id = 1;
    for g in 0..24 {
        let mut group = vec!["BEGIN".to_string()];
        for n in 0..1 + rng.below(5) {
            group.push(match (g + n) % 5 {
                0 | 1 => {
                    let rows: Vec<String> = (0..1 + rng.below(25))
                        .map(|_| {
                            let id = next_id;
                            next_id += 1;
                            format!(
                                "({id}, {}, '{}')",
                                id * 10,
                                "x".repeat(rng.below(300) as usize)
                            )
                        })
                        .collect();
                    format!("INSERT INTO t VALUES {}", rows.join(", "))
                }
                2 => "INSERT INTO t VALUES (1, 5, 'clash')".to_string(), // fails if 1 exists
                3 => format!(
                    "UPDATE t SET v = v + 1, s = '{}' WHERE id > {}",
                    "y".repeat(rng.below(200) as usize),
                    rng.below(next_id)
                ),
                _ => format!("UPDATE t SET v = v / 0 WHERE id = {}", rng.below(next_id)),
            });
        }
        group.push(if g % 5 == 4 { "ROLLBACK" } else { "COMMIT" }.to_string());
        groups.push(group);
    }
    groups
}

/// Runs the groups until the disk fails (an I/O error: the process dies there).
/// Other errors are the statements meant to fail. Returns how many groups finished.
fn run_transactions(fs: &MemFs, groups: &[Vec<String>]) -> Option<usize> {
    let mut db = Database::create_in(fs, Path::new(DB), 16).ok()?;
    for (n, group) in groups.iter().enumerate() {
        for sql in group {
            if let Err(Error::Io(_)) = run(&mut db, sql) {
                std::mem::forget(db);
                return Some(n);
            }
        }
    }
    let _ = db.close();
    Some(groups.len())
}

#[test]
fn a_crash_keeps_whole_committed_transactions_and_nothing_else() {
    let groups = transaction_workload();
    let fs = MemFs::new();
    let mut db = Database::create_in(&fs, Path::new(DB), 16).unwrap();
    let mut states = vec![state(&mut db)];
    let mut failed_inside = 0;
    for group in &groups {
        for sql in group {
            match run(&mut db, sql) {
                Ok(_) => {}
                Err(Error::Io(e)) => panic!("{sql}: {e}"),
                Err(_) => failed_inside += 1,
            }
        }
        assert!(!db.in_transaction());
        states.push(state(&mut db));
    }
    db.close().unwrap();
    assert!(
        failed_inside > 10,
        "only {failed_inside} statements failed on purpose"
    );
    let total = fs.steps();
    let crashes = 60;
    let mut seen = std::collections::BTreeSet::new();
    for k in 0..crashes {
        let step = total * k / crashes + k % 5;
        let fs = MemFs::new();
        fs.fail_after(step);
        let Some(finished) = run_transactions(&fs, &groups) else {
            continue;
        };
        fs.crash(if k % 3 == 2 {
            Crash::LoseFirst
        } else {
            Crash::Random(k + 7)
        });
        let context = format!("crash at step {step} of {total}");
        let mut db = Database::open_in(&fs, Path::new(DB), 16)
            .unwrap_or_else(|e| panic!("{context}: open failed: {e}"));
        let now = state(&mut db);
        // Every finished transaction, and perhaps the one whose COMMIT was running;
        // never a part of one.
        let at = [finished, finished + 1]
            .into_iter()
            .find(|&at| states.get(at) == Some(&now))
            .unwrap_or_else(|| {
                let other = states.iter().position(|s| *s == now);
                panic!("{context}: {finished} transactions finished, state after {other:?}")
            });
        seen.insert(at);
        let report = db
            .check_tables()
            .unwrap_or_else(|e| panic!("{context}: check failed: {e}"));
        assert_eq!(report.unreachable_pages, 0, "{context}: pages leaked");
        db.close().unwrap();
    }
    assert!(
        seen.len() > groups.len() / 3,
        "crashes landed after only {} transactions",
        seen.len()
    );
}
