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

use std::path::{Path, PathBuf};
use std::time::Duration;

use rustdb_catalog::{Database, TablesReport};
use rustdb_common::{Error, Result, StopSignal};
use rustdb_sql::Statement;
use rustdb_transaction::{Connection, Engine};

use crate::binder::bind;
use crate::executor::{execute_with, StatementResult};
use crate::planner::Optimizer;

/// The open database, and the place SQL statements run.
#[derive(Default)]
pub struct Session {
    open: Option<Open>,
    optimizer: Optimizer,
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
            optimizer: Optimizer::Auto,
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

    /// How this session's statements are planned from now on. Only for tests and
    /// benchmarks: the default is the one to use.
    pub fn set_optimizer(&mut self, optimizer: Optimizer) {
        self.optimizer = optimizer;
    }

    /// Runs `f` on the database as this session sees it, for things that are not SQL
    /// (the shell's `.tables`). `f` must only read.
    pub fn read_database<R>(&mut self, f: impl FnOnce(&mut Database) -> Result<R>) -> Result<R> {
        self.connection()?.read(f)
    }

    /// Checks every table and index (`Database::check_tables`). Waits to be the only
    /// user of the database; refused inside a transaction.
    pub fn check_tables(&mut self) -> Result<TablesReport> {
        self.connection()?.exclusive(|db| db.check_tables())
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

    fn run(&mut self, statement: &Statement) -> Result<StatementResult> {
        if let Statement::CreateDatabase { name } = statement {
            return self.create_database(name);
        }
        let optimizer = self.optimizer.clone();
        let connection = self.connection()?;
        let done = |message: &str| {
            Ok(StatementResult::Done {
                message: message.into(),
            })
        };
        match statement {
            Statement::Begin => {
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
            s if s.is_read_only() => {
                connection.read(|db| execute_with(&bind(s, db)?, db, &optimizer))
            }
            s => connection.write(|db| execute_with(&bind(s, db)?, db, &optimizer)),
        }
    }

    /// Creates `name.rdb` next to the open database (or in the current folder), and
    /// stays on the open database.
    fn create_database(&mut self, name: &str) -> Result<StatementResult> {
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
