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

use std::path::{Path, PathBuf};

use rustdb_catalog::Database;
use rustdb_common::{Error, Result};

use crate::binder::bind;
use crate::executor::{execute, StatementResult};

/// The open database, and the place SQL statements run.
#[derive(Default)]
pub struct Session {
    open: Option<(PathBuf, Database)>,
}

impl Session {
    /// A session with no database open.
    pub fn new() -> Session {
        Session::default()
    }

    /// Opens the database file at `path`, creating it if it does not exist. Closes the
    /// database open before, first (so opening the same file again works). If opening
    /// fails, no database is open afterwards.
    pub fn open(&mut self, path: impl AsRef<Path>) -> Result<()> {
        self.close()?;
        let path = path.as_ref();
        let db = if path.exists() {
            Database::open(path)?
        } else {
            Database::create(path)?
        };
        self.open = Some((path.to_path_buf(), db));
        Ok(())
    }

    /// Closes the open database, writing everything to its file. Does nothing if none
    /// is open.
    pub fn close(&mut self) -> Result<()> {
        match self.open.take() {
            Some((_, db)) => db.close(),
            None => Ok(()),
        }
    }

    /// The file of the open database.
    pub fn path(&self) -> Option<&Path> {
        self.open.as_ref().map(|(path, _)| path.as_path())
    }

    /// Whether a transaction opened with `BEGIN` is open.
    pub fn in_transaction(&self) -> bool {
        self.open
            .as_ref()
            .is_some_and(|(_, db)| db.in_transaction())
    }

    /// The open database, for things that are not SQL (the shell's `.tables`).
    pub fn database(&mut self) -> Option<&mut Database> {
        self.open.as_mut().map(|(_, db)| db)
    }

    /// Runs every statement in `sql`, in order. Returns one result per statement run;
    /// if one fails, its error is the last element and the statements after it did
    /// not run. A syntax error anywhere in `sql` runs nothing.
    pub fn execute(&mut self, sql: &str) -> Vec<Result<StatementResult>> {
        let statements = match rustdb_sql::parse(sql) {
            Ok(statements) => statements,
            Err(e) => return vec![Err(e)],
        };
        let mut results = Vec::with_capacity(statements.len());
        for statement in &statements {
            let result = self.run(statement);
            let failed = result.is_err();
            results.push(result);
            if failed {
                break;
            }
        }
        results
    }

    fn run(&mut self, statement: &rustdb_sql::Statement) -> Result<StatementResult> {
        if let rustdb_sql::Statement::CreateDatabase { name } = statement {
            return self.create_database(name);
        }
        let Some((_, db)) = self.open.as_mut() else {
            return Err(Error::InvalidInput(
                "no database is open: open one first (.open FILE in the shell)".into(),
            ));
        };
        let bound = bind(statement, db)?;
        execute(&bound, db)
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
