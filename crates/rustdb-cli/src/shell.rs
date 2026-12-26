//! The SQL shell behind `rustdb sql [FILE]` (design note §12), and behind `rustdb connect`
//! (Phase 9), where a server runs the statements.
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
//!
//! [`Interrupt`] stops the running statement from another thread (Ctrl+C).

use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

use rustdb_catalog::{vector_text, Value};
use rustdb_common::json::{write_real, write_text};
use rustdb_common::{Error, StopSignal};
use rustdb_execution::{Session, StatementResult};
use rustdb_protocol::{Canceller, Client, Describe};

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
.open FILE        Open FILE, creating it if it does not exist (not on a server)
.tables           List the tables
.schema [TABLE]   Show the CREATE TABLE and CREATE INDEX statements of every
                  table, or of one
.read FILE        Run the statements in FILE
.import FILE TABLE
                  Add the rows of a CSV file; its first line names the columns
.mode MODE        How rows are shown: table, csv, or json (an object for each row)
.timer on|off     Show how long statements take
.help             Show this help
.quit             Leave the shell (also .exit)

SQL statements end with ';' and may span lines. '--' starts a comment.
BEGIN; ... COMMIT; keeps several statements together (ROLLBACK drops them). A
transaction still open when the shell ends is rolled back.
";

/// What runs the statements.
pub enum Target {
    /// This program, on a database file.
    File(Session),
    Server(Client),
}

impl From<Session> for Target {
    fn from(session: Session) -> Target {
        Target::File(session)
    }
}

impl From<Client> for Target {
    fn from(client: Client) -> Target {
        Target::Server(client)
    }
}

impl Target {
    fn in_transaction(&self) -> bool {
        match self {
            Target::File(session) => session.in_transaction(),
            Target::Server(client) => client.in_transaction(),
        }
    }
}

/// Stops the shell's running statement, from another thread.
#[derive(Clone, Default)]
pub struct Interrupt(Arc<Mutex<Running>>);

#[derive(Default)]
enum Running {
    #[default]
    Nothing,
    Here(StopSignal),
    There(Canceller),
}

impl Interrupt {
    /// Asks the running statement to stop. Returns false if there is none, or if it was
    /// asked before.
    pub fn interrupt(&self) -> bool {
        match std::mem::take(&mut *self.lock()) {
            Running::Nothing => return false,
            Running::Here(signal) => signal.stop(),
            Running::There(canceller) => canceller.cancel(),
        }
        true
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Running> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The shell: what runs the statements, plus the reading loop.
pub struct Shell {
    target: Target,
    options: Options,
    interrupt: Interrupt,
    failed: bool,
    /// The server is gone: nothing more can run.
    lost: bool,
    mode: Mode,
    timer: bool,
    /// How many `.read` files are being read, one from another.
    reading: usize,
}

/// How rows are shown.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    Table,
    Csv,
    Json,
}

/// What a dot command asks the loop to do next.
enum Next {
    Read,
    Quit,
}

impl Shell {
    pub fn new(target: impl Into<Target>, options: Options) -> Shell {
        Shell {
            target: target.into(),
            options,
            interrupt: Interrupt::default(),
            failed: false,
            lost: false,
            mode: Mode::Table,
            timer: false,
            reading: 0,
        }
    }

    /// Lets `interrupt` stop this shell's statements.
    pub fn set_interrupt(&mut self, interrupt: Interrupt) {
        self.interrupt = interrupt;
    }

    /// Reads and runs `input` to its end (or `.quit`, or the first error in script
    /// mode). Returns true if nothing failed.
    pub fn run(&mut self, mut input: impl BufRead, out: &mut dyn Output) -> bool {
        self.read_all(&mut input, out);
        if self.options.prompt {
            out.out("\n");
        }
        self.roll_back_open_transaction(out);
        !self.failed
    }

