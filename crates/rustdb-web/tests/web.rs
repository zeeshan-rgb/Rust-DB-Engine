//! The gateway with real HTTP connections: the API's answers, who gets in, what other web
//! pages cannot do, and stopping.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rustdb_common::json::Json;
use rustdb_execution::{Engine, Session};
use rustdb_protocol::{Client, Login, TlsServer};
use rustdb_server::{Config, Server};
use rustdb_web::{Web, WebConfig};

const PASSWORD: &str = "a long password";
const SLOW: &str = "SELECT COUNT(*) FROM big a CROSS JOIN big b CROSS JOIN big c CROSS JOIN big d \
                    CROSS JOIN big e CROSS JOIN big f CROSS JOIN big g CROSS JOIN big h CROSS JOIN big i";

struct Test {
    dir: PathBuf,
    server: Option<Server>,
    web: Option<Web>,
    address: SocketAddr,
}

impl Test {
    fn new(users: bool, change: impl FnOnce(&mut WebConfig)) -> Test {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rustdb-web-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let engine = Engine::create(dir.join("t.rdb")).unwrap();
        let mut sql = "CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT);
             INSERT INTO t VALUES (1, 'one'), (2, NULL), (9007199254740993, '\"\n<b>');
             CREATE TABLE big (n INTEGER);
             INSERT INTO big VALUES (1), (2), (3), (4), (5), (6), (7), (8), (9), (10);"
            .to_string();
        if users {
            sql += &format!(
                "CREATE USER root PASSWORD '{PASSWORD}' ADMIN; CREATE USER ann PASSWORD \
                 '{PASSWORD}'; GRANT SELECT ON t TO ann"
            );
        }
        for result in Session::connect(&engine).execute(&sql) {
            result.unwrap();
        }
        let config = Config {
            address: "127.0.0.1:0".parse().unwrap(),
            ..Config::default()
        };
        let server = Server::start(engine, config).unwrap();
        let mut config = WebConfig {
            address: "127.0.0.1:0".parse().unwrap(),
            ..WebConfig::default()
        };
        change(&mut config);
        let web = Web::start(server.connector(), config).unwrap();
        Test {
            dir,
            address: web.address(),
            server: Some(server),
            web: Some(web),
        }
    }

    fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect(self.address).unwrap();
        let limit = Some(Duration::from_secs(20));
        stream.set_read_timeout(limit).unwrap();
        stream
    }

    /// Sends bytes, and reads until the server closes.
    fn raw(&self, text: &str) -> String {
        let mut stream = self.connect();
        stream.write_all(text.as_bytes()).unwrap();
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer);
        String::from_utf8(answer).unwrap()
    }

    /// One request with its own connection: the status, the answer's head and its JSON.
    fn send(&self, method: &str, path: &str, headers: &[&str], body: &str) -> (u16, String, Json) {
        let mut text = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
        if !headers.iter().any(|h| h.starts_with("Host:")) {
            text += &format!("Host: {}\r\n", self.address);
        }
        if method == "POST" && !headers.iter().any(|h| h.starts_with("Content-Type:")) {
            text += "Content-Type: application/json\r\n";
        }
        for header in headers {
            text += &format!("{header}\r\n");
        }
        text += &format!("Content-Length: {}\r\n\r\n{body}", body.len());
        let answer = self.raw(&text);
        let (head, body) = answer
            .split_once("\r\n\r\n")
            .unwrap_or_else(|| panic!("{answer:?}"));
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        let json = Json::parse(body).unwrap_or(Json::Null);
        (status, head.into(), json)
    }

    fn api(&self, path: &str, token: &str, body: &str) -> (u16, Json) {
        let token = format!("Authorization: Bearer {token}");
        let headers = if token.ends_with(' ') {
            vec![]
        } else {
            vec![token.as_str()]
        };
        let (status, _, json) = self.send("POST", &format!("/api/v1/{path}"), &headers, body);
        (status, json)
    }

    fn token(&self, user: &str) -> String {
        let body = match user {
            "" => "{}".to_string(),
            user => format!(r#"{{"user":"{user}","password":"{PASSWORD}"}}"#),
        };
        let (status, json) = self.api("sessions", "", &body);
        assert_eq!(status, 201, "{json}");
        let token = json.get("token").and_then(Json::as_text).unwrap();
        assert_eq!(token.len(), 64);
        token.to_string()
    }

    fn query(&self, token: &str, sql: &str) -> (u16, String) {
        let body = Json::Object([("sql".to_string(), Json::Text(sql.into()))].into());
        let (status, json) = self.api("query", token, &body.to_string());
        (status, json.to_string())
    }

    fn until(&self, what: &str, mut ready: impl FnMut() -> bool) {
        let start = Instant::now();
        while !ready() {
            assert!(start.elapsed() < Duration::from_secs(20), "{what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn server(&self) -> &Server {
        self.server.as_ref().unwrap()
    }
}

impl Drop for Test {
    fn drop(&mut self) {
        if let Some(web) = self.web.take() {
            web.stop();
        }
        if let Some(server) = self.server.take() {
            server.stop().unwrap();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn results_values_and_errors() {
    let test = Test::new(false, |_| {});
    let (status, _, json) = test.send("GET", "/api/v1/status", &[], "");
    assert_eq!(status, 200);
    assert!(json
        .to_string()
        .starts_with(r#"{"database":"t.rdb","login":false,"#));

    let ask = |body: &str| {
        let (status, json) = test.api("query", "", body);
        (status, json.to_string())
    };
    assert_eq!(
        ask(r#"{"sql":"SELECT * FROM t WHERE id < ? OR s = ? ORDER BY id","values":[3,"\"\n<b>"]}"#),
        (200, r#"{"in_transaction":false,"results":[{"columns":["id","s"],"rows":[[1,"one"],[2,null],[9007199254740993,"\"\n<b>"]]}]}"#.into())
    );
    assert_eq!(
        ask(r#"{"sql":"SELECT id FROM t ORDER BY id DESC","max_rows":2,"big_integers_as_text":true}"#),
        (200, r#"{"in_transaction":false,"results":[{"columns":["id"],"rows":[["9007199254740993"],[2]],"rows_left_out":1}]}"#.into())
    );
    // REAL, JSON and VECTOR.
    let made = ask(
        r#"{"sql":"CREATE TABLE v (r REAL, j JSON, v VECTOR(2)); INSERT INTO v VALUES (?, ?, ?), (1, 'null', NULL)","values":[2.50,{"a":[1,9007199254740993]},[1,-0.5]]}"#,
    );
    assert_eq!(made.0, 200, "{}", made.1);
    let rows = |rest: &str| ask(&format!(r#"{{"sql":"SELECT * FROM v"{rest}}}"#)).1;
    let text = rows("");
    assert!(
        text.contains(r#"[[2.5,{"a":[1,9007199254740993]},[1,-0.5]],[1.0,null,null]]"#),
        "{text}"
    );
    let text = rows(r#","big_integers_as_text":true"#);
    assert!(
        text.contains(r#"[[2.5,"{\"a\":[1,9007199254740993]}",[1,-0.5]],[1.0,"null",null]]"#),
        "{text}"
    );
    // What ran before an error stays, and is told.
    let (status, text) = ask(
        r#"{"sql":"INSERT INTO t VALUES (5, 'x'); INSERT INTO t VALUES (5, 'y'); DELETE FROM t"}"#,
    );
    assert_eq!(status, 409);
    assert!(
        text.contains(r#""kind":"constraint""#) && text.contains(r#""results":[{"affected":1}]"#),
        "{text}"
    );
    let explained = ask(r#"{"sql":"EXPLAIN SELECT id FROM t; BEGIN"}"#);
    assert!(
        explained.1.contains(r#"[{"plan":"#) && explained.1.contains(r#""in_transaction":true"#)
    );
    // A request of its own ends with its session, and so did the transaction.
    assert_eq!(ask(r#"{"sql":"DELETE FROM t WHERE id = 5"}"#).0, 200);

    for (body, status, why) in [
        ("", 400, "not JSON"),
        ("[]", 400, "must be a JSON object"),
        ("{}", 400, "sql is missing"),
        (r#"{"sql":1}"#, 400, "sql must be a text"),
        (r#"{"sql":"SELECT ?","values":7}"#, 400, "must be a list"),
        (r#"{"sql":"SELECT 1","max_rows":-1}"#, 400, "max_rows"),
        (r#"{"sql":"SELEC"}"#, 400, "syntax"),
        (r#"{"sql":"SELECT ? FROM t"}"#, 400, "1 places"),
        (
            r#"{"sql":"CREATE DATABASE x"}"#,
            400,
            "not possible through a server",
        ),
    ] {
        let (got, text) = ask(body);
        assert!(got == status && text.contains(why), "{body}: {got} {text}");
    }
    for (method, path, status) in [
        ("GET", "/api/v1/query", 405),
        ("GET", "/api/v1/nothing", 404),
        ("GET", "/../Cargo.toml", 404),
        ("POST", "/", 405),
        ("DELETE", "/api/v1/sessions", 401),
    ] {
        assert_eq!(
            test.send(method, path, &[], "").0,
            status,
            "{method} {path}"
        );
    }
}

#[test]
fn sessions_keep_transactions_and_end() {
    let test = Test::new(true, |config| {
        config.idle_session = Duration::from_millis(2_000)
    });
    let (status, _, json) = test.send("GET", "/api/v1/status", &[], "");
    assert!(status == 200 && json.get("login") == Some(&Json::Boolean(true)));
    for (body, why) in [
        (
            r#"{"user":"ann","password":"wrong"}"#,
            "wrong user name or password",
        ),
        (
            r#"{"user":"nobody","password":"wrong"}"#,
            "wrong user name or password",
        ),
        (r#"{"user":"ann"}"#, "asks for a password"),
        ("{}", "has users"),
    ] {
        let (status, json) = test.api("sessions", "", body);
        assert!(
            status == 401 && json.to_string().contains(why),
            "{body}: {json}"
        );
    }
    assert_eq!(test.query("", "SELECT 1 FROM t").0, 401);
    assert_eq!(test.query(&"0".repeat(64), "SELECT 1 FROM t").0, 401);
    // ann:PASSWORD
    let basic = ["Authorization: Basic YW5uOmEgbG9uZyBwYXNzd29yZA=="];
    let body = r#"{"sql":"SELECT COUNT(*) FROM t"}"#;
    assert_eq!(test.send("POST", "/api/v1/query", &basic, body).0, 200);

    let (root, ann) = (test.token("root"), test.token("ann"));
    assert_ne!(root, ann);
    let (status, text) = test.query(&ann, "DELETE FROM t");
    assert!(status == 403 && text.contains("denied"), "{text}");
    let (status, text) = test.query(&root, "BEGIN; DELETE FROM t");
    assert!(
        status == 200 && text.contains(r#""in_transaction":true"#),
        "{text}"
    );
    assert!(test
        .query(&ann, "SELECT COUNT(*) FROM t")
        .1
        .contains("[[3]]"));
    let sessions = test.query(&root, "SHOW SESSIONS").1;
    assert!(
        sessions.contains(r#""ann","127.0.0.1:"#) && sessions.contains("(web)"),
        "{sessions}"
    );

    // Its transaction goes with it.
    let bearer = format!("Authorization: Bearer {root}");
    let end = || test.send("DELETE", "/api/v1/sessions", &[&bearer], "").0;
    assert_eq!((end(), end()), (204, 401));
    assert_eq!(test.query(&root, "SELECT 1 FROM t").0, 401);
    let root = test.token("root");
    test.until("the rollback", || {
        test.query(&root, "UPDATE t SET s = 'x' WHERE id = 1").0 == 200
    });

    // An administrator ends another's session: that one is told.
    let row = test.query(&root, "SHOW SESSIONS").1;
    let of_ann = row
        .split(r#","ann","#)
        .next()
        .unwrap()
        .rsplit('[')
        .next()
        .unwrap()
        .to_string();
    assert_eq!(test.query(&root, &format!("STOP SESSION {of_ann}")).0, 200);
    test.until("the end", || test.server().connections() == 1);
    assert_eq!(test.query(&ann, "SELECT 1 FROM t").0, 410);
    assert_eq!(test.query(&ann, "SELECT 1 FROM t").0, 401);

    // Nobody uses root's.
    test.until("idle sessions to end", || test.server().connections() == 0);
    assert_eq!(test.query(&root, "SELECT 1 FROM t").0, 401);
}

#[test]
fn other_web_pages_are_refused() {
    let test = Test::new(false, |_| {});
    let port = test.address.port();
    let ok = format!("Origin: http://{}", test.address);
    let localhost = [
        format!("Host: localhost:{port}"),
        format!("Origin: http://localhost:{port}"),
    ];
    let body = r#"{"sql":"DELETE FROM t"}"#;
    for (headers, status) in [
        // Sent without asking first, as a form would.
        (vec!["Content-Type: text/plain"], 415),
        (vec!["Content-Type: application/x-www-form-urlencoded"], 415),
        (vec!["Origin: http://evil.example"], 403),
        (vec!["Origin: null"], 403),
        (vec!["Origin: https://127.0.0.1"], 403),
        // A name that was pointed at this computer.
        (
            vec!["Host: evil.example", "Origin: http://evil.example"],
            403,
        ),
    ] {
        let (got, head, json) = test.send("POST", "/api/v1/query", &headers, body);
        assert_eq!(got, status, "{headers:?}: {json}");
        assert!(!head.to_lowercase().contains("access-control"), "{head}");
    }
    assert_eq!(
        test.send("GET", "/api/v1/status", &["Host: evil.example"], "")
            .0,
        403
    );
    assert_eq!(test.send("GET", "/", &["Host: evil.example"], "").0, 403);
    // The question a browser asks before sending JSON elsewhere gets no yes.
    let (status, head, _) = test.send(
        "OPTIONS",
        "/api/v1/query",
        &["Origin: http://evil.example"],
        "",
    );
    assert!(status == 403 && !head.to_lowercase().contains("access-control"));
    assert!(test.query("", "SELECT COUNT(*) FROM t").1.contains("[[3]]"));
    assert_eq!(test.send("POST", "/api/v1/query", &[&ok], body).0, 200);
    let localhost: Vec<&str> = localhost.iter().map(String::as_str).collect();
    assert_eq!(test.send("POST", "/api/v1/query", &localhost, body).0, 200);

    let (status, head, _) = test.send("GET", "/", &[], "");
    assert_eq!(status, 200);
    for header in [
        "script-src 'self'",
        "frame-ancestors 'none'",
        "nosniff",
        "no-store",
        "text/html",
    ] {
        assert!(head.contains(header), "{header}: {head}");
    }
    for (path, kind) in [
        ("/studio.js", "javascript"),
        ("/studio.css", "css"),
        ("/icon.svg", "svg"),
    ] {
        let (status, head, _) = test.send("GET", path, &[], "");
        assert!(status == 200 && head.contains(kind), "{path}: {head}");
    }
}

#[test]
fn a_statement_is_cancelled_and_does_not_block_stopping() {
    let mut test = Test::new(false, |_| {});
    let token = test.token("");
    let running = |test: &Test| {
        test.until("the statement to run", || {
            test.query("", "SHOW SESSIONS").1.matches(",0]").count()
                + test.query("", "SHOW SESSIONS").1.matches(",1]").count()
                >= 2
        })
    };
    thread::scope(|scope| {
        let slow = scope.spawn(|| test.query(&token, SLOW));
        running(&test);
        let (status, text) = test.query(&token, "SELECT 1 FROM t");
        assert!(status == 409 && text.contains("still running"), "{text}");
        assert_eq!(test.api("cancel", &token, "{}").0, 204);
        let (status, text) = slow.join().unwrap();
        assert!(
            status == 504 && text.contains(r#""kind":"stopped""#),
            "{text}"
        );
    });
    assert_eq!(test.query(&token, "SELECT 1 FROM t").0, 200);

    let mut stream = test.connect();
    let body = format!(r#"{{"sql":"{SLOW}"}}"#);
    let head = format!(
        "POST /api/v1/query HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n{body}",
        test.address,
        body.len()
    );
    stream.write_all(head.as_bytes()).unwrap();
    running(&test);
    let start = Instant::now();
    test.web.take().unwrap().stop();
    test.server.take().unwrap().stop().unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(4),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn connections_are_kept_and_bad_requests_end_them() {
    let test = Test::new(false, |config| config.max_connections = 3);
    let get = format!(
        "GET /api/v1/status HTTP/1.1\r\nHost: {}\r\n\r\n",
        test.address
    );
    let answers =
        test.raw(&(get.repeat(2) + &get.replace("\r\n\r\n", "\r\nConnection: close\r\n\r\n")));
    assert_eq!(answers.matches("HTTP/1.1 200 OK").count(), 3, "{answers}");
    let answer = test.raw("nonsense\r\n\r\n");
    assert!(answer.starts_with("HTTP/1.1 400") && answer.contains("Connection: close"));
    // A second request hidden in a refused one's body is not looked at.
    let hidden = format!(
        "POST /api/v1/query HTTP/1.1\r\nHost: {}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{get}",
        test.address,
        get.len()
    );
    assert_eq!(test.raw(&hidden).matches("HTTP/1.1").count(), 1);
    let long = format!(
        "POST /api/v1/query HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: 99999999\r\n\r\n",
        test.address
    );
    let mut stream = test.connect();
    stream.write_all(long.as_bytes()).unwrap();
    let mut start = [0; 12];
    stream.read_exact(&mut start).unwrap();
    assert_eq!(&start, b"HTTP/1.1 413");
    drop(stream);
    // No more than three at once; and their places are given back.
    test.until("places", || {
        test.raw(&get.replace("\r\n\r\n", "\r\nConnection: close\r\n\r\n"))
            .contains("200 OK")
    });
    let kept: Vec<TcpStream> = (0..3)
        .map(|_| {
            let mut stream = test.connect();
            stream.write_all(get.as_bytes()).unwrap();
            stream.read_exact(&mut start).unwrap();
            stream
        })
        .collect();
    assert_eq!(test.raw(&get), "");
    drop(kept);
    test.until("places", || {
        test.raw(&get.replace("\r\n\r\n", "\r\nConnection: close\r\n\r\n"))
            .contains("200 OK")
    });
}

#[test]
fn encryption_and_other_computers() {
    let data = |name: &str| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../rustdb-server/tests/data")
            .join(name)
    };
    let tls =
        TlsServer::from_files(&data("localhost.cert.pem"), &data("localhost.key.pem")).unwrap();
    let test = Test::new(false, |config| config.tls = Some(tls));
    let answer = test.raw("GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
    assert!(
        answer.starts_with("HTTP/1.1 400") && answer.contains("https://"),
        "{answer}"
    );

    // Never on another address without users: refused before anything listens.
    let config = WebConfig {
        address: "0.0.0.0:0".parse().unwrap(),
        ..WebConfig::default()
    };
    let error = Web::start(test.server().connector(), config).err().unwrap();
    assert!(error.to_string().contains("no users"), "{error}");

    // Sessions made inside the program are ordinary ones for everybody else.
    let mut client =
        Client::connect(&test.server().address().to_string(), &Login::default()).unwrap();
    assert!(client.execute("SHOW SESSIONS").unwrap()[0].is_ok());
}
