//! The SQL shell behind `rustdb sql [FILE]` (design note §12).
//!
//! It reads lines and collects them until a statement ends with `;` (outside a string
//! or comment), then runs the collected text through a [`Session`]. A line starting
//! with `.` when no statement is being collected is a dot command (`.open`, `.tables`,
//! `.schema`, `.help`, `.quit`), handled here and not by SQL.
//!
//! Two modes ([`Options`]):
//! - **interactive** (input is a terminal): prompts, keeps going after an error, and
//!   reports syntax positions within the statement typed;
//! - **script** (input is a file or pipe): no prompt, stops at the first error (as the
//!   SQL specification says a failing statement stops the rest of the input), and
//!   reports positions as lines of the script.
//!
//! The shell's exit status ([`Shell::run`]'s result) is failure if any statement or
//! command failed.
//!
//! Transactions (Phase 7 D9): the prompt shows an open one (`rustdb (transaction)> `).
//! A transaction still open when the input ends (or at `.quit`, or when a script
//! stops at an error) is rolled back, with a message on stderr.

use std::io::{BufRead, Write};
use std::path::Path;

use rustdb_catalog::Value;
use rustdb_common::Error;
use rustdb_execution::{Session, StatementResult};

/// Where the shell writes: results and prompts to `out`, errors to `err`.
pub trait Output {
    fn out(&mut self, text: &str);
    fn err(&mut self, text: &str);
}

/// Standard output and standard error.
pub struct StdOutput;

impl Output for StdOutput {
    fn out(&mut self, text: &str) {
        let mut stdout = std::io::stdout().lock();
        // A closed pipe (`rustdb sql | head`) is not worth a panic.
        let _ = stdout.write_all(text.as_bytes());
        let _ = stdout.flush();
    }

    fn err(&mut self, text: &str) {
        let _ = std::io::stderr().lock().write_all(text.as_bytes());
    }
}

/// Everything in one string, errors in place: for tests.
#[derive(Default)]
pub struct Capture {
    pub text: String,
}

impl Output for Capture {
    fn out(&mut self, text: &str) {
        self.text.push_str(text);
    }

    fn err(&mut self, text: &str) {
        self.text.push_str(text);
    }
}

/// How the shell behaves. See the module notes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    /// Show `rustdb> ` prompts.
    pub prompt: bool,
    /// Stop reading at the first failed statement or command.
    pub stop_on_error: bool,
    /// Report error positions as lines of the whole input, not of one statement.
    pub input_lines: bool,
}

impl Options {
    pub const INTERACTIVE: Options = Options {
        prompt: true,
        stop_on_error: false,
        input_lines: false,
    };
    pub const SCRIPT: Options = Options {
        prompt: false,
        stop_on_error: true,
        input_lines: true,
    };
}

pub const HELP: &str = "\
.open FILE        Open FILE, creating it if it does not exist
.tables           List the tables
.schema [TABLE]   Show the CREATE TABLE and CREATE INDEX statements of every
                  table, or of one
.help             Show this help
.quit             Leave the shell (also .exit)

SQL statements end with ';' and may span lines. '--' starts a comment.
BEGIN; ... COMMIT; keeps several statements together (ROLLBACK drops them). A
transaction still open when the shell ends is rolled back.
";

/// The shell: a session plus the reading loop.
pub struct Shell {
    session: Session,
    options: Options,
    failed: bool,
}

/// What a dot command asks the loop to do next.
enum Next {
    Read,
    Quit,
}

impl Shell {
    pub fn new(session: Session, options: Options) -> Shell {
        Shell {
            session,
            options,
            failed: false,
        }
    }

