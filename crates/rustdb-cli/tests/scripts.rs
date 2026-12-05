//! Script tests: every `tests/scripts/NAME.sql` runs through the SQL shell against a
//! new database, and its output must equal `tests/scripts/NAME.out`.
//!
//! The shell runs as for a piped script (no prompt, line numbers of the script in
//! errors) but keeps going after an error, so one script can show many errors.
//!
//! To write the `.out` files from the current output, run with `RUSTDB_BLESS=1`, then
//! read every changed line before committing it.

use std::path::{Path, PathBuf};

use rustdb_cli::shell::{Capture, Options, Shell};
use rustdb_execution::Session;

fn run_script(sql: &str, db: &Path) -> String {
    let mut session = Session::new();
    session.open(db).unwrap();
    let mut shell = Shell::new(
        session,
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
    }
    let _ = std::fs::remove_dir_all(&temp);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
