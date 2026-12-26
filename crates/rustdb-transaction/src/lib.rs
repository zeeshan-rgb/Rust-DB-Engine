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
//! - **Turns**: one [`Connection::read`] or [`Connection::write`] call (one statement)
//!   runs at a time (decision D3), so each sees one committed state from start to end,
//!   and the storage code stays single-threaded. Turns are given in the order they were
//!   asked for (Phase 9 design note §6), so no session is passed over, however busy the
//!   others are.
//! - **The writer token**: held by at most one connection, from [`Connection::begin`]
//!   to [`Connection::commit`] or [`Connection::rollback`] (decision D2), or for one
//!   `write` call outside a transaction. Others wait for it, first come first served,
//!   up to their busy timeout (decision D5), then get [`Error::Busy`]. Waiting for
//!   it takes no turn, so the writer keeps working.
//! - **Stopping**: a connection's statements, running or waiting, end with
//!   [`Error::Stopped`] when its [`StopSignal`] is set or its time limit is over. COMMIT
//!   and ROLLBACK are never stopped.
//! - **Reading** without the token uses the database's committed view: no staged page
//!   and no uncommitted catalog change is ever seen (no dirty reads).
//! - A connection dropped with its transaction open rolls it back.
//!
//! Only the standard library is used.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use rustdb_catalog::{copy_database, send_copy, BackupReport, Database, Facts, Pause, Users};
use rustdb_common::{Error, Result, StopSignal, Watch};
use rustdb_storage::{Commit, History, HistoryOptions, OsFs, Page};

