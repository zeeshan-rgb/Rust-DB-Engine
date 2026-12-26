//! Session: the open database (if any) and the SQL run against it (design note §11).
//!
//! ```text
//! let mut session = Session::new();
//! session.open("company.rdb")?;            // opens it, or creates it if missing
//! for result in session.execute("CREATE TABLE t (a INTEGER); SELECT * FROM t") { ... }
//! session.close()?;
//! ```
//!
//! [`Session::execute`] parses all the text first: a syntax error anywhere runs
//! nothing. Then it runs the statements in order and stops at the first one that
//! fails; statements before it stay done.
//!
//! CREATE DATABASE (decision D2) creates `name.rdb` next to the open database, or in
//! the current folder if none is open, and does not switch to it.
//!
//! **Several sessions on one database** (Phase 7): a session holds a connection to an
//! [`Engine`]. [`Session::open`] opens an engine of its own; [`Session::connect`]
//! joins one that other sessions (other threads) use too. `BEGIN` makes the session
//! the database's one writer until `COMMIT` or `ROLLBACK`; meanwhile other sessions'
//! SELECTs see the last commit, and their changes wait (up to the busy timeout, then
//! fail as busy). A changing statement outside `BEGIN` is a writer for its own length.
//! See docs/phase7/TRANSACTIONS_DESIGN.md.
//!
//! **Users** (Phase 10): a session may do everything, unless [`Session::set_remote`] was
//! called. Then, once the database has users, [`Session::log_in`] comes first, and every
//! statement is checked against the user's rights, in the same state of the database it
//! runs in. See docs/phase10/SECURITY_DESIGN.md.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rustdb_catalog::{
    create_index_sql, vector_text, Database, DefinitionKind, Rights, TableSchema, TablesReport,
    Value,
};
use rustdb_common::{Error, Result, StopSignal};
use rustdb_sql::ast::Right;
use rustdb_sql::{Defined, Literal, Real, Statement};
use rustdb_storage::{FileKind, History, Page};
use rustdb_transaction::{Connection, Engine};

use crate::access::{Identity, Power};
use crate::binder::{bind, kind_of, relation_columns};
use crate::executor::{execute_with, Limits, StatementResult};
use crate::host::{Host, SESSION_COLUMNS};
use crate::password;
use crate::planner::Optimizer;

/// Gets a line for each change of users and rights, and each refused statement.
pub type Audit = Arc<dyn Fn(&str) + Send + Sync>;

/// The open database, and the place SQL statements run.
#[derive(Default)]
pub struct Session {
    open: Option<Open>,
    optimizer: Optimizer,
    max_memory: Option<usize>,
    /// Used through a server: statements may not touch other files.
    remote: bool,
    identity: Identity,
    audit: Option<Audit>,
    host: Option<Arc<dyn Host>>,
}

struct Open {
    path: PathBuf,
    // Field order matters: the connection (which may roll back) goes before the
    // engine handle.
    connection: Connection,
    engine: Engine,
}

impl Session {
    /// A session with no database open.
    pub fn new() -> Session {
        Session::default()
    }

    /// A session on a database other sessions may share.
    pub fn connect(engine: &Engine) -> Session {
        Session {
            open: Some(Open {
                path: engine.path().to_path_buf(),
                connection: engine.connect(),
                engine: engine.clone(),
            }),
            ..Session::default()
        }
    }

    /// Opens the database file at `path`, creating it if it does not exist. Closes the
    /// database open before, first (so opening the same file again works). If opening
    /// fails, no database is open afterwards.
    pub fn open(&mut self, path: impl AsRef<Path>) -> Result<()> {
        self.close()?;
        let path = path.as_ref();
        let engine = if path.exists() {
            Engine::open(path)?
        } else {
            Engine::create(path)?
        };
        self.open = Session::connect(&engine).open;
        Ok(())
    }

    /// Leaves the open database, rolling back a transaction left open. If no other
    /// session uses the database, it is closed, writing everything to its file. Does
    /// nothing if none is open.
    pub fn close(&mut self) -> Result<()> {
        match self.open.take() {
            Some(Open {
                connection, engine, ..
            }) => {
                drop(connection);
                engine.close()
            }
            None => Ok(()),
        }
    }

