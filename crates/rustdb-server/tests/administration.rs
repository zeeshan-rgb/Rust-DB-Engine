//! Backups of a served database, and the statements for administrators
//! (docs/phase11/BACKUP_DESIGN.md), while clients work.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustdb_catalog::{Database, Row, Value};
use rustdb_common::{Error, Result};
use rustdb_execution::{Engine, Session, StatementResult};
use rustdb_protocol::{Client, Login};
use rustdb_server::{Backups, Config, Server};

const PASSWORD: &str = "a long password";
const ACCOUNTS: i64 = 200;

struct Test {
    dir: PathBuf,
    server: Option<Server>,
    lines: Arc<Mutex<Vec<String>>>,
}

impl Test {
    fn new(name: &str, setup: &str, change: impl FnOnce(&mut Config, &Path)) -> Test {
        let dir = std::env::temp_dir().join(format!("rustdb-admin-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("backups")).unwrap();
        let engine = Engine::create(dir.join("shop.rdb")).unwrap();
        for result in Session::connect(&engine).execute(setup) {
            result.unwrap();
        }
        let lines: Arc<Mutex<Vec<String>>> = Arc::default();
        let (log, audit) = (Arc::clone(&lines), Arc::clone(&lines));
        let mut config = Config {
            address: "127.0.0.1:0".parse().unwrap(),
            log: Arc::new(move |line| log.lock().unwrap().push(line.into())),
            audit: Arc::new(move |line| audit.lock().unwrap().push(format!("audit {line}"))),
            ..Config::default()
        };
        change(&mut config, &dir.join("backups"));
        let server = Some(Server::start(engine, config).unwrap());
        Test { dir, server, lines }
    }

    fn client(&self, user: &str) -> Client {
        let login = Login {
            user: user.into(),
            password: (!user.is_empty()).then(|| PASSWORD.into()),
            trust: None,
        };
        let address = self.server.as_ref().unwrap().address().to_string();
        Client::connect(&address, &login).unwrap()
    }

    fn backups(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.dir.join("backups"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn until(&self, what: &str, mut ready: impl FnMut() -> bool) {
        let start = Instant::now();
        while !ready() {
            let lines = self.lines.lock().unwrap().clone();
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "{what}: {lines:?}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn logged(&self, text: &str) -> bool {
        self.lines.lock().unwrap().iter().any(|l| l.contains(text))
    }
}

impl Drop for Test {
    fn drop(&mut self) {
        drop(self.server.take());
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn folder(config: &mut Config, folder: &Path) {
    config.backups = Some(Backups {
        folder: folder.into(),
        every: None,
        keep: None,
    });
}

fn run(client: &mut Client, sql: &str) -> Result<StatementResult> {
    client.execute(sql)?.pop().expect("one result")
}

fn rows(client: &mut Client, sql: &str) -> Vec<Row> {
    match run(client, sql).unwrap() {
        StatementResult::Rows { rows, .. } => rows,
        other => panic!("{sql}: {other:?}"),
    }
}

fn users() -> String {
    format!(
        "CREATE TABLE t (n INTEGER); CREATE USER root PASSWORD '{PASSWORD}' ADMIN; \
         CREATE USER ann PASSWORD '{PASSWORD}'; GRANT ALL ON t TO ann"
    )
}

/// Accounts with 100 each, and rows that make the file some megabytes long.
fn bank() -> String {
    let values = |range: std::ops::Range<i64>, value: &str| {
        let rows: Vec<String> = range.map(|n| format!("({n}, {value})")).collect();
        rows.join(", ")
    };
    let mut sql = format!(
        "CREATE TABLE accounts (id INTEGER PRIMARY KEY, balance INTEGER); \
         INSERT INTO accounts VALUES {}; CREATE TABLE filler (id INTEGER PRIMARY KEY, s TEXT);",
        values(0..ACCOUNTS, "100")
    );
    let text = format!("'{}'", "x".repeat(500));
    for n in 0..20 {
        sql += &format!(
            "INSERT INTO filler VALUES {};",
            values(n * 500..(n + 1) * 500, &text)
        );
    }
    sql
}

/// A backup has the state after some commit: the sum is right, and the two halves of
/// every transfer, which are far apart, are both there or both not.
#[test]
fn every_backup_holds_one_moment_while_money_moves() {
    let test = Test::new("money", &bank(), folder);
    let done = AtomicBool::new(false);
    thread::scope(|scope| {
        for t in 0..4 {
            let (mut client, done) = (test.client(""), &done);
            scope.spawn(move || {
                let mut n: i64 = t;
                while !done.load(Ordering::Relaxed) {
                    n = (n * 7_919 + 13) % 1_000_003;
                    let (from, to, page) = (n % ACCOUNTS, n / 7 % ACCOUNTS, n % 10_000);
                    let results = client
                        .execute(&format!(
                            "BEGIN; \
                             UPDATE accounts SET balance = balance - 1 WHERE id = {from}; \
                             UPDATE filler SET s = 'y{n}' WHERE id = {page}; \
                             UPDATE accounts SET balance = balance + 1 WHERE id = {to}; {}",
                            if n % 5 == 0 { "ROLLBACK" } else { "COMMIT" }
                        ))
                        .unwrap();
                    assert!(
                        results
                            .iter()
                            .all(|r| matches!(r, Ok(_) | Err(Error::Busy(_)))),
                        "{results:?}"
                    );
                    if results.iter().any(Result::is_err) {
                        let _ = client.execute("ROLLBACK");
                    }
                }
            });
        }
        let mut client = test.client("");
        for n in 0..6 {
            match run(&mut client, &format!("BACKUP TO 'b{n}'")) {
                Ok(StatementResult::Done { message }) => {
                    assert!(message.contains("2 tables, 10200 rows"), "{message}")
                }
                other => {
                    done.store(true, Ordering::Relaxed);
                    panic!("{other:?}")
                }
            }
        }
        done.store(true, Ordering::Relaxed);
    });
    assert_eq!(test.backups().len(), 6);
    for name in test.backups() {
        let mut db = Database::open(test.dir.join("backups").join(&name)).unwrap();
        db.check_tables().unwrap();
        let mut scan = db.scan("accounts").unwrap();
        let mut sum = 0;
        while let Some((_, row)) = scan.next(&mut db).unwrap() {
            match row[1] {
                Value::Integer(n) => sum += n,
                _ => panic!("{row:?}"),
            }
        }
        assert_eq!(sum, ACCOUNTS * 100, "{name}");
    }
}

#[test]
fn backup_writes_new_files_in_its_folder_only() {
    let test = Test::new("names", "CREATE TABLE t (n INTEGER)", folder);
    let mut client = test.client("");
    let mut error = |sql: &str| run(&mut client, sql).unwrap_err().to_string();
    for bad in ["../x", "a/b", "C:\\x", "nul"] {
        let err = error(&format!("BACKUP TO '{bad}'"));
        assert!(err.contains("cannot be the name"), "{err}");
    }
    let err = error("BACKUP TO 'shop-20260101-000000'");
    assert!(err.contains("deleted automatically"), "{err}");
    assert!(test.backups().is_empty());
    run(&mut client, "BACKUP TO 'one'").unwrap();
    let err = run(&mut client, "BACKUP TO 'one.rdb'").unwrap_err();
    assert!(err.to_string().contains("already exists"), "{err}");
    run(&mut client, "BEGIN").unwrap();
    let err = run(&mut client, "BACKUP").unwrap_err();
    assert!(err.to_string().contains("COMMIT or ROLLBACK"), "{err}");
    run(&mut client, "ROLLBACK").unwrap();
    run(&mut client, "BACKUP").unwrap();
    let names = test.backups();
    assert_eq!(names.len(), 2);
    assert!(
        names[1].starts_with("shop-2") && names[1].len() == 24,
        "{names:?}"
    );
    assert!(test.logged("audit (no login): wrote and checked"));
    assert!(test.logged("audit (no login): backup failed"));

    let test = Test::new("none", "CREATE TABLE t (n INTEGER)", |_, _| {});
    let err = run(&mut test.client(""), "BACKUP").unwrap_err().to_string();
    assert!(err.contains("--backup-dir"), "{err}");

    let engine = Engine::create(test.dir.join("other.rdb")).unwrap();
    let mut config = Config {
        address: "127.0.0.1:0".parse().unwrap(),
        ..Config::default()
    };
    folder(&mut config, &test.dir.join("missing"));
    let err = Server::start(engine, config).err().unwrap().to_string();
    assert!(err.contains("missing does not exist"), "{err}");
}

#[test]
fn backups_are_made_by_themselves_and_old_ones_deleted() {
    let test = Test::new(
        "automatic",
        "CREATE TABLE t (n INTEGER)",
        |config, folder| {
            std::fs::write(folder.join("shop-20200101-000000.rdb"), "old").unwrap();
            std::fs::write(folder.join("shop-notes.rdb"), "mine").unwrap();
            config.backups = Some(Backups {
                folder: folder.into(),
                every: Some(Duration::from_millis(1100)),
                keep: Some(2),
            });
        },
    );
    // The old one is deleted after the second new one.
    test.until("old one deleted", || {
        test.logged("deleted the old backup shop-2020")
    });
    test.until("a new one deleted", || {
        let lines = test.lines.lock().unwrap();
        let deleted = lines.iter().filter(|l| l.contains("deleted the old"));
        deleted.count() >= 2
    });
    let mut client = test.client("");
    let status = rows(&mut client, "SHOW STATUS");
    let last = status.iter().find(|r| r[0] == Value::from("last backup"));
    assert!(last.unwrap()[1].to_string().contains(" shop-2"), "{last:?}");
    let mut test = test;
    test.server.take().unwrap().stop().unwrap();
    let names = test.backups();
    assert!(names.contains(&"shop-notes.rdb".to_string()));
    assert!((3..=4).contains(&names.len()), "{names:?}");
    for name in names.iter().filter(|n| n.starts_with("shop-2")) {
        let mut db = Database::open(test.dir.join("backups").join(name)).unwrap();
        assert_eq!(db.check_tables().unwrap().tables, 1);
    }
}

#[test]
fn a_server_stops_at_once_while_it_waits_for_the_next_backup() {
    let mut test = Test::new("stop", "CREATE TABLE t (n INTEGER)", |config, folder| {
        config.backups = Some(Backups {
            folder: folder.into(),
            every: Some(Duration::MAX),
            keep: None,
        });
    });
    test.until("the first backup", || {
        test.logged("audit (automatic): backup: wrote")
    });
    let start = Instant::now();
    test.server.take().unwrap().stop().unwrap();
    assert!(start.elapsed() < Duration::from_secs(3));
    assert_eq!(test.backups().len(), 1);
}

#[test]
fn an_administrator_sees_and_ends_sessions_even_behind_a_long_statement() {
    let setup = users()
        + "; INSERT INTO t VALUES (1), (2), (3), (4), (5), (6), (7), (8), (9), (10), (11), (12)";
    let mut test = Test::new("sessions", &setup, |config, _| {
        config.statement_timeout = None;
    });
    let mut root = test.client("root");
    let mut busy = test.client("ann");
    let mut writer = test.client("ann");
    run(&mut writer, "BEGIN").unwrap();
    run(&mut writer, "INSERT INTO t VALUES (99)").unwrap();
    let busy = thread::spawn(move || {
        // 12 to the 9th: hours.
        let from = "t a CROSS JOIN t b CROSS JOIN t c CROSS JOIN t d CROSS JOIN t e \
                    CROSS JOIN t f CROSS JOIN t g CROSS JOIN t h CROSS JOIN t i";
        let result = run(&mut busy, &format!("SELECT COUNT(*) FROM {from}"));
        (result, run(&mut busy, "SELECT 1 FROM t"))
    });
    let mut sessions = Vec::new();
    test.until("the long statement", || {
        sessions = rows(&mut root, "SHOW SESSIONS");
        sessions[1][5] != Value::Null
    });
    assert_eq!(sessions.len(), 3);
    let expected = [("root", false), ("ann", false), ("ann", true)];
    for (row, (user, in_transaction)) in sessions.iter().zip(expected) {
        assert_eq!(row[1], Value::from(user));
        assert!(row[2].to_string().contains("127.0.0.1:"), "{row:?}");
        assert_eq!(row[4], Value::Boolean(in_transaction), "{row:?}");
    }
    assert_ne!(sessions[0][5], Value::Null, "this very statement");
    assert_eq!(sessions[2][5], Value::Null, "the writer is idle");
    let names: Vec<Value> = rows(&mut root, "SHOW STATUS")
        .into_iter()
        .map(|mut r| r.remove(0))
        .collect();
    for name in ["version", "file size", "log size", "clients", "statements"] {
        assert!(names.contains(&Value::from(name)), "{name}: {names:?}");
    }

    let err = run(&mut root, &format!("STOP SESSION {}", sessions[0][0])).unwrap_err();
    assert!(err.to_string().contains("your own"), "{err}");
    let err = run(&mut root, "STOP SESSION 999").unwrap_err();
    assert!(err.to_string().contains("no session 999"), "{err}");
    for n in [1, 2] {
        run(&mut root, &format!("STOP SESSION {}", sessions[n][0])).unwrap();
    }
    let (first, second) = busy.join().unwrap();
    assert!(matches!(first, Err(Error::Stopped(_))), "{first:?}");
    let err = second.unwrap_err().to_string();
    assert!(err.contains("an administrator ended"), "{err}");
    let err = run(&mut writer, "COMMIT").unwrap_err().to_string();
    assert!(err.contains("an administrator ended"), "{err}");
    test.until("the others gone", || {
        rows(&mut root, "SHOW SESSIONS").len() == 1
    });
    assert_eq!(rows(&mut root, "SELECT n FROM t WHERE n = 99").len(), 0);
    assert!(test.logged("audit root: stopped session"));
    test.server.take().unwrap().stop().unwrap();
}

#[test]
fn only_administrators_administer() {
    let test = Test::new("rights", &users(), folder);
    let mut ann = test.client("ann");
    for sql in [
        "BACKUP",
        "BACKUP TO 'x'",
        "SHOW STATUS",
        "SHOW SESSIONS",
        "STOP SESSION 1",
    ] {
        let err = run(&mut ann, sql).unwrap_err();
        assert!(matches!(err, Error::Denied(_)), "{sql}: {err}");
    }
    assert!(test.backups().is_empty());
    // A backup knows the users too.
    run(&mut test.client("root"), "BACKUP TO 'x'").unwrap();
    let db = Database::open(test.dir.join("backups/x.rdb")).unwrap();
    assert_eq!(db.users().count(), 2);
}