    /// Reads and runs `input` to its end (or `.quit`, or the first error in script
    /// mode). Returns true if nothing failed.
    pub fn run(&mut self, mut input: impl BufRead, out: &mut dyn Output) -> bool {
        let mut buffer = String::new();
        let mut start = 0; // input line where `buffer` begins
        let mut line_no = 0;
        loop {
            if self.options.prompt {
                out.out(if has_text(&buffer) {
                    "   ...> "
                } else if self.session.in_transaction() {
                    "rustdb (transaction)> "
                } else {
                    "rustdb> "
                });
            }
            let mut line = String::new();
            match input.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => line_no += 1,
                Err(e) => {
                    self.fail(out, &format!("cannot read line {}: {e}", line_no + 1), None);
                    return false;
                }
            }
            if line_no == 1 {
                // Editors and PowerShell often start a UTF-8 file with a byte order mark.
                if let Some(rest) = line.strip_prefix('\u{FEFF}') {
                    line = rest.to_string();
                }
            }
            if !has_text(&buffer) {
                // Only blank lines and comments so far: drop them.
                buffer.clear();
                start = line_no;
                if line.trim_start().starts_with('.') {
                    if let Next::Quit = self.dot_command(line.trim(), line_no, out) {
                        break;
                    }
                    if self.failed && self.options.stop_on_error {
                        break;
                    }
                    continue;
                }
            }
            buffer.push_str(&line);
            if ends_statement(&buffer) {
                self.statements(&buffer, start, out);
                buffer.clear();
                if self.failed && self.options.stop_on_error {
                    break;
                }
            }
        }
        // The last statement may lack its `;`.
        if has_text(&buffer) && !(self.failed && self.options.stop_on_error) {
            self.statements(&buffer, start, out);
        }
        if self.options.prompt {
            out.out("\n");
        }
        self.roll_back_open_transaction(out);
        !self.failed
    }

    /// Rolls back a transaction left open at the end of the input (decision D9).
    fn roll_back_open_transaction(&mut self, out: &mut dyn Output) {
        if !self.session.in_transaction() {
            return;
        }
        match self.session.execute("ROLLBACK").pop() {
            Some(Ok(_)) => out.err("rolled back the open transaction\n"),
            Some(Err(e)) => self.fail(out, &format!("could not roll back: {e}"), None),
            None => {}
        }
    }

    /// Closes the open database, writing everything to its file.
    pub fn close(mut self) -> rustdb_common::Result<()> {
        self.session.close()
    }

    fn statements(&mut self, sql: &str, start: usize, out: &mut dyn Output) {
        for result in self.session.execute(sql) {
            match result {
                Ok(result) => out.out(&render(&result)),
                Err(e) => {
                    self.error(out, e, start);
                    // A failed statement is undone on its own (Phase 7 §6).
                    if !self.options.stop_on_error && self.session.in_transaction() {
                        out.err("the transaction is still open: COMMIT or ROLLBACK\n");
                    }
                }
            }
        }
    }

    fn error(&mut self, out: &mut dyn Output, e: Error, start: usize) {
        match e {
            // Positions inside the statement become positions in the script.
            Error::Syntax(msg) if self.options.input_lines => {
                let shifted = shift_line(&msg, start - 1);
                self.fail(out, &Error::Syntax(shifted).to_string(), None);
            }
            e => self.fail(out, &e.to_string(), Some(start)),
        }
    }

    fn fail(&mut self, out: &mut dyn Output, msg: &str, line: Option<usize>) {
        self.failed = true;
        match line {
            Some(line) if self.options.input_lines => {
                out.err(&format!("error: {msg} (line {line})\n"))
            }
            _ => out.err(&format!("error: {msg}\n")),
        }
    }

    fn dot_command(&mut self, line: &str, line_no: usize, out: &mut dyn Output) -> Next {
        let (command, arg) = match line.split_once(char::is_whitespace) {
            Some((command, arg)) => (command, arg.trim()),
            None => (line, ""),
        };
        let result = match (command, arg) {
            (".quit" | ".exit", "") => return Next::Quit,
            (".help", "") => {
                out.out(HELP);
                Ok(())
            }
            (".open", "") => Err(Error::InvalidInput(".open needs a FILE".into())),
            (".open", file) => self.open(unquote(file), out),
            (".tables", "") => self.tables(out),
            (".schema", table) => self.schema(table, out),
            (".quit" | ".exit" | ".help" | ".tables", _) => {
                Err(Error::InvalidInput(format!("{command} takes no arguments")))
            }
            _ => Err(Error::InvalidInput(format!(
                "unknown command {command} (.help lists the commands)"
            ))),
        };
        if let Err(e) = result {
            self.fail(out, &e.to_string(), Some(line_no));
        }
        Next::Read
    }

    fn open(&mut self, file: &str, out: &mut dyn Output) -> rustdb_common::Result<()> {
        if self.session.in_transaction() {
            return Err(Error::InvalidInput(
                "a transaction is open: COMMIT or ROLLBACK it before .open".into(),
            ));
        }
        let existed = Path::new(file).exists();
        self.session.open(file)?;
        let verb = if existed { "opened" } else { "created" };
        out.out(&format!("{verb} {file}\n"));
        Ok(())
    }

    /// Runs `f` on the open database as the session sees it (Phase 7: a reader sees
    /// the last commit, the session's own transaction included).
    fn read<R>(
        &mut self,
        f: impl FnOnce(&mut rustdb_catalog::Database) -> rustdb_common::Result<R>,
    ) -> rustdb_common::Result<R> {
        if self.session.path().is_none() {
            return Err(Error::InvalidInput(
                "no database is open: open one first (.open FILE)".into(),
            ));
        }
        self.session.read_database(f)
    }

    fn tables(&mut self, out: &mut dyn Output) -> rustdb_common::Result<()> {
        let mut names: Vec<String> =
            self.read(|db| Ok(db.tables().iter().map(|t| t.name.clone()).collect()))?;
        names.sort();
        if names.is_empty() {
            out.out("no tables\n");
        }
        for name in names {
            out.out(&format!("{name}\n"));
        }
        Ok(())
    }

    fn schema(&mut self, table: &str, out: &mut dyn Output) -> rustdb_common::Result<()> {
        let text = self.read(|db| {
            let mut schemas = if table.is_empty() {
                db.tables().into_iter().cloned().collect()
            } else {
                vec![db.table(table)?.clone()]
            };
            schemas.sort_by(|a, b| a.name.cmp(&b.name));
            let mut text = String::new();
            if schemas.is_empty() {
                text.push_str("no tables\n");
            }
            for schema in schemas {
                text.push_str(&format!("CREATE TABLE {schema};\n"));
                // The PRIMARY KEY index is part of CREATE TABLE.
                for index in db.table_indexes(&schema.name)? {
                    if index.primary {
                        continue;
                    }
                    let columns: Vec<&str> = index
                        .columns
                        .iter()
                        .map(|&c| schema.columns[c].name.as_str())
                        .collect();
                    let unique = if index.unique { "UNIQUE " } else { "" };
                    text.push_str(&format!(
                        "CREATE {unique}INDEX {} ON {} ({});\n",
                        index.name,
                        schema.name,
                        columns.join(", ")
                    ));
                }
            }
            Ok(text)
        })?;
        out.out(&text);
        Ok(())
    }
}