    fn read_all(&mut self, input: &mut dyn BufRead, out: &mut dyn Output) {
        let mut buffer = String::new();
        let mut start = 0; // input line where `buffer` begins
        let mut line_no = 0;
        loop {
            if self.options.prompt {
                out.out(if has_text(&buffer) {
                    "   ...> "
                } else if self.target.in_transaction() {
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
                    return;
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
                    if self.must_end() {
                        break;
                    }
                    continue;
                }
            }
            buffer.push_str(&line);
            if ends_statement(&buffer) {
                self.statements(&buffer, start, out);
                buffer.clear();
                if self.must_end() {
                    break;
                }
            }
        }
        // The last statement may lack its `;`.
        if has_text(&buffer) && !self.must_end() {
            self.statements(&buffer, start, out);
        }
    }

    /// Runs a file of statements, as a script: up to its first error.
    fn read_file(&mut self, file: &str, out: &mut dyn Output) -> rustdb_common::Result<()> {
        if self.reading >= 8 {
            return Err(Error::InvalidInput(
                ".read files read each other too deeply (at most 8)".into(),
            ));
        }
        let text = read_text(file)?;
        let options = std::mem::replace(&mut self.options, Options::SCRIPT);
        let failed = std::mem::replace(&mut self.failed, false);
        self.reading += 1;
        self.read_all(&mut text.as_bytes(), out);
        self.reading -= 1;
        self.options = options;
        let failed_here = self.failed;
        self.failed |= failed;
        if failed_here && !self.lost {
            return Err(Error::InvalidInput(format!("{file} stopped at an error")));
        }
        Ok(())
    }

    /// The rows of one statement, for the shell's own use.
    fn rows(&mut self, sql: &str) -> rustdb_common::Result<Vec<Vec<Value>>> {
        let (mut results, ended) = self.execute(sql, &[]);
        ended?;
        match results.pop() {
            Some(Ok(StatementResult::Rows { rows, .. })) => Ok(rows),
            Some(Err(e)) => Err(e),
            _ => Ok(Vec::new()),
        }
    }

    /// `.import FILE TABLE`: all rows or none.
    fn import(&mut self, arg: &str, out: &mut dyn Output) -> rustdb_common::Result<()> {
        let wrong = |what: String| Error::InvalidInput(what);
        let (file, table) = arg
            .rsplit_once(char::is_whitespace)
            .ok_or_else(|| wrong(".import needs a FILE and a TABLE".into()))?;
        let name = |c: char| c.is_ascii_alphanumeric() || c == '_';
        if !table.chars().all(name) {
            return Err(wrong(format!("{table} is not a table name")));
        }
        let text = read_text(unquote(file.trim()))?;
        let mut types = std::collections::HashMap::new();
        for row in self.rows(&format!("SHOW COLUMNS FROM {table}"))? {
            if let [Value::Text(column), Value::Text(kind), ..] = &row[..] {
                types.insert(column.clone(), kind.clone());
            }
        }
        let mut csv = crate::csv::Reader::new(&text);
        let header = csv.record().map_err(wrong)?;
        let header = header.ok_or_else(|| wrong(format!("{file} is empty")))?;
        let mut columns = Vec::new();
        for column in header {
            let column = column.unwrap_or_default().trim().to_ascii_lowercase();
            let kind = types.get(&column).ok_or_else(|| {
                wrong(format!(
                    "{table} has no column named '{column}' (the first line of the file names \
                     the columns)"
                ))
            })?;
            columns.push((column, kind.clone()));
        }
        let own = !self.target.in_transaction();
        if own {
            self.do_one("BEGIN", &[])?;
        }
        let result = self.import_rows(&mut csv, table, &columns);
        match (result, own) {
            (Ok(count), _) => {
                if own {
                    self.do_one("COMMIT", &[])?;
                }
                out.out(&format!("imported {count} rows into {table}\n"));
                Ok(())
            }
            (Err(e), true) => {
                if self.target.in_transaction() {
                    self.do_one("ROLLBACK", &[])?;
                }
                Err(e)
            }
            (Err(e), false) => {
                out.err("rows imported before the error are part of the open transaction\n");
                Err(e)
            }
        }
    }

    fn do_one(&mut self, sql: &str, values: &[Value]) -> rustdb_common::Result<()> {
        let (results, ended) = self.execute(sql, values);
        for result in results {
            result?;
        }
        ended
    }

    fn import_rows(
        &mut self,
        csv: &mut crate::csv::Reader,
        table: &str,
        columns: &[(String, String)],
    ) -> rustdb_common::Result<usize> {
        const ROWS: usize = 200;
        let names: Vec<&str> = columns.iter().map(|(name, _)| name.as_str()).collect();
        let row = format!("({})", vec!["?"; columns.len()].join(", "));
        let mut count = 0;
        loop {
            let first_line = csv.line;
            let mut values = Vec::new();
            let mut rows = 0;
            while rows < ROWS {
                let line = csv.line;
                let Some(record) = csv.record().map_err(Error::InvalidInput)? else {
                    break;
                };
                if record.len() != columns.len() {
                    return Err(Error::InvalidInput(format!(
                        "line {line} has {} fields, and the first line {}",
                        record.len(),
                        columns.len()
                    )));
                }
                for (field, (name, kind)) in record.into_iter().zip(columns) {
                    values.push(value_of(field, kind).map_err(|why| {
                        Error::InvalidInput(format!("line {line}, column {name}: {why}"))
                    })?);
                }
                rows += 1;
            }
            if rows == 0 {
                return Ok(count);
            }
            let sql = format!(
                "INSERT INTO {table} ({}) VALUES {}",
                names.join(", "),
                vec![row.as_str(); rows].join(", ")
            );
            self.do_one(&sql, &values).map_err(|e| match e {
                Error::Constraint(why) => {
                    Error::Constraint(format!("{why} (in the rows from line {first_line} on)"))
                }
                e => e,
            })?;
            count += rows;
        }
    }

    /// Whether nothing more is to be read.
    fn must_end(&self) -> bool {
        self.lost || (self.failed && self.options.stop_on_error)
    }

    /// Runs statements on the target. The outer error means that the server is lost.
    fn execute(
        &mut self,
        sql: &str,
        values: &[Value],
    ) -> (
        Vec<rustdb_common::Result<StatementResult>>,
        rustdb_common::Result<()>,
    ) {
        let mut results = Vec::new();
        let ended = match &mut self.target {
            Target::File(session) => {
                let signal = StopSignal::new();
                session.set_stop_signal(signal.clone());
                *self.interrupt.lock() = Running::Here(signal);
                results = session.execute_with(sql, values);
                Ok(())
            }
            Target::Server(client) => {
                *self.interrupt.lock() = Running::There(client.canceller());
                client.execute_each(sql, values, |result| results.push(result))
            }
        };
        *self.interrupt.lock() = Running::Nothing;
        (results, ended)
    }

    /// Rolls back a transaction left open at the end of the input (decision D9).
    fn roll_back_open_transaction(&mut self, out: &mut dyn Output) {
        if !self.target.in_transaction() {
            return;
        }
        match self.execute("ROLLBACK", &[]).0.pop() {
            Some(Ok(_)) => out.err("rolled back the open transaction\n"),
            Some(Err(e)) => self.fail(out, &format!("could not roll back: {e}"), None),
            None => {}
        }
    }

    /// Closes the open database, writing everything to its file, or the connection.
    pub fn close(self) -> rustdb_common::Result<()> {
        match self.target {
            Target::File(mut session) => session.close(),
            Target::Server(_) => Ok(()),
        }
    }

    fn statements(&mut self, sql: &str, start: usize, out: &mut dyn Output) {
        let started = std::time::Instant::now();
        let (results, ended) = self.execute(sql, &[]);
        let time = started.elapsed();
        for result in results {
            match result {
                Ok(result) => out.out(&render_as(&result, self.mode)),
                Err(e) => {
                    self.error(out, e, start);
                    // A failed statement is undone on its own (Phase 7 §6).
                    if !self.options.stop_on_error && self.target.in_transaction() {
                        out.err("the transaction is still open: COMMIT or ROLLBACK\n");
                    }
                }
            }
        }
        if let Err(e) = ended {
            self.lose(out, &e, start);
        } else if self.timer {
            // Not among the rows, which may go to a file.
            out.err(&format!("time: {:.1} ms\n", time.as_secs_f64() * 1000.0));
        }
    }

    /// The connection is gone, and with it the session on the server.
    fn lose(&mut self, out: &mut dyn Output, e: &Error, line: usize) {
        self.lost = true;
        self.fail(out, &e.to_string(), Some(line));
        out.err(
            "an open transaction is rolled back; a statement that was not answered may or \
             may not have been done\n",
        );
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
            (".read", "") => Err(Error::InvalidInput(".read needs a FILE".into())),
            (".read", file) => self.read_file(unquote(file), out),
            (".import", arg) => self.import(arg, out),
            (".mode", "table") => self.set_mode(Mode::Table),
            (".mode", "csv") => self.set_mode(Mode::Csv),
            (".mode", "json") => self.set_mode(Mode::Json),
            (".mode", _) => Err(Error::InvalidInput(".mode needs table, csv or json".into())),
            (".timer", on @ ("on" | "off")) => {
                self.timer = on == "on";
                Ok(())
            }
            (".timer", _) => Err(Error::InvalidInput(".timer needs on or off".into())),
            (".tables", "") => self.describe(Describe::Tables, out),
            (".schema", table) => self.describe(Describe::Schema(table.into()), out),
            (".quit" | ".exit" | ".help" | ".tables", _) => {
                Err(Error::InvalidInput(format!("{command} takes no arguments")))
            }
            _ => Err(Error::InvalidInput(format!(
                "unknown command {command} (.help lists the commands)"
            ))),
        };
        match result {
            Err(e @ Error::Disconnected(_)) => self.lose(out, &e, line_no),
            Err(e) => self.fail(out, &e.to_string(), Some(line_no)),
            Ok(()) => {}
        }
        Next::Read
    }

