//! `rustdb serve` and `rustdb connect` as programs (Phase 9): scripts through a
//! connection, a file that is being served, a server killed while clients commit, and
//! Ctrl+C.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use rustdb_catalog::Value;
use rustdb_execution::StatementResult;
use rustdb_protocol::{Client, Login};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("rustdb-net-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn rustdb(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rustdb"));
    command
        .args(args)
        .current_dir(dir)
        .env_remove("RUSTDB_PASSWORD")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Runs the program to its end with `input`.
fn run(dir: &Path, args: &[&str], input: &str) -> (Option<i32>, String, String) {
    let mut child = rustdb(dir, args).spawn().unwrap();
    // It may end without reading its input.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    let Output {
        status,
        stdout,
        stderr,
    } = child.wait_with_output().unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap().replace("\r\n", "\n");
    (status.code(), text(stdout), text(stderr))
}

/// A server in a process of its own; killed when dropped.
struct Serving {
    child: Child,
    address: String,
}

impl Serving {
    fn start(dir: &Path) -> Serving {
        Serving::start_with(dir, &[])
    }

    fn start_with(dir: &Path, options: &[&str]) -> Serving {
        let mut child = rustdb(dir, &[&["serve", "t.rdb", "--port", "0"], options].concat())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let address = line
            .strip_prefix("serving t.rdb on ")
            .and_then(|rest| rest.split_whitespace().next())
            .unwrap_or_else(|| panic!("{line:?}"))
            .to_string();
        Serving { child, address }
    }