/// `'file name'` or `"file name"` → `file name`.
fn unquote(arg: &str) -> &str {
    for q in ['\'', '"'] {
        if let Some(inner) = arg.strip_prefix(q).and_then(|a| a.strip_suffix(q)) {
            return inner;
        }
    }
    arg
}

/// The last character that is not blank or inside a comment, and whether the text
/// ends inside a string.
fn scan(text: &str) -> (Option<char>, bool) {
    let mut chars = text.chars().peekable();
    let mut last = None;
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            // `''` inside a string leaves it and enters it again: same result.
            if c == '\'' {
                in_string = false;
            }
            continue;
        }
        match c {
            '\'' => {
                in_string = true;
                last = Some(c);
            }
            '-' if chars.peek() == Some(&'-') => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            }
            c if c.is_whitespace() => {}
            c => last = Some(c),
        }
    }
    (last, in_string)
}

/// Whether `text` holds anything but blanks and comments.
fn has_text(text: &str) -> bool {
    let (last, in_string) = scan(text);
    last.is_some() || in_string
}

/// Whether `text` ends a statement: its last character outside strings and comments
/// is `;`.
fn ends_statement(text: &str) -> bool {
    let (last, in_string) = scan(text);
    !in_string && last == Some(';')
}

/// `"2:5: msg"` shifted by 10 lines → `"12:5: msg"`. Syntax errors start with
/// `line:column` (rustdb-sql's documented format); anything else is left alone.
fn shift_line(msg: &str, by: usize) -> String {
    if let Some((line, rest)) = msg.split_once(':') {
        if let Ok(line) = line.parse::<usize>() {
            return format!("{}:{rest}", line.saturating_add(by));
        }
    }
    msg.to_string()
}

/// A result as the shell prints it.
pub fn render(result: &StatementResult) -> String {
    match result {
        StatementResult::Done { message } => format!("{message}\n"),
        StatementResult::Affected { count: 1 } => "1 row affected\n".into(),
        StatementResult::Affected { count } => format!("{count} rows affected\n"),
        StatementResult::Rows { columns, rows } => table(columns, rows),
        StatementResult::Explain { plan } => plan.clone(),
    }
}

/// A value in a table cell: text without quotes, control characters escaped so one
/// row stays one line.
fn cell(value: &Value) -> String {
    match value {
        Value::Text(s) => s
            .chars()
            .flat_map(|c| {
                let escaped: Vec<char> = if c.is_control() {
                    c.escape_default().collect()
                } else {
                    vec![c]
                };
                escaped
            })
            .collect(),
        other => other.to_string(),
    }
}

