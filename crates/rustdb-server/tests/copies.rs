//! Copies of a served database (Phase 14 design note §6), with real servers and files.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustdb_catalog::{restore, Value};
use rustdb_common::Error;
use rustdb_execution::{Engine, Session, StatementResult};
use rustdb_protocol::{Client, Login};
use rustdb_server::{fetch_copy, Config, Follow, Server};
use rustdb_storage::{HistoryOptions, OsFs};

struct Folder(PathBuf);

impl Folder {
    fn new() -> Folder {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rustdb-copies-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Folder(dir)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn create(&self, sql: &str) {
        let mut session = Session::new();
        session.open(self.file("main.rdb")).unwrap();
        for result in session.execute(sql) {
            result.unwrap();
        }
        session.close().unwrap();
    }

    fn main_on(&self, port: u16) -> Test {
        let options = HistoryOptions::new(self.file("history"), Duration::from_secs(86_400));
        let engine = Engine::open_with_history(self.file("main.rdb"), options).unwrap();
        Test::start(engine, port, None)
    }

    fn copy_of(&self, name: &str, from: &Follow) -> Test {
        Test::start(
            Engine::open(self.file(name)).unwrap(),
            0,
            Some(from.clone()),
        )
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Test {
    server: Server,
    log: Arc<Mutex<Vec<String>>>,
}

impl Test {
    fn start(engine: Engine, port: u16, follow: Option<Follow>) -> Test {
        let log = Arc::new(Mutex::new(Vec::new()));
        let lines = Arc::clone(&log);
        let config = Config {
            address: ([127, 0, 0, 1], port).into(),
            log: Arc::new(move |line| lines.lock().unwrap().push(line.to_string())),
            follow,
            ..Config::default()
        };
        // The port of a server just stopped can take a moment to be free.
        let start = Instant::now();
        let server = loop {
            match Server::start(engine.clone(), config.clone()) {
                Ok(server) => break server,
                Err(e) => assert!(start.elapsed() < Duration::from_secs(20), "{e}"),
            }
            thread::sleep(Duration::from_millis(50));
        };
        drop(engine);
        Test { server, log }
    }

    fn follow(&self, login: Login) -> Follow {
        Follow {
            address: self.server.address().to_string(),
            login,
        }
    }

    fn client(&self) -> Client {
        self.client_as(&Login::default())
    }

    fn client_as(&self, login: &Login) -> Client {
        Client::connect(&self.server.address().to_string(), login).unwrap()
    }

    fn logged(&self, text: &str) -> bool {
        self.log.lock().unwrap().iter().any(|l| l.contains(text))
    }
}

fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < Duration::from_secs(30), "{what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn run(client: &mut Client, sql: &str) -> Result<StatementResult, Error> {
    client.execute(sql).unwrap().pop().unwrap()
}

fn rows(client: &mut Client, sql: &str) -> Vec<Vec<Value>> {
    match run(client, sql).unwrap() {
        StatementResult::Rows { rows, .. } => rows,
        other => panic!("{other:?}"),
    }
}

fn number(client: &mut Client, sql: &str) -> i64 {
    match rows(client, sql)[0][0] {
        Value::Integer(n) => n,
        ref other => panic!("{other:?}"),
    }
}

/// The value of a line of SHOW STATUS whose name begins like this.
fn status(client: &mut Client, name: &str) -> String {
    let all = rows(client, "SHOW STATUS");
    let found = all.iter().find_map(|row| match &row[..] {
        [Value::Text(n), Value::Text(v)] if n.starts_with(name) => Some(v.clone()),
        _ => None,
    });
    found.unwrap_or_else(|| panic!("no {name}: {all:?}"))
}

fn error<T>(result: Result<T, Error>) -> String {
    match result {
        Ok(_) => panic!("it worked"),
        Err(e) => e.to_string(),
    }
}

const TABLE: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER, text TEXT);";

/// Writes until told to stop: every commit keeps the sum of n at 0. Returns how many.
fn writer(client: Client, stop: &Arc<AtomicBool>) -> thread::JoinHandle<i64> {
    let (mut client, stop) = (client, Arc::clone(stop));
    thread::spawn(move || {
        let mut n = 0;
        while !stop.load(Ordering::SeqCst) {
            n += 1;
            let text = "x".repeat(500);
            run(
                &mut client,
                &format!(
                    "INSERT INTO t VALUES ({}, {n}, '{text}'), ({}, -{n}, 'y')",
                    2 * n,
                    2 * n + 1
                ),
            )
            .unwrap();
        }
        n
    })
}

#[test]
fn a_copy_is_fetched_follows_and_takes_over() {
    let folder = Folder::new();
    folder.create(TABLE);
    let main = folder.main_on(0);
    let port = main.server.address().port();
    let from = main.follow(Login::default());
    let stop = Arc::new(AtomicBool::new(false));
    let writing = writer(main.client(), &stop);
    let mut on_main = main.client();
    until("some rows", || {
        number(&mut on_main, "SELECT COUNT(*) FROM t") > 200
    });

    // Fetched and followed while the other goes on.
    let report = fetch_copy(&folder.file("copy.rdb"), &from).unwrap();
    assert!(report.tables.rows >= 200, "{report}");
    let copy = folder.copy_of("copy.rdb", &from);
    let mut on_copy = copy.client();
    let first = number(&mut on_copy, "SELECT COUNT(*) FROM t");
    // Every look sees whole commits only.
    until("it follows", || {
        assert_eq!(number(&mut on_copy, "SELECT SUM(n) FROM t"), 0);
        number(&mut on_copy, "SELECT COUNT(*) FROM t") > first + 200
    });
    stop.store(true, Ordering::SeqCst);
    let commits = writing.join().unwrap();
    let same = |a: &mut Client, b: &mut Client| {
        until("the same", || {
            rows(a, "SELECT * FROM t ORDER BY id") == rows(b, "SELECT * FROM t ORDER BY id")
        });
    };
    same(&mut on_main, &mut on_copy);
    assert_eq!(number(&mut on_copy, "SELECT COUNT(*) FROM t"), 2 * commits);

    // What a table is comes along, and users of it on the copy see it.
    run(
        &mut on_main,
        "CREATE TABLE u (a INTEGER); INSERT INTO u VALUES (7)",
    )
    .unwrap();
    run(&mut on_main, "CREATE INDEX by_n ON t (n); DROP TABLE t").unwrap();
    until("u", || {
        run(&mut on_copy, "SELECT a FROM u").is_ok()
            && run(&mut on_copy, "SELECT n FROM t").is_err()
    });

    // Both know how it is going.
    until("up to date", || {
        status(&mut on_main, "copy at") == "up to date"
    });
    until("up to date too", || {
        status(&mut on_copy, "follows") == "up to date"
    });
    assert!(status(&mut on_copy, "role").starts_with("copy"));
    assert_eq!(status(&mut on_main, "role"), "main database");
    assert!(status(&mut on_main, "history").contains(", to 20"));

    // It cannot be changed, and says why.
    let err = error(run(&mut on_copy, "INSERT INTO u VALUES (8)"));
    assert!(err.contains("make the change there"), "{err}");
    assert!(error(run(&mut on_copy, "BEGIN")).contains("PROMOTE"));
    assert!(error(run(&mut on_main, "PROMOTE")).contains("nothing to promote"));

    // The main server goes away and comes back: the copy finds it by itself.
    drop(on_main);
    main.server.stop().unwrap();
    until("trouble", || {
        status(&mut on_copy, "follows").contains("not connected")
    });
    assert_eq!(number(&mut on_copy, "SELECT a FROM u"), 7);
    let main = folder.main_on(port);
    let mut on_main = main.client();
    run(&mut on_main, "INSERT INTO u VALUES (35)").unwrap();
    until("again", || {
        number(&mut on_copy, "SELECT SUM(a) FROM u") == 42
    });

    // The copy restarts, and goes on where it was.
    drop(on_copy);
    copy.server.stop().unwrap();
    run(&mut on_main, "INSERT INTO u VALUES (58)").unwrap();
    let copy = folder.copy_of("copy.rdb", &from);
    let mut on_copy = copy.client();
    until("caught up", || {
        number(&mut on_copy, "SELECT SUM(a) FROM u") == 100
    });

    // It takes over, while the other lives: from here on they are two databases.
    run(&mut on_copy, "PROMOTE").unwrap();
    run(&mut on_copy, "INSERT INTO u VALUES (1000)").unwrap();
    run(&mut on_main, "INSERT INTO u VALUES (1)").unwrap();
    until("the end", || copy.logged("it was promoted"));
    assert_eq!(number(&mut on_copy, "SELECT SUM(a) FROM u"), 1100);
    assert_eq!(number(&mut on_main, "SELECT SUM(a) FROM u"), 101);
    until("gone", || {
        !rows(&mut on_main, "SHOW STATUS")
            .iter()
            .any(|r| r[0].to_string().starts_with("copy at"))
    });
    drop((on_copy, on_main));
    copy.server.stop().unwrap();
    main.server.stop().unwrap();
    for name in ["main.rdb", "copy.rdb"] {
        let mut session = Session::new();
        session.open(folder.file(name)).unwrap();
        session.check_tables().unwrap();
    }
}

#[test]
fn a_restore_from_a_running_servers_history() {
    let folder = Folder::new();
    folder.create(TABLE);
    let main = folder.main_on(0);
    let mut client = main.client();
    let fetched = folder.file("start.rdb");
    fetch_copy(&fetched, &main.follow(Login::default())).unwrap();
    // A backup made from a copy is one of the main database.
    let backup = folder.file("backup.rdb");
    rustdb_catalog::copy_file(&OsFs, &fetched, &backup).unwrap();
    thread::sleep(Duration::from_millis(5));
    for n in 0..50 {
        run(&mut client, &format!("INSERT INTO t VALUES ({n}, 1, 'x')")).unwrap();
    }
    let before = rustdb_common::time::unix_millis();
    thread::sleep(Duration::from_millis(20));
    run(&mut client, "DELETE FROM t").unwrap();
    let count = |name: &str| {
        let mut session = Session::new();
        session.open(folder.file(name)).unwrap();
        match session
            .execute("SELECT COUNT(*) FROM t")
            .pop()
            .unwrap()
            .unwrap()
        {
            StatementResult::Rows { rows, .. } => rows[0][0].clone(),
            other => panic!("{other:?}"),
        }
    };
    let make = |name: &str, until| {
        let history = folder.file("history");
        restore(&OsFs, &backup, &folder.file(name), &history, until).unwrap()
    };
    assert!(make("before.rdb", Some(before)).more);
    make("now.rdb", None);
    assert_eq!(count("before.rdb"), Value::Integer(50));
    assert_eq!(count("now.rdb"), Value::Integer(0));
}

#[test]
fn only_administrators_make_copies_and_only_where_it_fits() {
    let folder = Folder::new();
    folder.create(TABLE);
    folder.create(
        "CREATE USER root PASSWORD 'r00t-secret' ADMIN; CREATE USER ann PASSWORD 'ann-secret';",
    );
    let login = |user: &str, password: &str| Login {
        user: user.into(),
        password: Some(password.into()),
        trust: None,
    };
    let root = login("root", "r00t-secret");
    let main = folder.main_on(0);
    let target = folder.file("copy.rdb");
    let err = error(fetch_copy(
        &target,
        &main.follow(login("ann", "ann-secret")),
    ));
    assert!(err.contains("only administrators"), "{err}");
    assert!(!target.exists() && !Path::new(&format!("{}.partial", target.display())).exists());
    fetch_copy(&target, &main.follow(root.clone())).unwrap();
    assert!(error(fetch_copy(&target, &main.follow(root.clone()))).contains("already exists"));

    // The users come along. Whoever is no administrator any more, follows no more.
    let copy = folder.copy_of("copy.rdb", &main.follow(root.clone()));
    until("following", || copy.logged("following"));
    let mut ann = copy.client_as(&login("ann", "ann-secret"));
    assert!(error(run(&mut ann, "PROMOTE")).contains("only administrators"));
    let mut on_main = main.client_as(&root);
    run(
        &mut on_main,
        "CREATE USER boss PASSWORD 'boss-secret' ADMIN",
    )
    .unwrap();
    let mut boss = main.client_as(&login("boss", "boss-secret"));
    run(&mut boss, "ALTER USER root PASSWORD 'another-one'").unwrap();
    until("refused", || copy.logged("not following"));
    drop(ann);
    copy.server.stop().unwrap();

    // Another history: not the same database.
    let other = Folder::new();
    other.create(TABLE);
    let main = other.main_on(0);
    let copy = folder.copy_of("copy.rdb", &main.follow(Login::default()));
    until("refused", || {
        copy.logged("the copy is not of this database")
    });
    copy.server.stop().unwrap();

    // Without a history there is nothing to follow.
    drop(main);
    let main = Test::start(Engine::open(other.file("main.rdb")).unwrap(), 0, None);
    let err = error(fetch_copy(
        &other.file("c.rdb"),
        &main.follow(Login::default()),
    ));
    assert!(err.contains("--history DIR"), "{err}");
}

#[test]
fn a_copy_that_was_away_too_long_says_so() {
    let folder = Folder::new();
    folder.create(TABLE);
    let main = folder.main_on(0);
    let from = main.follow(Login::default());
    let port = main.server.address().port();
    fetch_copy(&folder.file("copy.rdb"), &from).unwrap();
    run(&mut main.client(), "INSERT INTO t VALUES (1, 1, 'x')").unwrap();
    main.server.stop().unwrap();
    // Changed without a history, and the old one is gone.
    folder.create("INSERT INTO t VALUES (2, 1, 'x');");
    std::fs::remove_dir_all(folder.file("history")).unwrap();
    let main = folder.main_on(port);
    let copy = folder.copy_of("copy.rdb", &from);
    until("told", || copy.logged("begins with LSN"));
    let mut client = copy.client();
    assert_eq!(number(&mut client, "SELECT COUNT(*) FROM t"), 0);
    assert!(status(&mut client, "follows").contains("not connected"));
    drop(client);
    let start = Instant::now();
    copy.server.stop().unwrap();
    main.server.stop().unwrap();
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn damage_in_the_history_reaches_no_copy() {
    let folder = Folder::new();
    folder.create(TABLE);
    let main = folder.main_on(0);
    let from = main.follow(Login::default());
    fetch_copy(&folder.file("copy.rdb"), &from).unwrap();
    let mut client = main.client();
    for n in 0..20 {
        run(&mut client, &format!("INSERT INTO t VALUES ({n}, 1, 'x')")).unwrap();
    }
    let history = std::fs::read_dir(folder.file("history")).unwrap();
    let file = history.last().unwrap().unwrap().path();
    let mut bytes = std::fs::read(&file).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 4;
    std::fs::write(&file, bytes).unwrap();
    let copy = folder.copy_of("copy.rdb", &from);
    until("told", || copy.logged("the history is damaged after LSN"));
    let there = number(&mut copy.client(), "SELECT COUNT(*) FROM t");
    assert!((1..20).contains(&there), "{there}");
}

#[test]
fn a_copy_that_is_ahead_of_a_server_put_back_says_so() {
    let folder = Folder::new();
    folder.create(TABLE);
    folder.main_on(0).server.stop().unwrap();
    let saved = std::fs::read(folder.file("main.rdb")).unwrap();
    let main = folder.main_on(0);
    let from = main.follow(Login::default());
    fetch_copy(&folder.file("copy.rdb"), &from).unwrap();
    let copy = folder.copy_of("copy.rdb", &from);
    run(&mut main.client(), "INSERT INTO t VALUES (1, 1, 'x')").unwrap();
    until("followed", || {
        number(&mut copy.client(), "SELECT COUNT(*) FROM t") == 1
    });
    copy.server.stop().unwrap();
    main.server.stop().unwrap();

    // Somebody puts an older file back and throws the history away.
    std::fs::write(folder.file("main.rdb"), saved).unwrap();
    std::fs::remove_file(folder.file("main.rdb-wal")).unwrap();
    std::fs::remove_dir_all(folder.file("history")).unwrap();
    let main = folder.main_on(0);
    let copy = folder.copy_of("copy.rdb", &main.follow(Login::default()));
    until("told", || {
        copy.logged("the copy has changes that this server does not have")
    });
}