    /// The file of the open database.
    pub fn path(&self) -> Option<&Path> {
        self.open.as_ref().map(|open| open.path.as_path())
    }

    /// The engine of the open database, to connect more sessions to it.
    pub fn engine(&self) -> Option<&Engine> {
        self.open.as_ref().map(|open| &open.engine)
    }

    /// Whether a transaction opened with `BEGIN` is open.
    pub fn in_transaction(&self) -> bool {
        self.open
            .as_ref()
            .is_some_and(|open| open.connection.in_transaction())
    }

    /// How long a statement waits while another session is the writer (default 5
    /// seconds; zero means do not wait).
    pub fn set_busy_timeout(&mut self, timeout: Duration) {
        if let Some(open) = self.open.as_mut() {
            open.connection.set_busy_timeout(timeout);
        }
    }

    /// How long a SELECT outside a transaction goes on while others wait, before it lets
    /// them go first (10 ms if not set). Applies to the open database.
    pub fn set_turn_length(&mut self, length: Duration) {
        if let Ok(connection) = self.connection() {
            connection.set_turn_length(length);
        }
    }

    /// The signal that stops this session's statements from now on. It stays set once
    /// it was given, so each `execute` that can be stopped gets a new one.
    pub fn set_stop_signal(&mut self, signal: StopSignal) {
        if let Some(open) = self.open.as_mut() {
            open.connection.set_stop_signal(signal);
        }
    }

    /// The longest a statement may run (default: no limit), not counting the time it
    /// waits for its turn. COMMIT is never stopped.
    pub fn set_time_limit(&mut self, limit: Option<Duration>) {
        if let Some(open) = self.open.as_mut() {
            open.connection.set_time_limit(limit);
        }
    }

    /// The most memory, roughly, that one statement's rows may take while it runs, its
    /// result among them (default: no limit).
    pub fn set_max_memory(&mut self, bytes: Option<usize>) {
        self.max_memory = bytes;
    }

    /// For a session used through a server: refuses CREATE DATABASE, which would make
    /// files on the server's disk, and everything until [`Session::log_in`] if the
    /// database has users.
    pub fn set_remote(&mut self) {
        self.remote = true;
        self.identity = Identity::Guest;
    }

    /// Where to report security events.
    pub fn set_audit(&mut self, audit: Audit) {
        self.audit = Some(audit);
    }

    /// The server this session belongs to.
    pub fn set_host(&mut self, host: Arc<dyn Host>) {
        self.host = Some(host);
    }

    /// The user who logged in, if one did.
    pub fn user(&self) -> Option<&str> {
        match &self.identity {
            Identity::User { name, .. } => Some(name),
            _ => None,
        }
    }

    /// Whether the database has users, so that a remote session must log in.
    /// Does not wait for other sessions.
    pub fn has_users(&self) -> bool {
        self.engine()
            .is_some_and(|engine| !engine.users().is_empty())
    }

    /// Makes this session work for a user. A wrong name and a wrong password give the
    /// same error after the same work.
    pub fn log_in(&mut self, user: &str, password: &str) -> Result<()> {
        // As of the last commit, without waiting behind a long statement. Should it be out
        // of date a moment later, the first statement notices.
        let users = self.engine().map(Engine::users).unwrap_or_default();
        let found = users.get(user).ok().cloned();
        let hash = found.as_ref().map(|user| user.password_hash.as_str());
        match (password::matches(password, hash), found) {
            (true, Some(user)) => {
                self.identity = Identity::User {
                    id: user.id,
                    name: user.name,
                    password_hash: user.password_hash,
                };
                Ok(())
            }
            _ => Err(Error::Denied("wrong user name or password".into())),
        }
    }

    /// How this session's statements are planned from now on. Only for tests and
    /// benchmarks: the default is the one to use.
    pub fn set_optimizer(&mut self, optimizer: Optimizer) {
        self.optimizer = optimizer;
    }

