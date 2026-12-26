//! The server with real connections (design note §11): the same answers as a session on
//! the file, clients that disappear or misbehave, limits, stopping, and money moved by
//! several clients at once.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustdb_catalog::Value;
use rustdb_common::Error;
use rustdb_execution::{Engine, Session, StatementResult};
use rustdb_protocol::{
    read_message, write_message, Client, Describe, FrameError, Login, Message, MAX_REPLY,
    PROTOCOL_VERSION,
};
use rustdb_server::{Config, Server};

/// A server on a database in a folder of its own.
struct Test {
    dir: PathBuf,
    server: Option<Server>,
    log: Arc<Mutex<Vec<String>>>,
}

impl Test {
    fn new(change: impl FnOnce(&mut Config)) -> Test {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rustdb-server-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let lines = Arc::clone(&log);
        let mut config = Config {
            address: "127.0.0.1:0".parse().unwrap(),
            log: Arc::new(move |line| lines.lock().unwrap().push(line.to_string())),
            ..Config::default()
        };
        change(&mut config);
        let engine = Engine::create(dir.join("t.rdb")).unwrap();
        let server = Some(Server::start(engine, config).unwrap());
        Test { dir, server, log }
    }

    fn server(&self) -> &Server {
        self.server.as_ref().unwrap()
    }

    fn address(&self) -> String {
        self.server().address().to_string()
    }

    fn client(&self) -> Client {
        Client::connect(&self.address(), &Login::default()).unwrap()
    }

