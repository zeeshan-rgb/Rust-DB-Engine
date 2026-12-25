//! Script tests: every `tests/scripts/NAME.sql` runs through the SQL shell against a
//! new database, and its output must equal `tests/scripts/NAME.out`.
//!
//! The shell runs as for a piped script (no prompt, line numbers of the script in
//! errors) but keeps going after an error, so one script can show many errors.
//!
//! To write the `.out` files from the current output, run with `RUSTDB_BLESS=1`, then
//! read every changed line before committing it.

use std::path::{Path, PathBuf};

use rustdb_cli::shell::{Capture, Options, Shell, Target};
use rustdb_execution::{Engine, Session};
use rustdb_protocol::{Client, Login};
use rustdb_server::{Config, Server};

fn run_script(sql: &str, db: &Path) -> String {
    let mut session = Session::new();
    session.open(db).unwrap();
    run_in(session, sql)
}

/// The same, with a server on the database and the shell connected to it.
fn run_on_server(sql: &str, db: &Path) -> String {
    let config = Config {
        address: "127.0.0.1:0".parse().unwrap(),
        ..Config::default()
    };
    let server = Server::start(Engine::create(db).unwrap(), config).unwrap();
    let client = Client::connect(&server.address().to_string(), &Login::default()).unwrap();
    let text = run_in(client, sql);
    server.stop().unwrap();
    text
}

fn run_in(target: impl Into<Target>, sql: &str) -> String {
    let mut shell = Shell::new(
        target,
        Options {
            prompt: false,
            stop_on_error: false,
            input_lines: true,
        },
    );
    let mut out = Capture::default();
    shell.run(sql.as_bytes(), &mut out);
    shell.close().unwrap();
    out.text
}

#[test]
fn scripts_give_their_expected_output() {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/scripts");
    let mut scripts: Vec<PathBuf> = std::fs::read_dir(&folder)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "sql"))
        .collect();
    scripts.sort();
    assert!(
        scripts.len() >= 5,
        "scripts missing from {}",
        folder.display()
    );
    let bless = std::env::var_os("RUSTDB_BLESS").is_some();
    let temp = std::env::temp_dir().join(format!("rustdb-scripts-{}", std::process::id()));
    std::fs::create_dir_all(&temp).unwrap();
    let mut failures = Vec::new();
    for script in &scripts {
        let name = script.file_stem().unwrap().to_string_lossy().to_string();
        // Git may check text files out with CRLF line ends on Windows.
        let sql = std::fs::read_to_string(script)
            .unwrap()
            .replace("\r\n", "\n");
        let db = temp.join(format!("{name}.rdb"));
        let _ = std::fs::remove_file(&db);
        let actual = run_script(&sql, &db);
        let expected_file = script.with_extension("out");
        if bless {
            std::fs::write(&expected_file, &actual).unwrap();
            continue;
        }
        let expected = std::fs::read_to_string(&expected_file)
            .unwrap_or_default()
            .replace("\r\n", "\n");
        if actual != expected {
            failures.push(format!(
                "{name}: output differs\n--- expected\n{expected}--- actual\n{actual}"
            ));
        }
        std::fs::remove_file(&db).unwrap();
        let actual = run_on_server(&sql, &db);
        // The one thing a server refuses for a reason of its own.
        let expected = expected.replace(
            "CREATE DATABASE makes another file and cannot run inside a transaction",
            "CREATE DATABASE is not possible through a server: it makes a file",
        );
        if actual != expected {
            failures.push(format!(
                "{name}: output differs on a server\n--- expected\n{expected}--- actual\n{actual}"
            ));
        }
    }
    let _ = std::fs::remove_dir_all(&temp);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The prompt shows an open transaction; the end of the input rolls it back
/// (Phase 7 D9), in a terminal and in a script that stops at an error.
#[test]
fn an_open_transaction_shows_in_the_prompt_and_is_rolled_back_at_the_end() {
    let temp = std::env::temp_dir().join(format!("rustdb-txn-shell-{}", std::process::id()));
    std::fs::create_dir_all(&temp).unwrap();
    let db = temp.join("t.rdb");
    let _ = std::fs::remove_file(&db);
    let run = |sql: &str, options: Options| {
        let mut session = Session::new();
        session.open(&db).unwrap();
        let mut shell = Shell::new(session, options);
        let mut out = Capture::default();
        let ok = shell.run(sql.as_bytes(), &mut out);
        shell.close().unwrap();
        (ok, out.text)
    };
    let (ok, text) = run(
        "CREATE TABLE t (a INTEGER);\nBEGIN;\nINSERT INTO t VALUES (1);\n.open other.rdb\n",
        Options::INTERACTIVE,
    );
    assert!(!ok, "the refused .open is an error");
    assert!(text.contains("rustdb> started a transaction\n"), "{text}");
    assert!(
        text.contains("rustdb (transaction)> 1 row affected"),
        "{text}"
    );
    assert!(
        text.contains("COMMIT or ROLLBACK it before .open"),
        "{text}"
    );
    assert!(
        text.ends_with("rolled back the open transaction\n"),
        "{text}"
    );
    // A script stops at its first error and rolls back.
    let (ok, text) = run(
        "BEGIN;\nINSERT INTO t VALUES (2);\nINSERT INTO t VALUES ('x');\nCOMMIT;\n",
        Options::SCRIPT,
    );
    assert!(!ok);
    assert!(!text.contains("committed"), "{text}");
    assert!(!text.contains("still open"), "{text}");
    assert!(
        text.ends_with("rolled back the open transaction\n"),
        "{text}"
    );
    let (_, text) = run("SELECT COUNT(*) FROM t;\n", Options::SCRIPT);
    assert!(text.contains("       0\n"), "nothing was committed: {text}");
    let _ = std::fs::remove_dir_all(&temp);
}