/// How long a connection waits for the writer token by default (decision D5).
pub const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a statement that only reads keeps its turn while others wait (Phase 14
/// design note §3).
pub const DEFAULT_TURN_LENGTH: Duration = Duration::from_millis(10);

/// How often a waiting statement looks at its stop signal.
const STOP_CHECK: Duration = Duration::from_millis(50);

/// One open database, shared by every [`Connection`] made from it. Cloning gives
/// another handle to the same database.
#[derive(Clone)]
pub struct Engine {
    shared: Arc<Shared>,
}

struct Shared {
    path: PathBuf,
    queues: Mutex<Queues>,
    /// `None` while a statement has its turn, which takes the database out.
    db: Mutex<Option<Database>>,
    /// The users as of the last commit, for those who must not wait for a turn.
    users: Mutex<Arc<Users>>,
    /// As the last statement left them, for the same reason.
    facts: Mutex<Facts>,
    /// Where the commits are kept, if they are (Phase 14).
    history: Option<Arc<History>>,
}

/// Who may do what, and who waits for it.
#[derive(Default)]
struct Queues {
    next_id: u64,
    /// The turn to run a statement.
    turn: Queue,
    /// The writer token, held by a connection.
    writer: Queue,
    /// A statement panicked, so the database may be half changed in memory.
    stopped: bool,
}

/// Something one can have at a time, handed from each holder to the one who has waited
/// longest. If it is free, nobody waits.
#[derive(Default)]
struct Queue {
    holder: Option<u64>,
    waiting: VecDeque<(u64, Thread)>,
}

impl Queue {
    /// Gives it to `id` if it is free; otherwise puts `id` (this thread) in line.
    fn ask(&mut self, id: u64) -> bool {
        if self.holder.is_none() {
            self.holder = Some(id);
            return true;
        }
        self.waiting.push_back((id, thread::current()));
        false
    }

    /// Hands it to the next in line.
    fn release(&mut self) {
        let next = self.waiting.pop_front();
        self.holder = next.as_ref().map(|(id, _)| *id);
        if let Some((_, thread)) = next {
            thread.unpark();
        }
    }
}

impl Engine {
    /// Opens an existing database file (recovering it from its log if needed).
    pub fn open(path: impl AsRef<Path>) -> Result<Engine> {
        Ok(Engine::new(Database::open(&path)?, path.as_ref()))
    }

    /// [`Engine::open`], keeping a history of all commits from now on.
    pub fn open_with_history(path: impl AsRef<Path>, options: HistoryOptions) -> Result<Engine> {
        let db = Database::open_with_history(&OsFs, path.as_ref(), options)?;
        Ok(Engine::new(db, path.as_ref()))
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
                queues: Mutex::default(),
                users: Mutex::new(Arc::clone(db.users_shared())),
                facts: Mutex::new(db.facts()),
                history: db.history().cloned(),
                db: Mutex::new(Some(db)),
            }),
        }
    }

    /// The database file.
    pub fn path(&self) -> &Path {
        &self.shared.path
    }

    /// The history of changes, if one is kept.
    pub fn history(&self) -> Option<&Arc<History>> {
        self.shared.history.as_ref()
    }

    /// Sizes and counters, as the last statement left them. Does not wait for a turn.
    pub fn facts(&self) -> Facts {
        *self.shared.facts()
    }

    /// A new session on this database, with the default busy timeout.
    pub fn connect(&self) -> Connection {
        Connection {
            shared: Arc::clone(&self.shared),
            id: self.shared.queues().new_id(),
            busy_timeout: DEFAULT_BUSY_TIMEOUT,
            stop: None,
            time_limit: None,
            turn_length: DEFAULT_TURN_LENGTH,
            in_transaction: false,
        }
    }

    /// The users and rights as of the last commit. Does not wait, however long another
    /// session's statement runs.
    pub fn users(&self) -> Arc<Users> {
        Arc::clone(&self.shared.users())
    }

    /// Whether a statement panicked. Every call fails from then on; opening the file
    /// again recovers the last commit.
    pub fn is_stopped(&self) -> bool {
        self.shared.queues().stopped
    }

    /// Closes the database, writing everything to its file, if this is the last
    /// handle and no connection is left; otherwise only gives up this handle and the
    /// database stays open for the others.
    pub fn close(self) -> Result<()> {
        let Ok(shared) = Arc::try_unwrap(self.shared) else {
            return Ok(());
        };
        match shared.db.into_inner().map_err(|_| stopped_error())? {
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
    stop: Option<StopSignal>,
    time_limit: Option<Duration>,
    turn_length: Duration,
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

    /// The signal that stops this connection's calls from now on.
    pub fn set_stop_signal(&mut self, signal: StopSignal) {
        self.stop = Some(signal);
    }

    /// The longest one call may run, once it has its turn; `None` for no limit.
    pub fn set_time_limit(&mut self, limit: Option<Duration>) {
        self.time_limit = limit;
    }

    /// How long [`Connection::read`] outside a transaction goes on while others wait,
    /// before it lets them go first.
    pub fn set_turn_length(&mut self, length: Duration) {
        self.turn_length = length;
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
        let token = self.token()?;
        self.shared.turn(self.stop.as_ref())?.database()?.begin()?;
        // Kept until the transaction ends.
        std::mem::forget(token);
        self.in_transaction = true;
        Ok(())
    }

    /// Commits the open transaction and gives the writer token back. If the commit
    /// fails, the transaction is gone (as in Phase 6) and the token is given back too.
    pub fn commit(&mut self) -> Result<()> {
        self.end(Database::commit)
    }

    /// Drops the open transaction's changes and gives the writer token back.
    pub fn rollback(&mut self) -> Result<()> {
        self.end(|db| {
            db.rollback();
            Ok(())
        })
    }

    fn end(&mut self, f: impl FnOnce(&mut Database) -> Result<()>) -> Result<()> {
        if !self.in_transaction {
            return Err(Error::InvalidInput("no transaction is open".into()));
        }
        self.in_transaction = false;
        let _token = Token(&self.shared);
        // Never stopped half way: no signal, no time limit.
        let mut turn = self.shared.turn(None)?;
        turn.database().and_then(f)
    }

    /// Runs `f`, which only reads. Inside this connection's transaction it sees that
    /// transaction's changes; otherwise it sees the last commit, without waiting for
    /// a writer, and any change it tries is refused. If that takes long, others go on in
    /// between; `f` keeps seeing the commit it began with.
    pub fn read<R>(&mut self, f: impl FnOnce(&mut Database) -> Result<R>) -> Result<R> {
        if self.in_transaction {
            return self.run(f);
        }
        self.run(|db| {
            db.set_pause(Some(Box::new(Pauser {
                shared: Arc::clone(&self.shared),
                stop: self.stop.clone(),
                since: Instant::now(),
                length: self.turn_length,
            })));
            let result = db.read_committed(f);
            db.set_pause(None);
            result
        })
    }

    /// Runs `f`, which may change the database, as one statement: inside this
    /// connection's transaction (a failure undoes only `f`'s changes), or as a
    /// transaction of its own after waiting for the writer token.
    pub fn write<R>(&mut self, f: impl FnOnce(&mut Database) -> Result<R>) -> Result<R> {
        let _token = if self.in_transaction {
            None
        } else {
            Some(self.token()?)
        };
        self.run(|db| db.atomic(f))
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
        let _token = self.token()?;
        self.run(f)
    }

    /// Copies the database, as one commit leaves it, to the new file `target`, while the
    /// others go on (Phase 11). No time limit holds. Refused inside this connection's
    /// transaction, whose changes the copy would not have.
    pub fn backup(&mut self, target: &Path) -> Result<BackupReport> {
        if self.in_transaction {
            return Err(Error::InvalidInput(
                "a backup is not possible while a transaction is open: COMMIT or ROLLBACK \
                 first"
                    .into(),
            ));
        }
        let stop = self.stop.clone().unwrap_or_default();
        copy_database(&OsFs, target, &stop, |f| {
            let mut turn = self.shared.turn(Some(&stop))?;
            f(turn.database()?)
        })
    }

    /// Gives a copy of the database, as one commit leaves it, to `put`, page by page, while
    /// the others go on. See [`send_copy`].
    pub fn send_copy(&mut self, put: impl FnMut(&mut Page) -> Result<()>) -> Result<()> {
        let stop = self.stop.clone().unwrap_or_default();
        send_copy(&stop, put, |f| {
            let mut turn = self.shared.turn(Some(&stop))?;
            f(turn.database()?)
        })?;
        Ok(())
    }

    /// Repeats commits of the server this database is a copy of, each in a turn of its
    /// own, and forces them to disk. Returns the last one that is there.
    pub fn apply(&mut self, commits: &[Commit]) -> Result<u64> {
        let _token = self.token()?;
        for commit in commits {
            self.shared.turn(None)?.database()?.apply(commit)?;
        }
        let mut turn = self.shared.turn(None)?;
        let db = turn.database()?;
        db.sync()?;
        Ok(db.facts().last_lsn)
    }

    /// Makes a copy a database of its own (`PROMOTE`).
    pub fn promote(&mut self) -> Result<()> {
        self.exclusive(Database::promote)
    }

    /// Waits for this connection's turn, then runs `f`, which stops when the signal is
    /// set or the time is up.
    fn run<R>(&self, f: impl FnOnce(&mut Database) -> Result<R>) -> Result<R> {
        let mut turn = self.shared.turn(self.stop.as_ref())?;
        let db = turn.database()?;
        db.set_watch(Watch::new(self.stop.clone(), self.time_limit));
        let result = f(db);
        db.set_watch(Watch::default());
        result
    }

    /// Waits for the writer token, up to the busy timeout.
    fn token(&self) -> Result<Token<'_>> {
        // A timeout too long to add to the clock means: wait as long as it takes.
        let deadline = Instant::now().checked_add(self.busy_timeout);
        let queue: Which = |queues| &mut queues.writer;
        let stop = self.stop.as_ref();
        if !self.shared.wait(queue, self.id, deadline, stop)? {
            return Err(Error::Busy(format!(
                "another session has an open transaction (waited {} ms)",
                self.busy_timeout.as_millis()
            )));
        }
        Ok(Token(&self.shared))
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

/// The writer token, given back when dropped.
struct Token<'a>(&'a Shared);

impl Drop for Token<'_> {
    fn drop(&mut self) {
        self.0.queues().writer.release();
    }
}