    fn client(&self) -> Client {
        Client::connect(&self.address, &Login::default()).unwrap()
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn scripts_run_through_a_connection() {
    let dir = Dir::new("scripts");
    let (code, _, err) = run(&dir.0, &["serve", "t.rdb"], "");
    assert_eq!(code, Some(1));
    assert!(err.contains("t.rdb does not exist: create it"), "{err}");
    assert_eq!(run(&dir.0, &["create", "t.rdb"], "").0, Some(0));
    let server = Serving::start(&dir.0);

    let address = server.address.clone();
    let connect = ["connect", &address];
    let script = "CREATE TABLE t (n INTEGER);\nINSERT INTO t VALUES (1), (2);\n.tables\n\
                  SELECT SUM(n) AS total FROM t;\n";
    let (code, out, err) = run(&dir.0, &connect, script);
    assert_eq!((code, err.as_str()), (Some(0), ""));
    assert_eq!(
        out,
        "created table t\n2 rows affected\nt\ntotal\n-----\n    3\n(1 row)\n"
    );
    let (code, out, err) = run(
        &dir.0,
        &connect,
        "BEGIN;\nDELETE FROM t;\n.open x.rdb\n.quit\n",
    );
    assert_eq!(code, Some(1));
    assert_eq!(out, "started a transaction\n2 rows affected\n");
    assert!(err.contains(".open works on files"), "{err}");
    assert!(err.ends_with("rolled back the open transaction\n"), "{err}");

    // The file is the server's alone.
    let (code, _, err) = run(&dir.0, &["sql", "t.rdb"], "SELECT * FROM t;\n");
    assert_eq!(code, Some(1));
    assert!(err.contains("rustdb connect"), "{err}");

    // A client that loses its server says so and ends.
    let mut lost = rustdb(&dir.0, &connect).spawn().unwrap();
    let mut input = lost.stdin.take().unwrap();
    let mut output = BufReader::new(lost.stdout.take().unwrap());
    input.write_all(b"BEGIN;\n").unwrap();
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    assert!(line.starts_with("started a transaction"), "{line}");
    drop(server);
    input
        .write_all(b"DELETE FROM t;\nSELECT * FROM t;\n")
        .unwrap();
    drop(input);
    let mut err = String::new();
    lost.stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert_eq!(lost.wait().unwrap().code(), Some(1));
    assert_eq!(err.matches("error: disconnected").count(), 1, "{err}");
    assert!(err.contains("open transaction is rolled back"), "{err}");
    let (code, _, err) = run(&dir.0, &connect, "");
    assert_eq!(code, Some(1));
    assert!(err.contains("cannot connect to"), "{err}");
}

#[test]
fn a_killed_server_loses_no_confirmed_commit_and_keeps_none_in_part() {
    let dir = Dir::new("killed");
    assert_eq!(run(&dir.0, &["create", "t.rdb"], "").0, Some(0));
    let mut confirmed = [0i64; 3];
    for round in 0..4 {
        let mut server = Serving::start(&dir.0);
        if round == 0 {
            let sql = "CREATE TABLE t (client INTEGER, n INTEGER, part INTEGER)";
            server
                .client()
                .execute(sql)
                .unwrap()
                .pop()
                .unwrap()
                .unwrap();
        }
        let threads: Vec<_> = (0..3)
            .map(|c| {
                let mut client = server.client();
                let mut n = confirmed[c];
                std::thread::spawn(move || loop {
                    let sql = format!(
                        "BEGIN; INSERT INTO t VALUES ({c}, {n}, 1); \
                         INSERT INTO t VALUES ({c}, {n}, 2); COMMIT"
                    );
                    match client.execute(&sql) {
                        Ok(results) => {
                            // Busy is no commit; anything else must work.
                            if results.into_iter().all(|r| r.is_ok()) {
                                n += 1;
                            }
                        }
                        Err(_) => return n, // The server is gone.
                    }
                })
            })
            .collect();
        std::thread::sleep(std::time::Duration::from_millis(300 + 70 * round));
        server.child.kill().unwrap();
        for (c, t) in threads.into_iter().enumerate() {
            confirmed[c] = t.join().unwrap();
        }
        drop(server);

        let server = Serving::start(&dir.0);
        let mut client = server.client();
        for (c, confirmed) in confirmed.iter_mut().enumerate() {
            let sql = format!("SELECT COUNT(*), MAX(n) FROM t WHERE client = {c}");
            let result = client.execute(&sql).unwrap().pop().unwrap().unwrap();
            let StatementResult::Rows { rows, .. } = result else {
                panic!()
            };
            let Value::Integer(rows_found) = rows[0][0] else {
                panic!()
            };
            // The last commit may have been done without its answer arriving.
            assert!(
                rows_found == *confirmed * 2 || rows_found == *confirmed * 2 + 2,
                "client {c}: {confirmed} confirmed, {rows_found} rows"
            );
            *confirmed = rows_found / 2;
            if *confirmed > 0 {
                assert_eq!(rows[0][1], Value::Integer(*confirmed - 1));
            }
        }
    }
    assert!(confirmed.iter().sum::<i64>() > 20, "{confirmed:?}");
    let (code, out, _) = run(&dir.0, &["check", "t.rdb"], "");
    assert_eq!(code, Some(0), "{out}");
}

#[cfg(unix)]
#[test]
fn ctrl_c_stops_the_server_cleanly_and_a_running_statement() {
    let dir = Dir::new("ctrlc");
    assert_eq!(run(&dir.0, &["create", "t.rdb"], "").0, Some(0));
    let interrupt = |child: &Child| {
        let id = child.id().to_string();
        assert!(Command::new("kill")
            .args(["-INT", &id])
            .status()
            .unwrap()
            .success());
    };
    let mut server = Serving::start(&dir.0);
    let rows: Vec<String> = (0..1000).map(|i| format!("({i})")).collect();
    let insert = format!(
        "CREATE TABLE t (n INTEGER); INSERT INTO t VALUES {}; BEGIN; DELETE FROM t",
        rows.join(",")
    );
    let mut client = server.client();
    for r in client.execute(&insert).unwrap() {
        r.unwrap();
    }

    // The shell: its statement ends, it goes on.
    let mut shell = rustdb(&dir.0, &["connect", &server.address])
        .spawn()
        .unwrap();
    let mut input = shell.stdin.take().unwrap();
    let mut output = BufReader::new(shell.stdout.take().unwrap());
    input
        .write_all(
            b".tables\nSELECT COUNT(*) FROM t a JOIN t b ON a.n <= b.n + 999 \
              JOIN t c ON b.n <= c.n + 999;\n",
        )
        .unwrap();
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    assert_eq!(line, "t\n");
    std::thread::sleep(std::time::Duration::from_millis(500));
    interrupt(&shell);
    drop(input);
    let mut err = String::new();
    shell
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert!(err.contains("the statement was cancelled"), "{err}");
    assert_eq!(shell.wait().unwrap().code(), Some(1));

    interrupt(&server.child);
    assert_eq!(server.child.wait().unwrap().code(), Some(0));
    let gone = client.execute("COMMIT").unwrap_err().to_string();
    assert!(gone.contains("shutting down"), "{gone}");
    let (_, out, _) = run(&dir.0, &["sql", "t.rdb"], "SELECT COUNT(*) FROM t;\n");
    assert!(out.contains("1000"), "{out}");
}

#[test]
fn users_log_in_through_the_program() {
    let dir = Dir::new("users");
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../rustdb-server/tests/data");
    for name in ["localhost.cert.pem", "localhost.key.pem"] {
        std::fs::copy(data.join(name), dir.0.join(name)).unwrap();
    }
    std::fs::write(dir.0.join("password"), "ann's password\r\nsecond line").unwrap();
    assert_eq!(run(&dir.0, &["create", "t.rdb"], "").0, Some(0));
    let script = "CREATE TABLE t (n INTEGER);\nCREATE TABLE u (n INTEGER);\n\
                  CREATE USER root PASSWORD 'root''s password' ADMIN;\n\
                  CREATE USER ann PASSWORD 'ann''s password';\nGRANT SELECT ON t TO ann;\n";
    assert_eq!(run(&dir.0, &["sql", "t.rdb"], script).0, Some(0));
    let options = [
        "--tls-cert",
        "localhost.cert.pem",
        "--tls-key",
        "localhost.key.pem",
        "--audit-log",
        "audit.txt",
    ];
    let server = Serving::start_with(&dir.0, &options);
    let ca = ["--ca", "localhost.cert.pem", "--user", "ann"];
    let connect = |more: &[&str], input| {
        let args = [&["connect", &server.address][..], more].concat();
        run(&dir.0, &args, input)
    };
    let file = [&ca[..], &["--password-file", "password"]].concat();
    let (code, out, err) = connect(&file, ".tables\nSHOW GRANTS;\nSELECT * FROM u;\n");
    assert_eq!(code, Some(1));
    assert_eq!(
        out,
        "t\nuser | table | rights\n-----+-------+-------\nann  | t     | SELECT\n(1 row)\n"
    );
    assert!(
        err.contains("permission denied: SELECT on table u"),
        "{err}"
    );
    // Nobody to ask for the password.
    let (code, _, err) = connect(&ca, "");
    assert_eq!(code, Some(1));
    assert!(err.contains("--password-file or RUSTDB_PASSWORD"), "{err}");
    let (code, _, err) = connect(&["--user", "ann", "--password-file", "password"], "");
    assert_eq!(code, Some(1));
    assert!(err.contains("use --ca FILE"), "{err}");
    std::fs::write(dir.0.join("wrong"), "ann's passwort").unwrap();
    let wrong = [&ca[..], &["--password-file", "wrong"]].concat();
    let (code, _, err) = connect(&wrong, "");
    assert_eq!(code, Some(1));
    assert!(err.contains("wrong user name or password"), "{err}");
    drop(server);

    let audit = std::fs::read_to_string(dir.0.join("audit.txt")).unwrap();
    let lines: Vec<&str> = audit
        .lines()
        .map(|l| l.split_once(" audit: ").unwrap().1)
        .collect();
    assert_eq!(
        lines,
        [
            "ann: logged in from 127.0.0.1",
            "ann: denied: SELECT on table u (or there is no such table)",
            "ann: login from 127.0.0.1 failed: permission denied: wrong user name or password",
        ]
    );
    // Not without users and a certificate.
    let args = ["serve", "t.rdb", "--port", "0", "--listen", "0.0.0.0"];
    let (code, _, err) = run(&dir.0, &args, "");
    assert_eq!(code, Some(1));
    assert!(err.contains("there is no certificate"), "{err}");
}

/// The commands of Phase 11, as a person would use them.
#[test]
fn backup_restore_dump_and_compact() {
    let dir = Dir::new("backup");
    let sql = "CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT);\n\
               INSERT INTO t VALUES (1, 'one'), (2, 'two');\n";
    let ok = |args: &[&str], input: &str| {
        let (code, out, err) = run(&dir.0, args, input);
        assert_eq!(code, Some(0), "{args:?}: {out}{err}");
        out
    };
    let fails = |args: &[&str], why: &str| {
        let (code, out, err) = run(&dir.0, args, "");
        assert_ne!(code, Some(0), "{args:?}: {out}");
        assert!(err.contains(why), "{args:?}: {err}");
    };
    ok(&["sql", "t.rdb"], sql);
    let out = ok(&["backup", "t.rdb", "b.rdb"], "");
    assert!(
        out.starts_with("wrote and checked b.rdb: 1 tables, 2 rows"),
        "{out}"
    );
    fails(&["backup", "t.rdb", "b.rdb"], "b.rdb already exists");
    fails(&["backup", "t.rdb"], "two file names");
    fails(&["restore", "b.rdb", "t.rdb"], "t.rdb already exists");
    fails(&["restore", "missing.rdb", "x.rdb"], "");
    assert!(!dir.0.join("x.rdb").exists() && !dir.0.join("x.rdb.partial").exists());
    ok(&["restore", "b.rdb", "r.rdb"], "");
    let rows = ok(&["sql", "r.rdb"], "SELECT * FROM t;");
    assert!(rows.contains("two"), "{rows}");

    let script = ok(&["dump", "r.rdb"], "");
    assert!(script.contains("(1, 'one'), (2, 'two');"), "{script}");
    ok(&["dump", "r.rdb", "r.sql"], "");
    let file = std::fs::read_to_string(dir.0.join("r.sql")).unwrap();
    assert_eq!(file, script);
    fails(&["dump", "r.rdb", "r.sql"], "cannot create r.sql");
    ok(&["sql", "again.rdb"], &script);
    assert_eq!(ok(&["dump", "again.rdb"], ""), script);

    ok(&["sql", "r.rdb"], "DELETE FROM t WHERE id = 1;");
    let out = ok(&["compact", "r.rdb"], "");
    assert!(out.contains("KB, was"), "{out}");
    assert!(ok(&["check", "r.rdb"], "").contains("rows:      1"));

    std::fs::create_dir(dir.0.join("backups")).unwrap();
    let options = [
        "--backup-dir",
        "backups",
        "--backup-every",
        "1h",
        "--keep",
        "3",
    ];
    let server = Serving::start_with(&dir.0, &options);
    // The automatic one of the start comes first: there is only one at a time.
    let finished = || {
        let names = std::fs::read_dir(dir.0.join("backups")).unwrap();
        let names = names.map(|e| e.unwrap().file_name().into_string().unwrap());
        names.filter(|name| name.ends_with(".rdb")).count()
    };
    let start = std::time::Instant::now();
    while finished() == 0 {
        assert!(start.elapsed().as_secs() < 20);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    fails(&["backup", "t.rdb", "c.rdb"], "BACKUP, in `rustdb connect`");
    fails(&["compact", "t.rdb"], "already open");
    let out = ok(
        &["connect", &server.address],
        "BACKUP TO 'now'; SHOW STATUS;",
    );
    assert!(out.contains("last backup"), "{out}");
    assert_eq!(finished(), 2);
    drop(server);
    ok(&["restore", "backups/now.rdb", "last.rdb"], "");
}

/// The commands of Phase 12, as a person would use them.
#[test]
fn one_command_and_studio() {
    let dir = Dir::new("studio");
    let make = "CREATE TABLE t (n INTEGER); INSERT INTO t VALUES (7)";
    assert_eq!(run(&dir.0, &["sql", "t.rdb", "-c", make], "").0, Some(0));
    let (code, _, err) = run(
        &dir.0,
        &["sql", "t.rdb", "--command", "SELECT x FROM t"],
        "",
    );
    assert!(code == Some(1) && err.contains('x'), "{err}");

    let options = ["studio", "t.rdb", "--web-port", "0"];
    let mut child = rustdb(&dir.0, &options)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let first = lines.next().unwrap().unwrap();
    let second = lines.next().unwrap().unwrap();
    let address = first.split_whitespace().nth(3).unwrap().to_string();
    let serving = Serving { child, address };
    let web = second
        .strip_prefix("Studio and REST API: http://")
        .unwrap_or_else(|| panic!("{second}"));
    let web = web.trim_end_matches('/');
    let mut page = std::net::TcpStream::connect(web).unwrap();
    write!(
        page,
        "GET / HTTP/1.1\r\nHost: {web}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut text = String::new();
    page.read_to_string(&mut text).unwrap();
    assert!(text.contains("<title>RustDB Studio</title>"), "{text}");
    let args = [
        "connect",
        &serving.address,
        "-c",
        "SELECT n FROM t; SHOW TABLES",
    ];
    let (code, out, _) = run(&dir.0, &args, "");
    assert_eq!(
        (code, out.as_str()),
        (Some(0), "n\n-\n7\n(1 row)\ntable\n-----\nt\n(1 row)\n")
    );
}
