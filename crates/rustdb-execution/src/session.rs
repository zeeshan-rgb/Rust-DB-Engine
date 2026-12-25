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

use rustdb_catalog::{Database, Rights, TablesReport, Value};
use rustdb_common::{Error, Result, StopSignal};
use rustdb_sql::ast::Right;
use rustdb_sql::Statement;
use rustdb_transaction::{Connection, Engine};

use crate::access::{Identity, Power};
use crate::binder::bind;
use crate::executor::{execute_with, Limits, StatementResult};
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

    /// The names of the tables, one per line (the shell's `.tables`).
    pub fn describe_tables(&mut self) -> Result<String> {
        self.read_with_power(|db, power| {
            let mut names: Vec<&str> = db
                .tables()
                .into_iter()
                .filter(|t| power.sees(db, t))
                .map(|t| t.name.as_str())
                .collect();
            names.sort_unstable();
            if names.is_empty() {
                return Ok("no tables\n".into());
            }
            Ok(names.iter().map(|name| format!("{name}\n")).collect())
        })
    }

    /// The CREATE statements of `table`, or of every table if it is empty (the shell's
    /// `.schema`).
    pub fn describe_schema(&mut self, table: &str) -> Result<String> {
        let no_table = || Error::InvalidInput(format!("no table named {table}"));
        self.read_with_power(|db, power| {
            let mut schemas: Vec<_> = if table.is_empty() {
                db.tables()
                    .into_iter()
                    .filter(|t| power.sees(db, t))
                    .cloned()
                    .collect()
            } else {
                // The same error for a hidden table and for none.
                let table = db.table(table).ok().filter(|t| power.sees(db, t));
                vec![table.cloned().ok_or_else(no_table)?]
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
        let mut results = Vec::new();
        self.execute_each(sql, |result| {
            results.push(result);
            true
        });
        results
    }

    /// [`Session::execute`], handing each result over as soon as its statement is done,
    /// before the next one starts. `give` returns false to run no more statements.
    pub fn execute_each(
        &mut self,
        sql: &str,
        mut give: impl FnMut(Result<StatementResult>) -> bool,
    ) {
        let statements = match rustdb_sql::parse(sql) {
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
            Statement::ShowGrants => self.read_with_power(|db, power| {
                let mut tables = db.tables();
                tables.sort_unstable_by(|a, b| a.name.cmp(&b.name));
                let mut rows = Vec::new();
                for user in db.users() {
                    if power != Power::Everything && power != Power::Granted(user.id) {
                        continue;
                    }
                    for table in &tables {
                        let rights = db.rights(user.id, table.id);
                        if !rights.is_none() {
                            rows.push(vec![
                                Value::from(user.name.as_str()),
                                Value::from(table.name.as_str()),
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
