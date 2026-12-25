//! Logging in and encryption (docs/phase10/SECURITY_DESIGN.md §6, §7), attacked.
//!
//! No test listens for other computers: on Windows that asks the person at the screen
//! about the firewall.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustdb_catalog::Value;
use rustdb_common::{Error, Result};
use rustdb_execution::{Engine, Session, StatementResult};
use rustdb_protocol::{
    read_message, write_message, Client, Login, Message, TlsClient, TlsServer, Transport,
    PROTOCOL_VERSION,
};
use rustdb_server::{Config, Server};

const PASSWORD: &str = "a long password";

fn data(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

struct Test {
    server: Option<Server>,
    address: String,
    lines: Arc<Mutex<Vec<String>>>,
    dir: PathBuf,
}

impl Test {
    /// A server of a table t with one text; with users root (administrator) and ann.
    fn new(name: &str, users: bool, certificate: Option<&str>) -> Test {
        let dir =
            std::env::temp_dir().join(format!("rustdb-security-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let engine = Engine::create(dir.join("a.rdb")).unwrap();
        let mut owner = Session::connect(&engine);
        let mut sql = "CREATE TABLE t (n INTEGER, s TEXT); \
                       INSERT INTO t VALUES (1, 'the hidden treasure');"
            .to_string();
        if users {
            sql.push_str(&format!(
                "CREATE USER root PASSWORD '{PASSWORD}' ADMIN; CREATE USER ann PASSWORD '{PASSWORD}'"
            ));
        }
        for result in owner.execute(&sql) {
            result.unwrap();
        }
        drop(owner);
        let lines: Arc<Mutex<Vec<String>>> = Arc::default();
        let (log, audit) = (Arc::clone(&lines), Arc::clone(&lines));
        let config = Config {
            address: "127.0.0.1:0".parse().unwrap(),
            login_timeout: Duration::from_secs(5),
            log: Arc::new(move |line| log.lock().unwrap().push(line.into())),
            audit: Arc::new(move |line| audit.lock().unwrap().push(format!("audit {line}"))),
            tls: certificate.map(|name| {
                TlsServer::from_files(
                    &data(&format!("{name}.cert.pem")),
                    &data(&format!("{name}.key.pem")),
                )
                .unwrap()
            }),
            ..Config::default()
        };
        let server = Server::start(engine, config).unwrap();
        Test {
            address: server.address().to_string(),
            server: Some(server),
            lines,
            dir,
        }
    }

    fn log(&self) -> String {
        self.lines.lock().unwrap().join("\n")
    }

    /// Waits for a line in the log.
    fn logged(&self, text: &str) {
        let start = Instant::now();
        while !self.log().contains(text) {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "{text:?} is not in\n{}",
                self.log()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Test {
    fn drop(&mut self) {
        if let Some(server) = self.server.take() {
            server.stop().unwrap();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn login(user: &str, password: &str, trust: Option<&str>) -> Login {
    Login {
        user: user.into(),
        password: Some(password.into()),
        trust: trust.map(|name| TlsClient::trusting(&data(&format!("{name}.cert.pem"))).unwrap()),
    }
}

fn why(result: Result<Client>) -> String {
    match result {
        Ok(_) => panic!("it was let in"),
        Err(e) => e.to_string(),
    }
}

fn run(client: &mut Client, sql: &str) -> Result<StatementResult> {
    client.execute(sql).unwrap().pop().unwrap()
}

#[test]
fn only_the_right_password_opens_the_door() {
    let test = Test::new("password", true, None);
    let connect = |user, password| Client::connect(&test.address, &login(user, password, None));
    let mut wrong = Vec::new();
    for (user, password) in [
        ("ann", "a long passwore"),
        ("ann", ""),
        ("nobody", PASSWORD),
        ("ann\n2026 audit root: logged in", "x"),
        ("ann'; DROP USER ann; --", PASSWORD),
    ] {
        let start = Instant::now();
        wrong.push(why(connect(user, password)));
        assert!(start.elapsed() >= Duration::from_millis(500), "{user}");
    }
    assert!(
        wrong[0].contains("wrong user name or password"),
        "{}",
        wrong[0]
    );
    assert!(wrong.iter().all(|e| *e == wrong[0]), "{wrong:?}");
    assert!(why(connect("", PASSWORD)).contains("has users"));
    let no_password = Login {
        user: "ann".into(),
        ..Login::default()
    };
    assert!(why(Client::connect(&test.address, &no_password)).contains("asks for a password"));

    let mut root = connect("ROOT", PASSWORD).unwrap();
    let mut ann = connect("ann", PASSWORD).unwrap();
    assert!(matches!(
        run(&mut ann, "SELECT * FROM t"),
        Err(Error::Denied(_))
    ));
    run(&mut root, "GRANT SELECT ON t TO ann").unwrap();
    run(&mut ann, "SELECT * FROM t").unwrap();
    // While somebody's query runs and runs.
    run(&mut root, "CREATE TABLE big (n INTEGER)").unwrap();
    let numbers = "INSERT INTO big VALUES (1), (2), (3), (4), (5), (6), (7), (8), (9), (10)";
    run(&mut root, numbers).unwrap();
    let canceller = root.canceller();
    let query = thread::spawn(move || {
        let from = "big a CROSS JOIN big b CROSS JOIN big c CROSS JOIN big d CROSS JOIN big e \
                    CROSS JOIN big f CROSS JOIN big g CROSS JOIN big h CROSS JOIN big i";
        run(&mut root, &format!("SELECT COUNT(*) FROM {from}"))
    });
    thread::sleep(Duration::from_secs(1));
    assert!(!query.is_finished());
    let start = Instant::now();
    connect("ann", PASSWORD).unwrap();
    let time = start.elapsed();
    assert!(time < Duration::from_secs(3), "{time:?}");
    assert!(!query.is_finished());
    canceller.cancel();
    assert!(matches!(query.join().unwrap(), Err(Error::Stopped(_))));

    test.logged("audit root: granted SELECT on t to ann");
    test.logged("audit ann: denied: SELECT on table t");
    test.logged("audit ann: logged in from 127.0.0.1");
    test.logged("audit nobody: login from 127.0.0.1 failed: ");
    // A name cannot write a line of its own into the log.
    test.logged("audit ann\\n2026 audit root: logged in: login from");
    assert!(!test.log().contains(PASSWORD));
}

#[test]
fn nothing_gets_past_the_question_for_the_password() {
    let test = Test::new("order", true, None);
    let hello = |user: &str| Message::Hello {
        version: PROTOCOL_VERSION,
        user: user.into(),
    };
    for message in [
        Message::Execute("SELECT * FROM t".into()),
        Message::Cancel,
        hello("root"),
        Message::Bye,
    ] {
        let mut stream = TcpStream::connect(&test.address).unwrap();
        write_message(&mut stream, &hello("root")).unwrap();
        assert!(matches!(
            read_message(&mut stream, 1000),
            Ok(Message::AskPassword)
        ));
        write_message(&mut stream, &message).unwrap();
        let mut rest = Vec::new();
        let _ = stream.read_to_end(&mut rest);
        assert!(rest.is_empty(), "{message:?} got {rest:?}");
    }
    // A password too long to read, and silence.
    let mut stream = TcpStream::connect(&test.address).unwrap();
    write_message(&mut stream, &hello("root")).unwrap();
    write_message(&mut stream, &Message::Password("x".repeat(10_000))).unwrap();
    test.logged("a message of 10005 bytes is too long");
    let start = Instant::now();
    let mut silent = TcpStream::connect(&test.address).unwrap();
    write_message(&mut silent, &hello("root")).unwrap();
    let _ = silent.read_to_end(&mut Vec::new());
    assert!(start.elapsed() < Duration::from_secs(8));

    let free = Test::new("free", false, None);
    let error = why(Client::connect(
        &free.address,
        &login("ann", PASSWORD, None),
    ));
    assert!(error.contains("no users"), "{error}");
    Client::connect(&free.address, &Login::default()).unwrap();
}

/// The client's side: it must not give the password to whoever asks.
#[test]
fn a_password_does_not_leave_the_computer_unencrypted() {
    let test = Test::new("leave", true, None);
    let stream = TcpStream::connect(&test.address).unwrap();
    let mut transport = Transport::plain(stream).unwrap();
    assert!(transport.private);
    transport.private = false; // As if the server were elsewhere.
    let error = why(Client::start(transport, &login("ann", PASSWORD, None)));
    assert!(error.contains("not sent to another computer"), "{error}");
    test.logged("closed, Bye instead of a password");
}

#[test]
fn other_computers_need_users_and_a_certificate() {
    for (name, users, certificate, why) in [
        ("neither", false, None, "has no users"),
        ("no-users", false, Some("localhost"), "has no users"),
        ("no-certificate", true, None, "no certificate"),
    ] {
        let mut test = Test::new(name, users, certificate);
        test.server.take().unwrap().stop().unwrap();
        let config = Config {
            address: "0.0.0.0:0".parse().unwrap(),
            ..Config::default()
        };
        let engine = Engine::open(test.dir.join("a.rdb")).unwrap();
        let error = Server::start(engine, config).err().unwrap().to_string();
        assert!(error.contains(why), "{name}: {error}");
    }
}

#[cfg(unix)]
#[test]
fn a_server_for_everybody_stops() {
    let mut test = Test::new("everybody", true, None);
    test.server.take().unwrap().stop().unwrap();
    let config = Config {
        address: "0.0.0.0:0".parse().unwrap(),
        tls: Some(
            TlsServer::from_files(&data("localhost.cert.pem"), &data("localhost.key.pem")).unwrap(),
        ),
        ..Config::default()
    };
    let engine = Engine::open(test.dir.join("a.rdb")).unwrap();
    let server = Server::start(engine, config).unwrap();
    let address = format!("localhost:{}", server.address().port());
    Client::connect(&address, &login("ann", PASSWORD, Some("localhost"))).unwrap();
    let start = Instant::now();
    server.stop().unwrap();
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn encrypted_sessions_work_like_others() {
    let test = Test::new("works", true, Some("localhost"));
    let port = test.address.rsplit_once(':').unwrap().1;
    let root = login("root", PASSWORD, Some("localhost"));
    // By its name and by its address.
    Client::connect(&format!("localhost:{port}"), &root).unwrap();
    let mut client = Client::connect(&test.address, &root).unwrap();
    // More in both directions than any buffer holds.
    let text = "x".repeat(2000);
    let rows: Vec<String> = (0..1500).map(|n| format!("({n}, '{text}')")).collect();
    let insert = format!("DELETE FROM t; INSERT INTO t VALUES {}", rows.join(","));
    run(&mut client, &insert).unwrap();
    for _ in 0..3 {
        let result = run(&mut client, "SELECT n, s FROM t ORDER BY n").unwrap();
        let StatementResult::Rows { rows, .. } = result else {
            panic!()
        };
        assert_eq!(rows.len(), 1500);
        for (n, row) in rows.iter().enumerate() {
            assert_eq!(row[0], Value::Integer(n as i64));
            assert_eq!(row[1], Value::from(text.as_str()));
        }
    }
    // Cancelling uses the connection in both directions at once.
    let canceller = client.canceller();
    let cancel = thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        canceller.cancel();
    });
    let long =
        "SELECT COUNT(*) FROM t a JOIN t b ON a.n <= b.n + 9999 JOIN t c ON b.n <= c.n + 9999";
    assert!(matches!(run(&mut client, long), Err(Error::Stopped(_))));
    cancel.join().unwrap();
    run(&mut client, "SELECT COUNT(*) FROM t").unwrap();
}

#[test]
fn a_server_that_is_not_the_right_one_gets_nothing() {
    let test = Test::new("wrong", true, Some("localhost"));
    let error = why(Client::connect(
        &test.address,
        &login("ann", PASSWORD, Some("other")),
    ));
    assert!(error.contains("no encrypted connection"), "{error}");
    test.logged("no encryption: ");

    // Its certificate is trusted, but made for another name.
    let elsewhere = Test::new("elsewhere", true, Some("elsewhere"));
    let trust = login("ann", PASSWORD, Some("elsewhere"));
    let error = why(Client::connect(&elsewhere.address, &trust));
    assert!(error.contains("not valid for name"), "{error}");

    // One side encrypts, the other does not.
    let error = why(Client::connect(
        &test.address,
        &login("ann", PASSWORD, None),
    ));
    assert!(error.contains("use --ca"), "{error}");
    let plain = Test::new("plain", true, None);
    let error = why(Client::connect(
        &plain.address,
        &login("ann", PASSWORD, Some("localhost")),
    ));
    assert!(error.contains("no encrypted connection"), "{error}");
    for t in [&test, &elsewhere, &plain] {
        assert!(!t.log().contains("logged in"), "{}", t.log());
    }

    let file = |name| data(name);
    for (certificate, key) in [
        ("missing.pem", "localhost.key.pem"),
        ("README.md", "localhost.key.pem"),
        ("localhost.cert.pem", "localhost.cert.pem"),
        ("localhost.cert.pem", "elsewhere.key.pem"),
    ] {
        let result = TlsServer::from_files(&file(certificate), &file(key));
        assert!(
            matches!(result, Err(Error::InvalidInput(_))),
            "{certificate} {key}"
        );
    }
    assert!(TlsClient::trusting(&file("README.md")).is_err());
}

type Bytes = Arc<Mutex<Vec<u8>>>;

/// Someone in the middle: passes one connection on to `to`, keeps what went by, and
/// flips a bit of the server's byte number `spoil`. Returns where it listens.
fn in_the_middle(to: &str, spoil: Option<usize>) -> (String, Bytes) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (to, seen) = (to.to_string(), Bytes::default());
    let keep = Arc::clone(&seen);
    thread::spawn(move || {
        let (client, _) = listener.accept().unwrap();
        let server = TcpStream::connect(to).unwrap();
        let pass = |mut from: TcpStream, mut to: TcpStream, spoil: Option<usize>| {
            let keep = Arc::clone(&keep);
            thread::spawn(move || {
                let (mut buf, mut passed) = ([0; 4096], 0);
                while let Ok(n @ 1..) = from.read(&mut buf) {
                    if let Some(at) = spoil.filter(|at| (passed..passed + n).contains(at)) {
                        buf[at - passed] ^= 1;
                    }
                    passed += n;
                    keep.lock().unwrap().extend_from_slice(&buf[..n]);
                    if to.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
                let _ = to.shutdown(Shutdown::Write);
            })
        };
        let up = pass(
            client.try_clone().unwrap(),
            server.try_clone().unwrap(),
            None,
        );
        pass(server, client, spoil).join().unwrap();
        up.join().unwrap();
    });
    (address, seen)
}

#[test]
fn who_listens_on_the_way_learns_and_changes_nothing() {
    let test = Test::new("middle", true, Some("localhost"));
    let root = login("root", PASSWORD, Some("localhost"));
    let holds = |seen: &Bytes, text: &str| {
        let seen = seen.lock().unwrap();
        seen.windows(text.len()).any(|w| w == text.as_bytes())
    };
    let treasure = "SELECT s FROM t";
    let (address, seen) = in_the_middle(&test.address, None);
    let mut client = Client::connect(&address, &root).unwrap();
    run(&mut client, treasure).unwrap();
    drop(client);
    let length = seen.lock().unwrap().len();
    assert!(length > 500);
    for text in [PASSWORD, "SELECT", "treasure"] {
        assert!(!holds(&seen, text), "{text}");
    }
    // The same without encryption, to know that this test can see.
    let plain = Test::new("middle-plain", true, None);
    let (address, seen) = in_the_middle(&plain.address, None);
    let mut client = Client::connect(&address, &login("root", PASSWORD, None)).unwrap();
    run(&mut client, treasure).unwrap();
    for text in [PASSWORD, "SELECT", "treasure"] {
        assert!(holds(&seen, text), "{text}");
    }

    // One bit changed anywhere: an error, never another answer.
    let mut broken = 0;
    for spoil in (0..1200).step_by(75) {
        let (address, _) = in_the_middle(&test.address, Some(spoil));
        let answer = Client::connect(&address, &root)
            .and_then(|mut client| client.execute(treasure))
            .map(|mut results| results.pop().unwrap().unwrap());
        match answer {
            Ok(StatementResult::Rows { rows, .. }) => {
                assert_eq!(rows, [[Value::from("the hidden treasure")]]);
            }
            Ok(other) => panic!("{other:?}"),
            Err(_) => broken += 1,
        }
    }
    assert!(broken >= 8, "{broken}");
}