/// A turn to use the database, given to the next in line when dropped.
struct Turn<'a> {
    shared: &'a Shared,
    /// Always there until the drop, unless the engine is closed.
    db: Option<Database>,
    /// The thread was panicking already when it got the turn (a connection dropped
    /// while unwinding rolls back): not this turn's doing.
    was_panicking: bool,
}

impl Turn<'_> {
    fn database(&mut self) -> Result<&mut Database> {
        self.db
            .as_mut()
            .ok_or_else(|| Error::InvalidInput("the database is closed".into()))
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        if self.db.as_ref().is_some_and(Database::is_lost) {
            return; // Given up in a pause, and the turn with it.
        }
        let panicked = thread::panicking() && !self.was_panicking;
        match self.db.take() {
            // Half changed, perhaps: nobody gets it any more.
            Some(db) if panicked => drop(db),
            Some(db) => self.shared.put_back(db),
            None => {}
        }
        let mut queues = self.shared.queues();
        if panicked {
            queues.stopped = true;
            let Queues { turn, writer, .. } = &*queues;
            for (_, thread) in turn.waiting.iter().chain(&writer.waiting) {
                thread.unpark();
            }
        }
        queues.turn.release();
    }
}

/// Ends the turn of a statement that only reads and asks for a new one, so that those
/// in line go first.
struct Pauser {
    shared: Arc<Shared>,
    stop: Option<StopSignal>,
    /// When the turn began, or somebody was last looked for in the line.
    since: Instant,
    length: Duration,
}