    /// Runs `f` on the database as this session sees it, for things that are not SQL
    /// (benchmarks). `f` must only read. For administrators.
    pub fn read_database<R>(&mut self, f: impl FnOnce(&mut Database) -> Result<R>) -> Result<R> {
        self.read_with_power(|db, power| {
            power.need_admin("read everything")?;
            f(db)
        })
    }

    fn read_with_power<R>(
        &mut self,
        f: impl FnOnce(&mut Database, Power) -> Result<R>,
    ) -> Result<R> {
        let identity = self.identity.clone();
        self.connection()?.read(|db| {
            let power = identity.power(db)?;
            f(db, power)
        })
    }

    /// The names of the tables, one per line, then those of the views (the shell's
    /// `.tables`).
    pub fn describe_tables(&mut self) -> Result<String> {
        self.read_with_power(|db, power| {
            let mut names = visible_tables(db, power);
            let views = db.definitions().of_kind(DefinitionKind::View);
            let views = views.filter(|v| power.sees_id(db, v.id));
            names.extend(views.map(|v| format!("{} (view)", v.name)));
            if names.is_empty() {
                return Ok("no tables\n".into());
            }
            Ok(names.iter().map(|name| format!("{name}\n")).collect())
        })
    }

    /// The CREATE statements of `table` (or view), or of everything if it is empty (the
    /// shell's `.schema`).
    pub fn describe_schema(&mut self, table: &str) -> Result<String> {
        self.read_with_power(|db, power| {
            let all = power == Power::Everything;
            if let Some(view) = db.view(table).filter(|_| all) {
                return Ok(format!("{};\n", view.sql));
            }
            let mut schemas: Vec<_> = if table.is_empty() {
                db.tables()
                    .into_iter()
                    .filter(|t| power.sees(db, t))
                    .cloned()
                    .collect()
            } else {
                vec![visible_table(db, power, table)?]
            };
            schemas.sort_by(|a, b| a.name.cmp(&b.name));
            let mut text = String::new();
            let definitions = |kind| -> String {
                let all = db.definitions().in_order(kind).into_iter();
                all.map(|d| format!("{};\n", d.sql)).collect()
            };
            let whole = all && table.is_empty();
            if whole {
                text.push_str(&definitions(DefinitionKind::Function));
            }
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
                    text.push_str(&format!("{};\n", create_index_sql(&schema, &index)));
                }
            }
            if whole {
                text.push_str(&definitions(DefinitionKind::View));
                text.push_str(&definitions(DefinitionKind::Trigger));
            }
            Ok(text)
        })
    }

    /// Checks every table and index (`Database::check_tables`). Waits to be the only
    /// user of the database; refused inside a transaction.
    pub fn check_tables(&mut self) -> Result<TablesReport> {
        let identity = self.identity.clone();
        self.connection()?.exclusive(|db| {
            identity.power(db)?.need_admin("check the database")?;
            db.check_tables()
        })
    }

    /// Runs every statement in `sql`, in order. Returns one result per statement run;
    /// if one fails, its error is the last element and the statements after it did
    /// not run. A syntax error anywhere in `sql` runs nothing.
    pub fn execute(&mut self, sql: &str) -> Vec<Result<StatementResult>> {
        self.execute_with(sql, &[])
    }

    /// [`Session::execute`], with a value for each `?` in `sql`, in order.
    pub fn execute_with(&mut self, sql: &str, values: &[Value]) -> Vec<Result<StatementResult>> {
        let mut results = Vec::new();
        self.execute_each(sql, values, |result| {
            results.push(result);
            true
        });
        results
    }

    /// [`Session::execute_with`], handing each result over as soon as its statement is done,
    /// before the next one starts. `give` returns false to run no more statements.
    pub fn execute_each(
        &mut self,
        sql: &str,
        values: &[Value],
        mut give: impl FnMut(Result<StatementResult>) -> bool,
    ) {
        let values: Result<Vec<Literal>> = values.iter().map(literal).collect();
        let statements = match values.and_then(|v| rustdb_sql::parse_with(sql, &v)) {
            Ok(statements) => statements,
            Err(e) => {
                give(Err(e));
                return;
            }
        };
        for statement in &statements {
            let result = self.run(statement);
            if let Err(Error::Denied(why)) = &result {
                self.report(&format!("denied: {why}"));
            }
            let failed = result.is_err();
            if !give(result) || failed {
                return;
            }
        }
    }

    fn connection(&mut self) -> Result<&mut Connection> {
        match self.open.as_mut() {
            Some(open) => Ok(&mut open.connection),
            None => Err(Error::InvalidInput(
                "no database is open: open one first (.open FILE in the shell)".into(),
            )),
        }
    }

    fn report(&self, what: &str) {
        if let Some(audit) = &self.audit {
            audit(&format!("{}: {what}", self.identity.name()));
        }
    }

    fn run(&mut self, statement: &Statement) -> Result<StatementResult> {
        if let Statement::CreateDatabase { name } = statement {
            return self.create_database(name);
        }
        let limits = Limits {
            optimizer: self.optimizer.clone(),
            max_memory: self.max_memory,
        };
        let identity = self.identity.clone();
        let connection = self.connection()?;
        let done = |message: &str| {
            Ok(StatementResult::Done {
                message: message.into(),
            })
        };
        match statement {
            Statement::Begin => {
                // It keeps others from writing.
                connection.read(|db| identity.power(db))?;
                connection.begin()?;
                done("started a transaction")
            }
            Statement::Commit => {
                connection.commit()?;
                done("committed")
            }
            Statement::Rollback => {
                connection.rollback()?;
                done("rolled back")
            }
            Statement::Backup { .. }
            | Statement::ShowStatus
            | Statement::ShowSessions
            | Statement::Promote
            | Statement::StopSession { .. } => self.administer(statement),
            Statement::CreateUser { .. }
            | Statement::SetPassword { .. }
            | Statement::DropUser { .. }
            | Statement::Grant { .. }
            | Statement::Revoke { .. } => self.manage_users(statement),
            Statement::ShowUsers => self.read_with_power(|db, power| {
                power.need_admin("list the users")?;
                Ok(StatementResult::Rows {
                    columns: vec!["user".into(), "admin".into()],
                    rows: db
                        .users()
                        .map(|u| vec![Value::from(u.name.as_str()), Value::Boolean(u.admin)])
                        .collect(),
                })
            }),
            Statement::ShowTables => {
                let names = self.read_with_power(|db, power| Ok(visible_tables(db, power)))?;
                Ok(StatementResult::Rows {
                    columns: vec!["table".into()],
                    rows: names
                        .into_iter()
                        .map(|name| vec![Value::Text(name)])
                        .collect(),
                })
            }
            Statement::ShowColumns { table } => self.read_with_power(|db, power| {
                let schema = match db.view(table) {
                    Some(view) if power.sees_id(db, view.id) => relation_columns(db, table)?,
                    _ => visible_table(db, power, table)?,
                };
                Ok(StatementResult::Rows {
                    columns: ["column", "type", "not_null", "primary_key"]
                        .map(String::from)
                        .to_vec(),
                    rows: schema
                        .columns
                        .iter()
                        .map(|c| {
                            vec![
                                c.name.as_str().into(),
                                c.data_type.to_string().as_str().into(),
                                Value::Boolean(c.not_null || c.primary_key),
                                Value::Boolean(c.primary_key),
                            ]
                        })
                        .collect(),
                })
            }),
            Statement::ShowDefinitions { what } => {
                self.read_with_power(|db, power| show_definitions(db, power, *what))
            }
            Statement::ShowIndexes { table } => self.read_with_power(|db, power| {
                let schema = visible_table(db, power, table)?;
                let rows = db.table_indexes(table)?.into_iter().map(|index| {
                    let columns: Vec<&str> = index
                        .columns
                        .iter()
                        .map(|&c| schema.columns[c].name.as_str())
                        .collect();
                    vec![
                        index.name.as_str().into(),
                        columns.join(", ").as_str().into(),
                        Value::Boolean(index.unique),
                        Value::Boolean(index.primary),
                        Value::Boolean(index.fulltext),
                    ]
                });
                Ok(StatementResult::Rows {
                    rows: rows.collect(),
                    columns: ["index", "columns", "unique", "primary_key", "fulltext"]
                        .map(String::from)
                        .to_vec(),
                })
            }),
            Statement::ShowGrants => self.read_with_power(|db, power| {
                let tables = db.tables().into_iter().map(|t| (&t.name, t.id));
                let views = db.definitions().of_kind(DefinitionKind::View);
                let mut tables: Vec<_> = tables.chain(views.map(|v| (&v.name, v.id))).collect();
                tables.sort_unstable();
                let mut rows = Vec::new();
                for user in db.users() {
                    if power != Power::Everything && power != Power::Granted(user.id) {
                        continue;
                    }
                    for (table, id) in &tables {
                        let rights = db.rights(user.id, *id);
                        if !rights.is_none() {
                            rows.push(vec![
                                Value::from(user.name.as_str()),
                                Value::from(table.as_str()),
                                Value::from(rights.to_string().as_str()),
                            ]);
                        }
                    }
                }
                Ok(StatementResult::Rows {
                    columns: vec!["user".into(), "table".into(), "rights".into()],
                    rows,
                })
            }),
            s => {
                let run = |db: &mut Database| {
                    let bound = bind(s, &identity.power(db)?.check(s, db)?)?;
                    execute_with(&bound, db, &limits)
                };
                if s.is_read_only() {
                    connection.read(run)
                } else {
                    connection.write(run)
                }
            }
        }
    }

    /// The history of changes, for a copy that wants to follow. For administrators: a copy
    /// has everything, password hashes included.
    pub fn history(&self) -> Result<Arc<History>> {
        let Some(engine) = self.engine() else {
            return Err(Error::InvalidInput("no database is open".into()));
        };
        self.identity
            .power_among(&engine.users())?
            .need_admin("make copies of the database")?;
        engine.history().cloned().ok_or_else(|| {
            Error::InvalidInput(
                "this server keeps no history for copies to follow: start it with --history DIR"
                    .into(),
            )
        })
    }

    /// Gives a whole copy of the database to `put`, page by page, for a server that will
    /// follow this one.
    pub fn send_copy(&mut self, put: impl FnMut(&mut Page) -> Result<()>) -> Result<()> {
        self.history()?;
        if self.in_transaction() {
            return Err(Error::InvalidInput(
                "not possible while a transaction is open: COMMIT or ROLLBACK first".into(),
            ));
        }
        self.report("sends a copy of the database");
        self.connection()?.send_copy(put)
    }

    /// BACKUP, PROMOTE, SHOW STATUS, SHOW SESSIONS and STOP SESSION. None of them waits behind
    /// the statements of others: they are for finding out what takes so long.
    fn administer(&mut self, statement: &Statement) -> Result<StatementResult> {
        let engine = match &self.open {
            Some(open) => open.engine.clone(),
            None => return self.connection().map(|_| unreachable!()),
        };
        self.identity
            .power_among(&engine.users())?
            .need_admin("manage the server")?;
        let host = self.host.clone();
        let server = || {
            host.as_ref().ok_or_else(|| {
                Error::InvalidInput(
                    "this works on a server only (rustdb serve); to back up a file nobody is \
                     using: rustdb backup FILE TARGET"
                        .into(),
                )
            })
        };
        let message = match statement {
            Statement::ShowSessions => {
                return Ok(StatementResult::Rows {
                    columns: SESSION_COLUMNS.map(String::from).to_vec(),
                    rows: server()?.sessions(),
                })
            }
            Statement::ShowStatus => {
                let facts = engine.facts();
                let kb = |bytes: u64| format!("{} KB", bytes / 1024);
                let asked = facts.cache.hits + facts.cache.misses;
                let mut status = vec![
                    ("version".to_string(), rustdb_common::VERSION.to_string()),
                    ("file".into(), engine.path().display().to_string()),
                    ("file size".into(), kb(facts.file_bytes)),
                    ("log size".into(), kb(facts.log_bytes)),
                    (
                        "pages found in memory".into(),
                        // Without a page read there is no share.
                        match (facts.cache.hits * 100).checked_div(asked) {
                            Some(percent) => format!("{percent} %"),
                            None => "-".into(),
                        },
                    ),
                    ("commits".into(), facts.cache.commits.to_string()),
                    (
                        "role".into(),
                        match facts.kind {
                            FileKind::Copy => "copy (PROMOTE makes it a main database)",
                            _ => "main database",
                        }
                        .into(),
                    ),
                ];
                if let Some(host) = &self.host {
                    status.extend(host.status());
                }
                return Ok(StatementResult::Rows {
                    columns: vec!["name".into(), "value".into()],
                    rows: status
                        .into_iter()
                        .map(|(name, value)| vec![Value::Text(name), Value::Text(value)])
                        .collect(),
                });
            }
            Statement::StopSession { id } => {
                server()?.stop_session(*id)?;
                format!("stopped session {id}")
            }
            Statement::Promote => {
                self.connection()?.promote()?;
                "this database is no copy any more: it can be changed, and has a history of its \
                 own"
                .into()
            }
            Statement::Backup { name } => {
                let host = server()?;
                let result = host.backup(self.connection()?, name.as_deref());
                if let Err(e) = &result {
                    self.report(&format!("backup failed: {e}"));
                }
                result?.to_string()
            }
            _ => return Err(Error::InvalidInput("not for administrators".into())),
        };
        self.report(&message);
        Ok(StatementResult::Done { message })
    }

    /// CREATE, ALTER and DROP USER, GRANT and REVOKE.
    fn manage_users(&mut self, statement: &Statement) -> Result<StatementResult> {
        if self.in_transaction() {
            return Err(Error::InvalidInput(
                "users and rights cannot be changed inside a transaction".into(),
            ));
        }
        let own = matches!(
            (&self.identity, statement),
            (Identity::User { name: me, .. }, Statement::SetPassword { name, .. }) if me == name
        );
        let identity = self.identity.clone();
        let allowed = |db: &Database| {
            let power = identity.power(db)?;
            if own {
                return Ok(());
            }
            power.need_admin("manage users")
        };
        // Hashing takes a while: before it is this session's turn, and only for those
        // who may.
        let hash = match statement {
            Statement::CreateUser { password, .. } | Statement::SetPassword { password, .. } => {
                self.connection()?.read(|db| allowed(db))?;
                password::hash(&password.0)?
            }
            _ => String::new(),
        };
        let remote = self.remote;
        let message = self.connection()?.write(|db| {
            allowed(db)?;
            Ok(match statement {
                Statement::CreateUser { name, admin, .. } => {
                    db.create_user(name, &hash, *admin)?;
                    let admin = if *admin { " (administrator)" } else { "" };
                    format!("created user {name}{admin}")
                }
                Statement::SetPassword { name, .. } => {
                    db.set_password(name, &hash)?;
                    format!("changed the password of {name}")
                }
                Statement::DropUser { name } => {
                    if remote && db.user(name).is_ok() && db.users().count() == 1 {
                        return Err(Error::InvalidInput(format!(
                            "{name} is the last user: without users nobody needs a password. \
                             Use `rustdb sql` on the file itself"
                        )));
                    }
                    db.drop_user(name)?;
                    format!("dropped user {name}")
                }
                Statement::Grant {
                    rights,
                    table,
                    user,
                } => {
                    let rights = rights_of(rights);
                    db.grant(rights, table, user)?;
                    format!("granted {rights} on {table} to {user}")
                }
                Statement::Revoke {
                    rights,
                    table,
                    user,
                } => {
                    let rights = rights_of(rights);
                    db.revoke(rights, table, user)?;
                    format!("revoked {rights} on {table} from {user}")
                }
                _ => return Err(Error::InvalidInput("not about users".into())),
            })
        })?;
        self.report(&message);
        if let (true, Identity::User { password_hash, .. }) = (own, &mut self.identity) {
            *password_hash = hash; // This session goes on.
        }
        Ok(StatementResult::Done { message })
    }

    /// Creates `name.rdb` next to the open database (or in the current folder), and
    /// stays on the open database.
    fn create_database(&mut self, name: &str) -> Result<StatementResult> {
        if self.remote {
            return Err(Error::InvalidInput(
                "CREATE DATABASE is not possible through a server: it makes a file".into(),
            ));
        }
        if self.in_transaction() {
            return Err(Error::InvalidInput(
                "CREATE DATABASE makes another file and cannot run inside a transaction".into(),
            ));
        }
        let folder = match self.path() {
            Some(path) => path.parent().map(Path::to_path_buf).unwrap_or_default(),
            None => PathBuf::new(),
        };
        let file = folder.join(format!("{name}.rdb"));
        // Fails if the file exists. Closed at once: the session does not switch.
        Database::create(&file)?.close()?;
        Ok(StatementResult::Done {
            message: format!("created database {name} ({})", file.display()),
        })
    }
}