/// Rows as an aligned table:
///
/// ```text
/// id | name
/// ---+-----
///  1 | ada
/// (1 row)
/// ```
///
/// Widths count characters, so wide characters (CJK, emoji) can misalign columns.
fn table(columns: &[String], rows: &[Vec<Value>]) -> String {
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|row| row.iter().map(cell).collect())
        .collect();
    let mut widths: Vec<usize> = columns.iter().map(|c| c.chars().count()).collect();
    for row in &cells {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut text = String::new();
    let mut line = |parts: Vec<String>, sep: &str| {
        text.push_str(parts.join(sep).trim_end());
        text.push('\n');
    };
    line(
        columns
            .iter()
            .zip(&widths)
            .map(|(c, &w)| format!("{c:<w$}"))
            .collect(),
        " | ",
    );
    line(widths.iter().map(|&w| "-".repeat(w)).collect(), "-+-");
    for (row, values) in cells.iter().zip(rows) {
        line(
            row.iter()
                .zip(&widths)
                .zip(values)
                .map(|((c, &w), v)| match v {
                    Value::Integer(_) => format!("{c:>w$}"),
                    _ => format!("{c:<w$}"),
                })
                .collect(),
            " | ",
        );
    }
    let n = rows.len();
    text.push_str(&format!("({n} {})\n", if n == 1 { "row" } else { "rows" }));
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statement_ends_only_outside_strings_and_comments() {
        assert!(ends_statement("SELECT 1 FROM t;"));
        assert!(ends_statement("SELECT 1 FROM t; -- done\n"));
        assert!(ends_statement("SELECT 1 FROM t;  \n\n"));
        assert!(!ends_statement("SELECT ';"));
        assert!(!ends_statement("SELECT 1 -- ;\n"));
        assert!(ends_statement("SELECT 'it''s;' FROM t;"));
        assert!(!ends_statement("SELECT 'it''s; FROM t;"));
        assert!(!ends_statement(""));
        assert!(!has_text("  -- only a comment\n\n"));
        assert!(has_text("'"));
        assert!(has_text("a - b"));
    }

    #[test]
    fn syntax_positions_shift_by_lines() {
        assert_eq!(shift_line("2:5: expected X", 10), "12:5: expected X");
        assert_eq!(shift_line("no position", 10), "no position");
    }

    #[test]
    fn tables_are_aligned() {
        let columns = vec!["id".to_string(), "name".to_string(), "ok".to_string()];
        let rows = vec![
            vec![Value::Integer(7), "ada".into(), Value::Boolean(true)],
            vec![Value::Integer(-12), Value::Null, Value::Null],
            vec![
                Value::Integer(3),
                "line\nbreak".into(),
                Value::Boolean(false),
            ],
        ];
        assert_eq!(
            table(&columns, &rows),
            "\
id  | name        | ok
----+-------------+------
  7 | ada         | TRUE
-12 | NULL        | NULL
  3 | line\\nbreak | FALSE
(3 rows)
"
        );
        assert_eq!(table(&columns[..1], &[]), "id\n--\n(0 rows)\n");
    }

    fn run(input: &str, options: Options) -> (bool, String) {
        let mut shell = Shell::new(Session::new(), options);
        let mut out = Capture::default();
        let ok = shell.run(input.as_bytes(), &mut out);
        (ok, out.text)
    }

    #[test]
    fn dot_commands_without_a_database() {
        let (ok, text) = run(
            ".help\n.bogus\n.tables\n.quit\n.help\n",
            Options::INTERACTIVE,
        );
        assert!(!ok);
        assert_eq!(
            text.matches("Show this help").count(),
            1,
            "stops at .quit: {text}"
        );
        assert!(text.contains("error: invalid input: unknown command .bogus"));
        assert!(text.contains("error: invalid input: no database is open"));
        assert!(text.starts_with("rustdb> .open FILE"));
    }

    #[test]
    fn script_mode_stops_at_the_first_error_and_counts_lines() {
        let (ok, text) = run(
            "\u{FEFF}-- comment\n\nSELECT\n  1 FRM t;\nSELECT 2;\n",
            Options::SCRIPT,
        );
        assert!(!ok);
        assert_eq!(
            text,
            "error: syntax error at 4:5: expected FROM, found name frm\n"
        );
        let (ok, text) = run("SELECT 1 FROM t;\n", Options::SCRIPT);
        assert!(!ok);
        assert!(text.ends_with("(line 1)\n"), "{text}");
    }
}