impl Pause for Pauser {
    fn due(&mut self) -> bool {
        if self.since.elapsed() < self.length {
            return false;
        }
        self.since = Instant::now();
        !self.shared.queues().turn.waiting.is_empty()
    }

    fn pause(&mut self, db: Database) -> Result<Database> {
        self.shared.put_back(db);
        self.shared.queues().turn.release();
        let mut turn = self.shared.turn(self.stop.as_ref())?;
        self.since = Instant::now();
        let db = turn.db.take().ok_or_else(stopped_error)?;
        // The turn goes on with the statement.
        std::mem::forget(turn);
        Ok(db)
    }
}

/// Picks one of the queues.
type Which = fn(&mut Queues) -> &mut Queue;

impl Queues {
    fn new_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }
}

impl Shared {
    /// Puts the database back for the next in line, and notes what is known without it.
    fn put_back(&self, db: Database) {
        *self.facts() = db.facts();
        // Everything that is changed is changed in a turn.
        if !db.in_transaction() {
            let mut users = self.users();
            if !Arc::ptr_eq(&users, db.users_shared()) {
                *users = Arc::clone(db.users_shared());
            }
        }
        *self.db.lock().unwrap_or_else(|e| e.into_inner()) = Some(db);
    }

    fn facts(&self) -> MutexGuard<'_, Facts> {
        self.facts.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn users(&self) -> MutexGuard<'_, Arc<Users>> {
        self.users.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn queues(&self) -> MutexGuard<'_, Queues> {
        // Nothing panics while it is locked.
        self.queues.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits until it is this thread's turn to use the database.
    fn turn(&self, stop: Option<&StopSignal>) -> Result<Turn<'_>> {
        let id = self.queues().new_id();
        self.wait(|queues| &mut queues.turn, id, None, stop)?;
        let mut queues = self.queues();
        if queues.stopped {
            queues.turn.release();
            return Err(stopped_error());
        }
        drop(queues);
        let mut turn = Turn {
            shared: self,
            db: None,
            was_panicking: thread::panicking(),
        };
        turn.db = self.db.lock().map_err(|_| stopped_error())?.take();
        Ok(turn)
    }

    /// Waits in line until `id` holds what `which` picks. Returns false if the deadline
    /// passed first.
    fn wait(
        &self,
        which: Which,
        id: u64,
        deadline: Option<Instant>,
        stop: Option<&StopSignal>,
    ) -> Result<bool> {
        let mut queues = self.queues();
        if queues.stopped {
            return Err(stopped_error());
        }
        if let Some(stop) = stop {
            stop.check()?;
        }
        if which(&mut queues).ask(id) {
            return Ok(true);
        }
        loop {
            let now = Instant::now();
            let left = deadline.map(|d| d.saturating_duration_since(now));
            let given_up = if queues.stopped {
                Err(stopped_error())
            } else if let Some(Err(e)) = stop.map(StopSignal::check) {
                Err(e)
            } else {
                Ok(left.is_some_and(|l| l.is_zero()))
            };
            if !matches!(given_up, Ok(false)) {
                let queue = which(&mut queues);
                queue.waiting.retain(|(waiting, _)| *waiting != id);
                return given_up.map(|_| false);
            }
            drop(queues);
            match (left, stop) {
                (None, None) => thread::park(),
                (Some(left), None) => thread::park_timeout(left),
                (left, Some(_)) => {
                    thread::park_timeout(left.map_or(STOP_CHECK, |l| l.min(STOP_CHECK)))
                }
            }
            queues = self.queues();
            if which(&mut queues).holder == Some(id) {
                return Ok(true);
            }
        }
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