fn literal(value: &Value) -> Result<Literal> {
    Ok(match value {
        Value::Null => Literal::Null,
        Value::Integer(i) => Literal::Integer(*i),
        Value::Text(t) => Literal::Text(t.clone()),
        Value::Boolean(b) => Literal::Boolean(*b),
        Value::Real(r) => Literal::Real(Real::new(*r).ok_or_else(|| {
            Error::InvalidInput(format!("{r} is not a REAL: it must be a finite number"))
        })?),
        // Their texts turn into what they were wherever JSON or a VECTOR is needed.
        Value::Json(t) => Literal::Text(t.clone()),
        Value::Vector(v) => Literal::Text(vector_text(v)),
    })
}

/// SHOW VIEWS, TRIGGERS and FUNCTIONS. A user sees the views they have a right on, but not
/// how these are made; the triggers are for administrators.
fn show_definitions(db: &Database, power: Power, what: Defined) -> Result<StatementResult> {
    if what == Defined::Trigger {
        power.need_admin("list the triggers")?;
    }
    let table = |id| db.tables().into_iter().find(|t| t.id == id);
    let mut rows = Vec::new();
    for d in db.definitions().of_kind(kind_of(what)) {
        let is_view = what == Defined::View;
        if is_view && !power.sees_id(db, d.id) {
            continue;
        }
        let mut row = vec![Value::from(d.name.as_str())];
        if what == Defined::Trigger {
            row.push(table(d.table).map_or(Value::Null, |t| t.name.as_str().into()));
        }
        row.push(match is_view && power != Power::Everything {
            true => Value::Null,
            false => d.sql.as_str().into(),
        });
        rows.push(row);
    }
    let name = kind_of(what).as_str();
    let columns = match what {
        Defined::Trigger => vec![name, "table", "definition"],
        _ => vec![name, "definition"],
    };
    Ok(StatementResult::Rows {
        columns: columns.into_iter().map(String::from).collect(),
        rows,
    })
}

fn visible_tables(db: &Database, power: Power) -> Vec<String> {
    let tables = db.tables().into_iter().filter(|t| power.sees(db, t));
    let mut names: Vec<String> = tables.map(|t| t.name.clone()).collect();
    names.sort_unstable();
    names
}

/// The same error for a hidden table and for none.
fn visible_table(db: &Database, power: Power, name: &str) -> Result<TableSchema> {
    let table = db.table(name).ok().filter(|t| power.sees(db, t));
    table
        .cloned()
        .ok_or_else(|| Error::InvalidInput(format!("no table named {name}")))
}

fn rights_of(rights: &[Right]) -> Rights {
    rights.iter().fold(Rights::NONE, |all, right| {
        all.and(match right {
            Right::Select => Rights::SELECT,
            Right::Insert => Rights::INSERT,
            Right::Update => Rights::UPDATE,
            Right::Delete => Rights::DELETE,
            Right::All => Rights::ALL,
        })
    })
}