    /// A connection without a client, for saying wrong things.
    fn raw(&self) -> TcpStream {
        let stream = TcpStream::connect(self.server().address()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        stream
    }

    fn raw_let_in(&self) -> TcpStream {
        let mut stream = self.raw();
        write_message(&mut stream, &hello()).unwrap();
        assert!(matches!(next(&mut stream), Message::Welcome { .. }));
        stream
    }

    fn until(&self, what: &str, mut ready: impl FnMut() -> bool) {
        let start = Instant::now();
        while !ready() {
            let log = self.log.lock().unwrap().clone();
            assert!(start.elapsed() < Duration::from_secs(20), "{what}: {log:?}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn until_logged(&self, text: &str) {
        self.until(text, || {
            self.log.lock().unwrap().iter().any(|l| l.contains(text))
        });
    }

    /// Stops the server and opens its file, which must be sound.
    fn stopped(&mut self) -> Session {
        self.server.take().unwrap().stop().unwrap();
        let mut session = Session::new();
        session.open(self.dir.join("t.rdb")).unwrap();
        session.check_tables().unwrap();
        session
    }
}

impl Drop for Test {
    fn drop(&mut self) {
        drop(self.server.take());
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn hello() -> Message {
    Message::Hello {
        version: PROTOCOL_VERSION,
        user: String::new(),
    }
}

fn next(stream: &mut TcpStream) -> Message {
    read_message(stream, MAX_REPLY).unwrap()
}

/// What the server says last, and that it closes the connection then.
fn last_words(stream: &mut TcpStream) -> String {
    loop {
        match read_message(stream, MAX_REPLY) {
            Ok(Message::Closing(why)) => {
                assert!(read_message(stream, MAX_REPLY).is_err(), "not closed");
                return why;
            }
            Ok(_) => {}
            Err(e) => panic!("closed without a word: {e:?}"),
        }
    }
}

fn run(client: &mut Client, sql: &str) -> StatementResult {
    client.execute(sql).unwrap().pop().unwrap().unwrap()
}

fn number(client: &mut Client, sql: &str) -> i64 {
    match run(client, sql) {
        StatementResult::Rows { rows, .. } => match rows[0][0] {
            Value::Integer(n) => n,
            ref other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

const ENDLESS: &str =
    "SELECT COUNT(*) FROM big a JOIN big b ON a.id <= b.id + 999 JOIN big c ON b.id <= c.id + 999";

fn big(client: &mut Client) {
    run(client, "CREATE TABLE big (id INTEGER PRIMARY KEY)");
    let rows: Vec<String> = (0..1000).map(|i| format!("({i})")).collect();
    // In parts, so that a slow machine keeps to the time limits that tests set.
    for part in rows.chunks(100) {
        run(
            client,
            &format!("INSERT INTO big VALUES {}", part.join(",")),
        );
    }
}

#[test]
fn a_client_gets_what_a_session_gets() {
    let mut test = Test::new(|_| {});
    let mut client = test.client();
    assert_eq!(client.database(), "t.rdb");
    assert_eq!(client.server_version(), rustdb_common::VERSION);
    let mut session = Session::new();
    session.open(test.dir.join("local.rdb")).unwrap();
    let long: Vec<String> = (10..5000)
        .map(|i| format!("({i}, 'row {i}', NULL)"))
        .collect();
    let long = format!("INSERT INTO t VALUES {}", long.join(","));
    for sql in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, ok BOOLEAN)",
        "INSERT INTO t VALUES (1, 'ä''b', TRUE), (2, '', FALSE), (3, NULL, NULL)",
        "SELECT * FROM t; SELECT name FROM t WHERE id > 100; SELECT COUNT(*) FROM t",
        "INSERT INTO t VALUES (1, 'x', TRUE)",
        "INSERT INTO t VALUES (4, 'x', TRUE); SELECT 1 / 0 FROM t; DELETE FROM t",
        "SELECT * FRM t",
        "SELECT nothing FROM t",
        "",
        "EXPLAIN SELECT * FROM t WHERE id = 1",
        "COMMIT",
        "BEGIN; UPDATE t SET name = 'y' WHERE id = 1",
        "SELECT * FROM t WHERE id = 1; ROLLBACK; SELECT * FROM t WHERE id = 1",
        &long,
        // Several messages of rows.
        "SELECT * FROM t; SELECT id FROM t ORDER BY id DESC LIMIT 3",
        "CREATE INDEX by_name ON t (name); ANALYZE; DELETE FROM t WHERE id < 100",
    ] {
        let there = client.execute(sql).unwrap();
        let here = session.execute(sql);
        let text = |r: &[rustdb_common::Result<StatementResult>]| format!("{r:?}");
        assert_eq!(text(&there), text(&here), "{sql}");
        assert_eq!(client.in_transaction(), session.in_transaction(), "{sql}");
    }
    for (what, here) in [
        (Describe::Tables, session.describe_tables()),
        (Describe::Schema(String::new()), session.describe_schema("")),
        (Describe::Schema("T".into()), session.describe_schema("T")),
        (Describe::Schema("no".into()), session.describe_schema("no")),
    ] {
        assert_eq!(format!("{:?}", client.describe(what)), format!("{here:?}"));
    }
    let err = client
        .execute("CREATE DATABASE other")
        .unwrap()
        .pop()
        .unwrap();
    let err = err.unwrap_err().to_string();
    assert!(err.contains("not possible through a server"), "{err}");
    drop(client);
    test.stopped().close().unwrap();
}

#[test]
fn clients_that_disappear_leave_nothing_behind() {
    let mut test = Test::new(|c| c.busy_timeout = Duration::from_secs(20));
    let mut other = test.client();
    big(&mut other);
    run(&mut other, "CREATE TABLE t (n INTEGER)");

    // In an open transaction, with a goodbye and without.
    for polite in [true, false] {
        let mut client = test.raw_let_in();
        let sql = "BEGIN; INSERT INTO t VALUES (1)".into();
        write_message(&mut client, &Message::Execute(sql)).unwrap();
        while !matches!(
            next(&mut client),
            Message::Ready {
                in_transaction: true
            }
        ) {}
        if polite {
            write_message(&mut client, &Message::Bye).unwrap();
        }
        drop(client);
        run(&mut other, "INSERT INTO t VALUES (2)");
    }
    // While its statement runs, and while it waits for a transaction.
    let mut client = test.raw_let_in();
    write_message(&mut client, &Message::Execute(format!("BEGIN; {ENDLESS}"))).unwrap();
    assert!(matches!(next(&mut client), Message::Done(_)));
    let mut waiting = test.raw_let_in();
    write_message(
        &mut waiting,
        &Message::Execute("INSERT INTO t VALUES (1)".into()),
    )
    .unwrap();
    drop(waiting);
    // Not before that is noticed: a statement whose turn comes first is simply done.
    test.until("the waiting one is gone", || {
        test.server().connections() == 2
    });
    drop(client);
    run(&mut other, "INSERT INTO t VALUES (2)");
    // In the middle of a message.
    let mut client = test.raw_let_in();
    client.write_all(&[200, 0, 0, 0, 3, 100]).unwrap();
    drop(client);

    test.until("all gone", || test.server().connections() == 1);
    assert_eq!(number(&mut other, "SELECT COUNT(*) FROM t WHERE n = 1"), 0);
    assert_eq!(number(&mut other, "SELECT COUNT(*) FROM t WHERE n = 2"), 3);
    drop(other);
    test.stopped().close().unwrap();
}

#[test]
fn a_statement_can_be_cancelled_and_the_connection_goes_on() {
    let test = Test::new(|c| c.statement_timeout = None);
    let mut client = test.client();
    big(&mut client);
    run(&mut client, "BEGIN; DELETE FROM big WHERE id = 0");
    let canceller = client.canceller();
    // Nothing runs: no effect, now or on the next statement.
    canceller.cancel();
    assert_eq!(number(&mut client, "SELECT COUNT(*) FROM big"), 999);
    let stopper = thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        canceller.cancel();
    });
    let results = client
        .execute(&format!("{ENDLESS}; DELETE FROM big"))
        .unwrap();
    stopper.join().unwrap();
    assert!(
        matches!(results[..], [Err(Error::Stopped(_))]),
        "{results:?}"
    );
    assert!(client.in_transaction());
    run(&mut client, "COMMIT");
    assert_eq!(number(&mut client, "SELECT COUNT(*) FROM big"), 999);
    test.until_logged("a statement failed: stopped: the statement was cancelled");
}

#[test]
fn a_statement_over_the_time_limit_is_stopped_and_others_go_on() {
    let test = Test::new(|c| c.statement_timeout = Some(Duration::from_millis(300)));
    let mut slow = test.client();
    big(&mut slow);
    let mut other = test.client();
    let t = thread::spawn(move || slow.execute(ENDLESS).unwrap().pop().unwrap());
    // Waits for its turn, then is served.
    assert_eq!(number(&mut other, "SELECT COUNT(*) FROM big"), 1000);
    let err = t.join().unwrap().unwrap_err();
    assert!(err.to_string().contains("time limit of 300 ms"), "{err}");
}

#[test]
fn memory_is_limited() {
    let test = Test::new(|c| c.max_memory = Some(1_000_000));
    let mut client = test.client();
    big(&mut client);
    let result = client
        .execute("SELECT * FROM big a CROSS JOIN big b")
        .unwrap();
    let err = result[0].as_ref().unwrap_err().to_string();
    assert!(err.contains("more memory than the server allows"), "{err}");
    assert_eq!(number(&mut client, "SELECT COUNT(*) FROM big"), 1000);
}

#[test]
fn a_transaction_left_idle_is_rolled_back() {
    let test = Test::new(|c| c.idle_transaction_timeout = Some(Duration::from_millis(200)));
    let mut idle = test.client();
    run(&mut idle, "CREATE TABLE t (n INTEGER)");
    // Outside a transaction it may be silent.
    thread::sleep(Duration::from_millis(400));
    run(&mut idle, "BEGIN; INSERT INTO t VALUES (1)");
    let mut other = test.client();
    run(&mut other, "INSERT INTO t VALUES (2)"); // Waits until then.
    let err = idle.execute("COMMIT").unwrap_err();
    assert!(matches!(err, Error::Disconnected(_)));
    assert!(
        err.to_string().contains("was idle for 0.2 seconds"),
        "{err}"
    );
    assert!(idle.is_gone() && !idle.in_transaction());
    assert!(idle.execute("SELECT 1 FROM t").is_err());
    assert_eq!(number(&mut other, "SELECT COUNT(*) FROM t WHERE n = 1"), 0);
}

#[test]
fn connections_are_limited() {
    let test = Test::new(|c| c.max_connections = 2);
    let mut a = test.client();
    let b = test.client();
    let err = Client::connect(&test.address(), &Login::default())
        .err()
        .unwrap();
    assert!(err.to_string().contains("too many connections"), "{err}");
    drop(b);
    test.until("a place is free", || test.server().connections() == 1);
    let mut c = test.client();
    run(&mut a, "CREATE TABLE t (n INTEGER)");
    assert_eq!(number(&mut c, "SELECT COUNT(*) FROM t"), 0);
}

#[test]
fn a_client_that_says_nothing_or_drips_is_cut_off() {
    let test = Test::new(|c| c.login_timeout = Duration::from_millis(300));
    let start = Instant::now();
    let mut silent = test.raw();
    let mut dripping = test.raw();
    let dripped = thread::spawn(move || {
        for byte in [
            50u8, 0, 0, 0, 1, b'R', b'U', b'S', b'T', b'D', b'B', 1, 0, 9,
        ] {
            if dripping.write_all(&[byte]).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        dripping
    });
    assert!(matches!(silent.read(&mut [0; 10]), Ok(0) | Err(_)));
    test.until("both gone", || test.server().connections() == 0);
    assert!(
        start.elapsed() < Duration::from_millis(1300),
        "dripping bought time"
    );
    drop(dripped.join().unwrap());
}

#[test]
fn a_client_that_does_not_read_is_cut_off() {
    let test = Test::new(|c| c.write_timeout = Duration::from_millis(300));
    let mut other = test.client();
    big(&mut other);
    let mut deaf = test.raw_let_in();
    // Far more than the network's buffers hold.
    let text = "x".repeat(1000);
    let sql = format!(
        "SELECT '{text}', a.id FROM big a CROSS JOIN big b WHERE b.id < 50; DELETE FROM big"
    );
    write_message(&mut deaf, &Message::Execute(sql)).unwrap();
    test.until_logged("does not take its answers");
    // The statement after the one it did not take did not run.
    test.until("it is gone", || test.server().connections() == 1);
    assert_eq!(number(&mut other, "SELECT COUNT(*) FROM big"), 1000);
}

#[test]
fn wrong_messages_end_only_their_own_connection() {
    let test = Test::new(|_| {});
    let mut good = test.client();
    big(&mut good);
    // Before being let in: closed without an answer.
    let web = b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".to_vec();
    let encoded = |m: &Message| {
        let mut bytes = Vec::new();
        write_message(&mut bytes, m).unwrap();
        bytes
    };
    let first = [
        web,
        vec![0; 100],
        vec![255; 100],
        encoded(&Message::Execute("DELETE FROM big".into())),
        encoded(&Message::Cancel),
    ];
    for bytes in first {
        let mut stream = test.raw();
        let _ = stream.write_all(&bytes);
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer);
        assert!(answer.is_empty(), "{answer:?}");
    }
    let mut stream = test.raw();
    let other_version = Message::Hello {
        version: 77,
        user: String::new(),
    };
    write_message(&mut stream, &other_version).unwrap();
    assert!(last_words(&mut stream).contains("the client version 77"));
    // After: told why.
    let run_it = |sql: &str| encoded(&Message::Execute(sql.into()));
    for (bytes, why) in [
        (vec![255; 1000], "too long"),
        (vec![0, 0, 0, 0], "malformed"),
        (vec![1, 0, 0, 0, 99], "unknown message 99"),
        (encoded(&hello()), "Hello makes no sense here"),
        (encoded(&Message::Password("x".into())), "Password makes no"),
        (
            encoded(&Message::Ready {
                in_transaction: true,
            }),
            "Ready makes no",
        ),
        (
            [run_it(ENDLESS), run_it("DELETE FROM big")].concat(),
            "before the last one was answered",
        ),
    ] {
        let mut stream = test.raw_let_in();
        stream.write_all(&bytes).unwrap();
        let words = last_words(&mut stream);
        assert!(words.contains(why), "{why}: {words}");
    }
    assert_eq!(number(&mut good, "SELECT COUNT(*) FROM big"), 1000);
}

#[test]
fn random_bytes_never_hurt_the_server() {
    let mut test = Test::new(|c| {
        c.login_timeout = Duration::from_millis(100);
        c.statement_timeout = Some(Duration::from_millis(50));
    });
    let mut good = test.client();
    run(
        &mut good,
        "CREATE TABLE t (n INTEGER); INSERT INTO t VALUES (1)",
    );
    let threads: Vec<_> = (0..4u64)
        .map(|n| {
            let address = test.server().address();
            thread::spawn(move || {
                let mut rng = 0x9E37_79B9_7F4A_7C15u64 ^ (n + 1);
                let mut next = move |n: usize| {
                    rng ^= rng << 13;
                    rng ^= rng >> 7;
                    rng ^= rng << 17;
                    rng as usize % n
                };
                for _ in 0..150 {
                    let mut bytes = Vec::new();
                    write_message(&mut bytes, &hello()).unwrap();
                    let hello_length = bytes.len();
                    for sql in ["SELECT * FROM t", "BEGIN", "INSERT INTO t VALUES (2)"] {
                        write_message(&mut bytes, &Message::Execute(sql.into())).unwrap();
                    }
                    // Mostly after the Hello, which a change would only make useless.
                    for _ in 0..next(4) {
                        let from = if next(4) == 0 { 0 } else { hello_length };
                        let at = from + next(bytes.len() - from);
                        bytes[at] = next(256) as u8;
                    }
                    bytes.truncate(1 + next(bytes.len()));
                    let mut stream = TcpStream::connect(address).unwrap();
                    let _ = stream.write_all(&bytes);
                    if next(2) == 0 {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
                        let _ = stream.read(&mut [0; 500]);
                    }
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert!(!test.server().wait_for_failure(Duration::ZERO));
    // The good one is served as before.
    assert!(number(&mut good, "SELECT COUNT(*) FROM t WHERE n = 1") == 1);
    run(&mut good, "INSERT INTO t VALUES (3)");
    drop(good);
    test.until("all gone", || test.server().connections() == 0);
    test.stopped().close().unwrap();
}

#[test]
fn stopping_lets_statements_finish_then_ends_them() {
    // Within the grace: the statement is answered, then the client told.
    let mut test = Test::new(|_| {});
    let mut client = test.client();
    big(&mut client);
    let mut idle = test.raw_let_in();
    let silent = test.raw(); // Not let in yet.
    let mut busy = test.raw_let_in();
    let sql = "BEGIN; DELETE FROM big WHERE id = 1; \
               SELECT COUNT(*) FROM big a JOIN big b ON a.id <= b.id";
    write_message(&mut busy, &Message::Execute(sql.into())).unwrap();
    assert!(matches!(next(&mut busy), Message::Done(_)));
    let start = Instant::now();
    let address = test.server().address();
    let mut session = test.stopped();
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "waited for nobody"
    );
    assert!(last_words(&mut idle).contains("shutting down"));
    assert!(matches!(next(&mut busy), Message::Affected(1)));
    assert!(matches!(next(&mut busy), Message::Columns(_)));
    assert!(last_words(&mut busy).contains("shutting down"));
    let err = client.execute("SELECT 1 FROM big").unwrap_err().to_string();
    assert!(err.contains("shutting down"), "{err}");
    drop(silent);
    // The open transaction was rolled back.
    let rows = session.execute("SELECT id FROM big").pop().unwrap();
    assert!(matches!(rows, Ok(StatementResult::Rows { rows, .. }) if rows.len() == 1000));
    session.close().unwrap();
    assert!(TcpStream::connect(address).is_err());

    // After it: stopped.
    let mut test = Test::new(|c| {
        c.stop_grace = Duration::from_millis(100);
        c.statement_timeout = None;
    });
    let mut client = test.client();
    big(&mut client);
    let mut busy = test.raw_let_in();
    write_message(&mut busy, &Message::Execute(ENDLESS.into())).unwrap();
    let mut deaf = test.raw_let_in();
    let sql = format!(
        "SELECT '{}' AS x FROM big a CROSS JOIN big b WHERE b.id < 50",
        "x".repeat(1000)
    );
    write_message(&mut deaf, &Message::Execute(sql)).unwrap();
    let start = Instant::now();
    test.stopped().close().unwrap();
    assert!(start.elapsed() < Duration::from_secs(10));
    drop(deaf);
}

#[test]
fn only_this_computer_may_connect() {
    for address in ["0.0.0.0:0", "192.0.2.1:4747", "[::]:0"] {
        let dir = std::env::temp_dir().join(format!("rustdb-address-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _ = std::fs::remove_file(dir.join("a.rdb"));
        let config = Config {
            address: address.parse().unwrap(),
            ..Config::default()
        };
        let engine = Engine::create(dir.join("a.rdb")).unwrap();
        let err = Server::start(engine, config).err().unwrap().to_string();
        assert!(err.contains("has no users"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn a_port_in_use_is_reported() {
    let test = Test::new(|_| {});
    let config = Config {
        address: test.server().address(),
        ..Config::default()
    };
    let engine = Engine::create(test.dir.join("second.rdb")).unwrap();
    let err = Server::start(engine, config).err().unwrap().to_string();
    assert!(err.contains("cannot listen on 127.0.0.1:"), "{err}");
}

#[test]
fn money_moved_by_clients_that_cancel_and_vanish_is_never_lost() {
    const ACCOUNTS: usize = 6;
    const START: i64 = 1000;
    let mut test = Test::new(|c| c.busy_timeout = Duration::from_secs(20));
    let mut first = test.client();
    run(
        &mut first,
        "CREATE TABLE a (id INTEGER PRIMARY KEY, n INTEGER NOT NULL)",
    );
    for id in 0..ACCOUNTS {
        run(&mut first, &format!("INSERT INTO a VALUES ({id}, {START})"));
    }
    let threads: Vec<_> = (0..4u64)
        .map(|w| {
            let address = test.address();
            thread::spawn(move || {
                let mut rng = 0xD1B5_4A32_D192_ED03u64 ^ (w + 1);
                let mut next = move |n: usize| {
                    rng ^= rng << 13;
                    rng ^= rng >> 7;
                    rng ^= rng << 17;
                    rng as usize % n
                };
                let mut client = Client::connect(&address, &Login::default()).unwrap();
                let mut net = [0i64; ACCOUNTS];
                for _ in 0..60 {
                    let (from, amount) = (next(ACCOUNTS), next(50) as i64);
                    let to = (from + 1 + next(ACCOUNTS - 1)) % ACCOUNTS;
                    let total = number(&mut client, "SELECT SUM(n) FROM a");
                    assert_eq!(total, START * ACCOUNTS as i64, "half a transfer was seen");
                    let transfer = format!(
                        "BEGIN; UPDATE a SET n = n - {amount} WHERE id = {from}; \
                         UPDATE a SET n = n + {amount} WHERE id = {to}"
                    );
                    match next(6) {
                        0 => {
                            // Gone in the middle.
                            let mut stream = TcpStream::connect(&address).unwrap();
                            write_message(&mut stream, &hello()).unwrap();
                            write_message(&mut stream, &Message::Execute(transfer)).unwrap();
                            if next(2) == 0 {
                                let _ = read_message(&mut stream, MAX_REPLY);
                            }
                        }
                        1 => {
                            run(&mut client, &transfer);
                            run(&mut client, "ROLLBACK");
                        }
                        2 => {
                            // Cancelled somewhere, or not at all.
                            let canceller = client.canceller();
                            let t = thread::spawn(move || canceller.cancel());
                            let results = client.execute(&transfer).unwrap();
                            t.join().unwrap();
                            let done = results.len() == 3 && results.iter().all(|r| r.is_ok());
                            if client.in_transaction() {
                                run(&mut client, if done { "COMMIT" } else { "ROLLBACK" });
                                if done {
                                    net[from] -= amount;
                                    net[to] += amount;
                                }
                            }
                        }
                        _ => {
                            run(&mut client, &transfer);
                            run(&mut client, "COMMIT");
                            net[from] -= amount;
                            net[to] += amount;
                        }
                    }
                }
                net
            })
        })
        .collect();
    let mut expected = [START; ACCOUNTS];
    for t in threads {
        for (balance, change) in expected.iter_mut().zip(t.join().unwrap()) {
            *balance += change;
        }
    }
    drop(first);
    let mut session = test.stopped();
    let rows = session
        .execute("SELECT n FROM a ORDER BY id")
        .pop()
        .unwrap();
    let Ok(StatementResult::Rows { rows, .. }) = rows else {
        panic!("{rows:?}")
    };
    let balances: Vec<Value> = rows.into_iter().flatten().collect();
    assert_eq!(balances, expected.map(Value::Integer));
    session.close().unwrap();
}

#[test]
fn the_other_side_not_being_a_server_is_noticed() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let t = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
        let (mut stream, _) = listener.accept().unwrap();
        assert!(!matches!(
            read_message(&mut stream, 100),
            Err(FrameError::Closed)
        ));
        write_message(&mut stream, &Message::EndOfRows).unwrap();
        let _ = stream.read(&mut [0; 100]);
        listener.local_addr().unwrap()
    });
    let err = Client::connect(&address, &Login::default()).err().unwrap();
    assert!(err.to_string().contains("does not speak"), "{err}");
    let err = Client::connect(&address, &Login::default()).err().unwrap();
    assert!(
        err.to_string().contains("EndOfRows where it makes"),
        "{err}"
    );
    t.join().unwrap();
    let err = Client::connect("127.0.0.1:1", &Login::default())
        .err()
        .unwrap();
    assert!(err.to_string().contains("cannot connect to"), "{err}");
}
