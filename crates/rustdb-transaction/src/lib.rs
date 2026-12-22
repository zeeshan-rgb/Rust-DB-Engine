//! RustDB transactions between sessions (Phase 7): one open database shared by many
//! sessions, with one writer at a time.
//!
//! Design: docs/phase7/TRANSACTIONS_DESIGN.md §3 and §8.
//!
//! ```text
//! let engine = Engine::open("bank.rdb")?;   // one per database file
//! let mut a = engine.connect();             // one per session (user, thread)
//! let mut b = engine.connect();
//! a.begin()?;                               // A becomes the writer
//! a.write(|db| db.insert("t", row))?;       // inside A's transaction
//! b.read(|db| ...)?;                        // B sees the last commit, never A's work
//! b.write(|db| ...);                        // waits for A, then `Busy` after the timeout
//! a.commit()?;                              // B's next statement sees A's changes
//! ```
//!
//! - **The engine lock**: one [`Connection::read`] or [`Connection::write`] call (one
//!   statement) runs at a time (decision D3), so each sees one committed state from
//!   start to end, and the storage code stays single-threaded.
//! - **The writer token**: held by at most one connection, from [`Connection::begin`]
//!   to [`Connection::commit`] or [`Connection::rollback`] (decision D2), or for one
//!   `write` call outside a transaction. Others wait for it, first come first served,
//!   up to their busy timeout (decision D5), then get [`Error::Busy`]. Waiting happens
//!   outside the engine lock, so the writer keeps working.
//! - **Reading** without the token uses the database's committed view: no staged page
//!   and no uncommitted catalog change is ever seen (no dirty reads).
//! - A connection dropped with its transaction open rolls it back.
//!
//! Only the standard library is used.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rustdb_catalog::Database;
use rustdb_common::{Error, Result};

/// How long a connection waits for the writer token by default (decision D5).
pub const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// One open database, shared by every [`Connection`] made from it. Cloning gives
/// another handle to the same database.
#[derive(Clone)]
pub struct Engine {
    shared: Arc<Shared>,
}

struct Shared {
    path: PathBuf,
    state: Mutex<State>,
    /// Signalled whenever the writer token is given back or a waiter leaves.
    token_free: Condvar,
}

struct State {
    /// `None` after [`Engine::close`].
    db: Option<Database>,
    /// The connection holding the writer token.
    writer: Option<u64>,
    /// Connections waiting for the token, in the order they asked.
    queue: VecDeque<u64>,
    next_id: u64,
}

impl Engine {
    /// Opens an existing database file (recovering it from its log if needed).
    pub fn open(path: impl AsRef<Path>) -> Result<Engine> {
        Ok(Engine::new(Database::open(&path)?, path.as_ref()))
    }

    /// Creates a new database file. Fails if it exists.
    pub fn create(path: impl AsRef<Path>) -> Result<Engine> {
        Ok(Engine::new(Database::create(&path)?, path.as_ref()))
    }

    /// Shares an already open database. `path` is only reported back by
    /// [`Engine::path`].
    pub fn new(db: Database, path: &Path) -> Engine {
        Engine {
            shared: Arc::new(Shared {
                path: path.to_path_buf(),
                state: Mutex::new(State {
                    db: Some(db),
                    writer: None,
                    queue: VecDeque::new(),
                    next_id: 1,
                }),
                token_free: Condvar::new(),
            }),
        }
    }

    /// The database file.
    pub fn path(&self) -> &Path {
        &self.shared.path
    }

    /// A new session on this database, with the default busy timeout.
    pub fn connect(&self) -> Connection {
        let id = match self.shared.lock() {
            Ok(mut state) => {
                let id = state.next_id;
                state.next_id += 1;
                id
            }
            // A poisoned engine refuses every call of the connection anyway.
            Err(_) => 0,
        };
        Connection {
            shared: Arc::clone(&self.shared),
            id,
            busy_timeout: DEFAULT_BUSY_TIMEOUT,
            in_transaction: false,
        }
    }

    /// Closes the database, writing everything to its file, if this is the last
    /// handle and no connection is left; otherwise only gives up this handle and the
    /// database stays open for the others.
    pub fn close(self) -> Result<()> {
        let Ok(shared) = Arc::try_unwrap(self.shared) else {
            return Ok(());
        };
        let state = shared.state.into_inner().map_err(|_| stopped_error())?;
        match state.db {
            Some(db) => db.close(),
            None => Ok(()),
        }
    }
}

/// One session's handle on an [`Engine`]: its own transaction state and busy timeout.
/// It can be moved to another thread.
pub struct Connection {
    shared: Arc<Shared>,
    id: u64,
    busy_timeout: Duration,
    /// A transaction opened with [`Connection::begin`] is open (this connection then
    /// holds the writer token).
    in_transaction: bool,
}

impl Connection {
    /// How long to wait for the writer token; zero means do not wait.
    pub fn set_busy_timeout(&mut self, timeout: Duration) {
        self.busy_timeout = timeout;
    }

    pub fn busy_timeout(&self) -> Duration {
        self.busy_timeout
    }

    /// Whether this connection has a transaction open (`BEGIN` without `COMMIT`).
    pub fn in_transaction(&self) -> bool {
        self.in_transaction
    }

    /// The database file.
    pub fn path(&self) -> &Path {
        &self.shared.path
    }