    fn set_mode(&mut self, mode: Mode) -> rustdb_common::Result<()> {
        self.mode = mode;
        Ok(())
    }

    fn open(&mut self, file: &str, out: &mut dyn Output) -> rustdb_common::Result<()> {
        let Target::File(session) = &mut self.target else {
            return Err(Error::InvalidInput(
                ".open works on files: this shell is connected to a server".into(),
            ));
        };
        if session.in_transaction() {
            return Err(Error::InvalidInput(
                "a transaction is open: COMMIT or ROLLBACK it before .open".into(),
            ));
        }
        let existed = Path::new(file).exists();
        session.open(file)?;
        let verb = if existed { "opened" } else { "created" };
        out.out(&format!("{verb} {file}\n"));
        Ok(())
    }

    /// Prints a text about the open database.
    fn describe(&mut self, what: Describe, out: &mut dyn Output) -> rustdb_common::Result<()> {
        let text = match &mut self.target {
            Target::Server(client) => client.describe(what),
            Target::File(session) if session.path().is_none() => Err(Error::InvalidInput(
                "no database is open: open one first (.open FILE)".into(),
            )),
            Target::File(session) => match what {
                Describe::Tables => session.describe_tables(),
                Describe::Schema(table) => session.describe_schema(&table),
            },
        }?;
        out.out(&text);
        Ok(())
    }
}

fn read_text(file: &str) -> rustdb_common::Result<String> {
    std::fs::read_to_string(file)
        .map_err(|e| Error::InvalidInput(format!("cannot read {file}: {e}")))
}

/// A CSV field as a value of a column's type.
fn value_of(field: Option<String>, kind: &str) -> Result<Value, String> {
    let Some(text) = field else {
        return Ok(Value::Null);
    };
    match kind {
        "INTEGER" => match text.trim().parse() {
            Ok(i) => Ok(Value::Integer(i)),
            Err(_) => Err(format!("'{text}' is not an INTEGER")),
        },
        "REAL" => match text.trim().parse().map(Value::real) {
            Ok(Ok(r)) => Ok(r),
            _ => Err(format!("'{text}' is not a REAL")),
        },
        "BOOLEAN" => match text.trim().to_ascii_lowercase().as_str() {
            "true" => Ok(Value::Boolean(true)),
            "false" => Ok(Value::Boolean(false)),
            _ => Err(format!("'{text}' is not true or false")),
        },
        // A text that is to be JSON or a VECTOR is checked where it is stored.
        _ => Ok(Value::Text(text)),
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

/// A result in the shell's mode. Only rows differ.
pub fn render_as(result: &StatementResult, mode: Mode) -> String {
    let (columns, rows) = match (result, mode) {
        (StatementResult::Rows { columns, rows }, Mode::Csv | Mode::Json) => (columns, rows),
        _ => return render(result),
    };
    let mut out = String::new();
    if mode == Mode::Csv {
        crate::csv::write(&mut out, columns.iter().map(|c| Some(c.as_str())));
        for row in rows {
            let fields: Vec<Option<String>> = row.iter().map(plain).collect();
            crate::csv::write(&mut out, fields.iter().map(Option::as_deref));
        }
        return out;
    }
    for row in rows {
        for (i, (column, value)) in columns.iter().zip(row).enumerate() {
            out.push(if i == 0 { '{' } else { ',' });
            write_text(&mut out, column);
            out.push(':');
            match value {
                Value::Null => out.push_str("null"),
                Value::Integer(i) => out.push_str(&i.to_string()),
                Value::Boolean(b) => out.push_str(if *b { "true" } else { "false" }),
                Value::Text(text) => write_text(&mut out, text),
                Value::Real(r) => write_real(&mut out, *r),
                Value::Json(json) => out.push_str(json),
                Value::Vector(v) => out.push_str(&vector_text(v)),
            }
        }
        out.push_str("}\n");
    }
    out
}

/// A value without quotes; NULL is none.
fn plain(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::Text(text) | Value::Json(text) => Some(text.clone()),
        Value::Vector(v) => Some(vector_text(v)),
        Value::Boolean(b) => Some(b.to_string()),
        other => Some(other.to_string()),
    }
}

/// A value in a table cell: text without quotes, control characters escaped so one
/// row stays one line.
fn cell(value: &Value) -> String {
    match value {
        Value::Vector(v) => vector_text(v),
        // JSON has its control characters escaped already.
        Value::Json(s) => s.clone(),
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
                    Value::Integer(_) | Value::Real(_) => format!("{c:>w$}"),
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
    fn files_modes_and_imports() {
        let dir = std::env::temp_dir().join(format!("rustdb-shell-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = |name: &str| dir.join(name).display().to_string();
        let write = |name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
        write(
            "make.sql",
            "CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT, b BOOLEAN);\n",
        );
        write(
            "rows.csv",
            "S,id,b\r\n\"a,\"\"b\"\"\nc\",1,true\r\n\"\",2,\r\n,3,FALSE\r\n",
        );
        write("twice.csv", "id\n4\n5\n1\n");
        // The second batch fails: the first is undone too.
        let many: String = (10..310).map(|i| format!("{}\n", i % 290 + 10)).collect();
        write("many.csv", &format!("id\n{many}"));
        write("wrong.csv", "id,s\n6,x\n7x,y\n");
        write(
            "bad.sql",
            "INSERT INTO t (id) VALUES (8);\nSELECT nothing;\nDELETE FROM t;\n",
        );
        write("loop.sql", &format!(".read {}\n", path("loop.sql")));
        let script = format!(
            ".open {}\n.read '{}'\n.import {} t\n.mode csv\nSELECT * FROM t;\n.mode json\n\
             SELECT s, b FROM t;\n",
            path("a.rdb"),
            path("make.sql"),
            path("rows.csv"),
        );
        let (ok, text) = run(&script, Options::SCRIPT);
        assert!(ok, "{text}");
        let rows = "imported 3 rows into t\nid,s,b\n1,\"a,\"\"b\"\"\nc\",true\n2,\"\",\n3,,false\n\
                    {\"s\":\"a,\\\"b\\\"\\nc\",\"b\":true}\n{\"s\":\"\",\"b\":null}\n\
                    {\"s\":null,\"b\":false}\n";
        assert!(text.ends_with(rows), "{text}");
        for (command, why) in [
            (format!(".import {} t", path("twice.csv")), "from line 2 on"),
            (
                format!(".import {} t", path("many.csv")),
                "from line 202 on",
            ),
            (
                format!(".import {} t", path("wrong.csv")),
                "line 3, column id: '7x' is not",
            ),
            (
                format!(".import {} nope", path("rows.csv")),
                "no table named nope",
            ),
            (
                format!(".import {} t;x", path("rows.csv")),
                "not a table name",
            ),
            (".import x".into(), "needs a FILE and a TABLE"),
            (format!(".read {}", path("loop.sql")), "too deeply"),
            (".mode html".into(), "table, csv or json"),
        ] {
            let input = format!(
                ".open {}\n{command}\nSELECT COUNT(*) FROM t;\n",
                path("a.rdb")
            );
            let (ok, text) = run(&input, Options::INTERACTIVE);
            assert!(!ok && text.contains(why), "{command}: {text}");
            // Nothing of it was added.
            assert!(text.contains("       3\n(1 row)"), "{command}: {text}");
        }
        // A script in a file stops at its error, and the shell goes on.
        let input = format!(
            ".open {}\n.read {}\nSELECT id FROM t WHERE id = 8;\n.timer on\nSELECT 1 FROM t;\n",
            path("a.rdb"),
            path("bad.sql")
        );
        let (ok, text) = run(&input, Options::INTERACTIVE);
        assert!(
            !ok && text.contains(" 8\n(1 row)") && text.contains("\ntime: "),
            "{text}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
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