    /// Opens a transaction: waits for the writer token (up to the busy timeout), then
    /// keeps it until [`Connection::commit`] or [`Connection::rollback`].
    pub fn begin(&mut self) -> Result<()> {
        if self.in_transaction {
            return Err(Error::InvalidInput(
                "a transaction is already open: COMMIT or ROLLBACK it first".into(),
            ));
        }
        let mut state = self.shared.acquire(self.id, self.busy_timeout)?;
        match state.database().and_then(Database::begin) {
            Ok(()) => {
                self.in_transaction = true;
                Ok(())
            }
            Err(e) => {
                self.shared.release(&mut state);
                Err(e)
            }
        }
    }

    /// Commits the open transaction and gives the writer token back. If the commit
    /// fails, the transaction is gone (as in Phase 6) and the token is given back too.
    pub fn commit(&mut self) -> Result<()> {
        if !self.in_transaction {
            return Err(Error::InvalidInput("no transaction is open".into()));
        }
        let mut state = self.shared.lock()?;
        self.in_transaction = false;
        let result = state.database().and_then(Database::commit);
        self.shared.release(&mut state);
        result
    }

    /// Drops the open transaction's changes and gives the writer token back.
    pub fn rollback(&mut self) -> Result<()> {
        if !self.in_transaction {
            return Err(Error::InvalidInput("no transaction is open".into()));
        }
        let mut state = self.shared.lock()?;
        self.in_transaction = false;
        if let Ok(db) = state.database() {
            db.rollback();
        }
        self.shared.release(&mut state);
        Ok(())
    }

    /// Runs `f`, which only reads. Inside this connection's transaction it sees that
    /// transaction's changes; otherwise it sees the last commit, without waiting for
    /// a writer, and any change it tries is refused.
    pub fn read<R>(&mut self, f: impl FnOnce(&mut Database) -> Result<R>) -> Result<R> {
        let mut state = self.shared.lock()?;
        let db = state.database()?;
        if self.in_transaction {
            f(db)
        } else {
            db.read_committed(f)
        }
    }

    /// Runs `f`, which may change the database, as one statement: inside this
    /// connection's transaction (a failure undoes only `f`'s changes), or as a
    /// transaction of its own after waiting for the writer token.
    pub fn write<R>(&mut self, f: impl FnOnce(&mut Database) -> Result<R>) -> Result<R> {
        if self.in_transaction {
            let mut state = self.shared.lock()?;
            return state.database()?.atomic(f);
        }
        let mut state = self.shared.acquire(self.id, self.busy_timeout)?;
        let result = state.database().and_then(|db| db.atomic(f));
        self.shared.release(&mut state);
        result
    }

    /// Runs `f` with the whole database to itself: holds the writer token with no
    /// transaction open, so `f` may checkpoint (`check_tables`, `verify`). Refused
    /// inside this connection's transaction.
    pub fn exclusive<R>(&mut self, f: impl FnOnce(&mut Database) -> Result<R>) -> Result<R> {
        if self.in_transaction {
            return Err(Error::InvalidInput(
                "not possible while a transaction is open: COMMIT or ROLLBACK first".into(),
            ));
        }
        let mut state = self.shared.acquire(self.id, self.busy_timeout)?;
        let result = state.database().and_then(f);
        self.shared.release(&mut state);
        result
    }
}

impl Drop for Connection {
    /// A transaction left open is rolled back and the writer token given back.
    fn drop(&mut self) {
        if self.in_transaction {
            let _ = self.rollback();
        }
    }
}

impl Shared {
    /// Waits for the writer token, first come first served, up to the busy timeout.
    /// Returns with the engine lock held.
    fn acquire(&self, id: u64, timeout: Duration) -> Result<MutexGuard<'_, State>> {
        // A timeout too long to add to the clock means: wait as long as it takes.
        let deadline = Instant::now().checked_add(timeout);
        let mut state = self.lock()?;
        state.database()?;
        state.queue.push_back(id);
        loop {
            if state.writer.is_none() && state.queue.front() == Some(&id) {
                state.queue.pop_front();
                state.writer = Some(id);
                return Ok(state);
            }
            let now = Instant::now();
            if deadline.is_some_and(|d| now >= d) {
                state.queue.retain(|&waiting| waiting != id);
                // The next waiter may now be first in line.
                self.token_free.notify_all();
                return Err(Error::Busy(format!(
                    "another session has an open transaction (waited {} ms)",
                    timeout.as_millis()
                )));
            }
            state = match deadline {
                Some(d) => {
                    self.token_free
                        .wait_timeout(state, d - now)
                        .map_err(|_| stopped_error())?
                        .0
                }
                None => self.token_free.wait(state).map_err(|_| stopped_error())?,
            };
        }
    }
    fn lock(&self) -> Result<MutexGuard<'_, State>> {
        self.state.lock().map_err(|_| stopped_error())
    }

    fn release(&self, state: &mut State) {
        state.writer = None;
        self.token_free.notify_all();
    }
}

impl State {
    fn database(&mut self) -> Result<&mut Database> {
        self.db
            .as_mut()
            .ok_or_else(|| Error::InvalidInput("the database is closed".into()))
    }
}

/// A thread panicked while it held the engine lock, part way through a statement.
fn stopped_error() -> Error {
    Error::Io(std::io::Error::other(
        "the database stopped after an internal error in another session; open it again",
    ))
}

#[cfg(test)]
mod tests;
