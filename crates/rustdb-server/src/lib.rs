//! The RustDB server (Phase 9): one open database, used by any number of clients.
//! Design: docs/phase9/SERVER_DESIGN.md.
//!
//! ```text
//! let server = Server::start(Engine::open("company.rdb")?, Config::default())?;
//! println!("listening on {}", server.address());
//! ...
//! server.stop()?;     // ends every connection and closes the file
//! ```
//!
//! Each connection is one session with two threads: one reads what the client sends
//! (so that it notices a cancel, or a client that is gone, while a statement runs), the
//! other runs the statements and answers. Statements of different connections take
//! turns in the engine.

mod backups;
mod connection;
mod connector;
mod copies;

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustdb_catalog::{BackupReport, Row, Value};
use rustdb_common::time::{utc, utc_now};
use rustdb_common::{Error, Result, StopSignal};
use rustdb_execution::{Audit, Connection, Engine, Host};
use rustdb_protocol::{Control, TlsServer, Transport, DEFAULT_PORT};
use rustdb_storage::FileKind;

pub use backups::Backups;
use backups::Keeper;
use connection::Event;
pub use connector::Connector;
pub use copies::{fetch_copy, Follow};
use copies::{Followed, Follower};

/// How the server behaves. The defaults are those of `rustdb serve`.
#[derive(Clone)]
pub struct Config {
    /// Where to listen. Port 0 picks a free one.
    pub address: SocketAddr,
    pub max_connections: usize,
    /// The longest a statement may run, not counting the wait for its turn.
    pub statement_timeout: Option<Duration>,
    /// How long a client may be silent inside a transaction: it keeps every other
    /// client from writing.
    pub idle_transaction_timeout: Option<Duration>,
    /// How long a statement waits for another client's transaction.
    pub busy_timeout: Duration,
    /// How long a client may take to say hello and log in.
    pub login_timeout: Duration,
    /// How long a client may take no byte of an answer.
    pub write_timeout: Duration,
    /// Roughly how much memory one statement's rows may take.
    pub max_memory: Option<usize>,
    /// How long running statements may go on when the server stops.
    pub stop_grace: Duration,
    /// Gets a line for each connection, disconnection and stopped statement. Never SQL
    /// text, which may hold private data.
    pub log: Arc<dyn Fn(&str) + Send + Sync>,
    /// Gets a line for each login, failed login, refused statement, and change of users
    /// and rights. Never a password.
    pub audit: Audit,
    /// Encrypts every connection.
    pub tls: Option<TlsServer>,
    /// Without it, BACKUP is refused.
    pub backups: Option<Backups>,
    /// The server that the database is a copy of, to be followed.
    pub follow: Option<Follow>,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            address: SocketAddr::from(([127, 0, 0, 1], DEFAULT_PORT)),
            max_connections: 100,
            statement_timeout: Some(Duration::from_secs(30)),
            idle_transaction_timeout: Some(Duration::from_secs(60)),
            busy_timeout: rustdb_execution::DEFAULT_BUSY_TIMEOUT,
            login_timeout: Duration::from_secs(10),
            write_timeout: Duration::from_secs(30),
            max_memory: Some(256 * 1024 * 1024),
            stop_grace: Duration::from_secs(5),
            log: Arc::new(|_| {}),
            audit: Arc::new(|_| {}),
            tls: None,
            backups: None,
            follow: None,
        }
    }
}

/// A running server.
pub struct Server {
    shared: Arc<Shared>,
    address: SocketAddr,
    listener: Option<JoinHandle<()>>,
    /// Makes the automatic backups.
    backups: Option<JoinHandle<()>>,
    /// Deletes old history.
    history: Option<JoinHandle<()>>,
}

pub(crate) struct Shared {
    pub(crate) config: Config,
    /// Taken when the server stops.
    engine: Mutex<Option<Engine>>,
    stopping: AtomicBool,
    connections: Mutex<Connections>,
    /// Signalled when a connection ends, and when a statement broke the engine.
    changed: Condvar,
    /// Held while a password is checked: that takes 19 MB each time.
    pub(crate) login: Mutex<()>,
    pub(crate) backups: Option<Keeper>,
    /// Stops the automatic backup that is being made.
    stop_backup: StopSignal,
    started: String,
    /// Held while commits of the followed server are repeated.
    applying: Mutex<()>,
    followed: Mutex<Followed>,
    pub(crate) statements: AtomicU64,
}

#[derive(Default)]
struct Connections {
    last_id: u64,
    open: HashMap<u64, Handle>,
    /// A statement panicked: nothing can be done with the database any more.
    broken: bool,
}

/// What the server needs to end a connection.
struct Handle {
    control: Control,
    /// Set once the client is let in.
    session: Option<SessionHandle>,
}

#[derive(Clone)]
pub(crate) struct SessionHandle {
    pub(crate) events: Sender<Event>,
    /// The signal of the request being answered, or of the last one.
    pub(crate) running: Arc<Mutex<StopSignal>>,
    pub(crate) activity: Arc<Mutex<Activity>>,
    /// Set if it is a copy that follows this server.
    pub(crate) follower: Arc<Mutex<Option<Follower>>>,
}

/// What SHOW SESSIONS tells about a connection. Never its SQL.
pub(crate) struct Activity {
    pub(crate) user: Option<String>,
    pub(crate) address: String,
    pub(crate) since: Instant,
    pub(crate) in_transaction: bool,
    /// When the request being answered came.
    pub(crate) running: Option<Instant>,
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // The locks here guard plain bookkeeping, which no panic leaves half done.
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether clients may be let in from other computers, if `ip` does that.
fn may_listen(ip: IpAddr, engine: &Engine, encrypted: bool) -> Result<()> {
    let missing = if ip.is_loopback() {
        return Ok(());
    } else if engine.users().is_empty() {
        "the database has no users (CREATE USER name PASSWORD 'text' ADMIN)"
    } else if !encrypted {
        "there is no certificate to encrypt with (--tls-cert and --tls-key)"
    } else {
        return Ok(());
    };
    Err(Error::InvalidInput(format!(
        "cannot let other computers connect to {ip}: {missing}"
    )))
}

impl Server {
    /// Starts listening, and serves clients in threads of its own.
    pub fn start(engine: Engine, config: Config) -> Result<Server> {
        may_listen(config.address.ip(), &engine, config.tls.is_some())?;
        let backups = match &config.backups {
            Some(options) => Some(Keeper::new(options.clone(), engine.path())?),
            None => None,
        };
        let listener = TcpListener::bind(config.address).map_err(|e| {
            Error::Io(std::io::Error::new(
                e.kind(),
                format!("cannot listen on {}: {e}", config.address),
            ))
        })?;
        let address = listener.local_addr()?;
        let shared = Arc::new(Shared {
            config,
            engine: Mutex::new(Some(engine)),
            stopping: AtomicBool::new(false),
            connections: Mutex::default(),
            changed: Condvar::new(),
            login: Mutex::default(),
            backups,
            stop_backup: StopSignal::new(),
            started: utc_now(),
            applying: Mutex::default(),
            followed: Mutex::default(),
            statements: AtomicU64::new(0),
        });
        let backups = match shared.backups.as_ref().and_then(Keeper::every) {
            Some(every) => {
                let shared = Arc::clone(&shared);
                let thread = thread::Builder::new().name("backups".into());
                Some(thread.spawn(move || shared.make_backups(every))?)
            }
            None => None,
        };
        let kept = shared.engine().and_then(|e| e.history().cloned());
        let history = match kept {
            Some(history) => {
                let shared = Arc::clone(&shared);
                let thread = thread::Builder::new().name("history".into());
                Some(thread.spawn(move || shared.tidy_history(&history))?)
            }
            None => None,
        };
        if let Some(follow) = shared.config.follow.clone() {
            // Not joined: it may be waiting for a computer that does not answer. Once the
            // engine is taken away it touches nothing.
            let shared = Arc::clone(&shared);
            let thread = thread::Builder::new().name("follow".into());
            thread.spawn(move || shared.follow(&follow))?;
        }
        let accepting = Arc::clone(&shared);
        let listener = thread::Builder::new()
            .name("listener".into())
            .spawn(move || accept(&accepting, &listener))?;
        Ok(Server {
            shared,
            address,
            listener: Some(listener),
            backups,
            history,
        })
    }

    /// Where the server listens.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Makes sessions for the program itself: the web gateway's.
    pub fn connector(&self) -> Connector {
        Connector::new(Arc::clone(&self.shared))
    }

    /// How many clients are connected.
    pub fn connections(&self) -> usize {
        lock(&self.shared.connections).open.len()
    }

    /// Waits up to `time` for a failure that makes the server useless (a statement
    /// panicked). Returns whether there was one: stop the server then; opening the file
    /// again recovers the last commit.
    pub fn wait_for_failure(&self, time: Duration) -> bool {
        let connections = lock(&self.shared.connections);
        self.shared
            .changed
            .wait_timeout_while(connections, time, |c| !c.broken)
            .unwrap_or_else(|e| e.into_inner())
            .0
            .broken
    }

    /// Stops listening; lets running statements finish for a while, then stops them;
    /// rolls back open transactions; and closes the database.
    pub fn stop(mut self) -> Result<()> {
        self.end()
    }

    fn end(&mut self) -> Result<()> {
        let Some(listener) = self.listener.take() else {
            return Ok(());
        };
        let shared = &self.shared;
        shared.stopping.store(true, Ordering::SeqCst);
        // Wakes the listener, which then sees that it must stop.
        let mut address = self.address;
        if address.ip().is_unspecified() {
            // Listening everywhere; this computer is reached under its own name.
            address.set_ip(match address {
                SocketAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
                SocketAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
            });
        }
        let _ = TcpStream::connect_timeout(&address, Duration::from_secs(1));
        let _ = listener.join();

        let mut connections = lock(&shared.connections);
        shared.stop_backup.stop();
        shared.changed.notify_all(); // The backup thread may be waiting.
        for handle in connections.open.values() {
            match &handle.session {
                Some(session) => {
                    let _ = session.events.send(Event::ServerStops);
                }
                None => handle.control.close(),
            }
        }
        let deadline = Instant::now() + shared.config.stop_grace;
        while !connections.open.is_empty() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            connections = shared
                .changed
                .wait_timeout(connections, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        // Time is up: stop the statements, and the answers nobody reads.
        for handle in connections.open.values() {
            if let Some(session) = &handle.session {
                lock(&session.running).stop();
            }
            handle.control.close();
        }
        while !connections.open.is_empty() {
            connections = shared
                .changed
                .wait(connections)
                .unwrap_or_else(|e| e.into_inner());
        }
        drop(connections);
        if let Some(backups) = self.backups.take() {
            let _ = backups.join();
        }
        if let Some(history) = self.history.take() {
            let _ = history.join();
        }
        lock(&shared.followed).close();
        let _applying = lock(&shared.applying);
        match lock(&shared.engine).take() {
            Some(engine) => engine.close(),
            None => Ok(()),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.end();
    }
}

impl Shared {
    pub(crate) fn log(&self, line: &str) {
        (self.config.log)(line);
    }

    pub(crate) fn engine(&self) -> Option<Engine> {
        lock(&self.engine).clone()
    }

    /// Makes the connection's session known, so that stopping the server reaches it.
    /// Returns false if the server is stopping already.
    pub(crate) fn let_in(&self, id: u64, session: SessionHandle) -> bool {
        let mut connections = lock(&self.connections);
        if let Some(handle) = connections.open.get_mut(&id) {
            handle.session = Some(session);
        }
        !self.stopping.load(Ordering::SeqCst)
    }

    /// The backup thread.
    fn make_backups(&self, every: Duration) {
        let Some((keeper, engine)) = self.backups.as_ref().zip(self.engine()) else {
            return;
        };
        let mut wait = keeper.first_wait(every);
        loop {
            // A wait beyond the clock's range never ends.
            let until = Instant::now().checked_add(wait);
            let mut connections = lock(&self.connections);
            loop {
                if self.stopping.load(Ordering::SeqCst) || connections.broken {
                    return;
                }
                let left = until.map_or(Duration::MAX, |until| {
                    until.saturating_duration_since(Instant::now())
                });
                if left.is_zero() {
                    break;
                }
                connections = self
                    .changed
                    .wait_timeout(connections, left.min(Duration::from_secs(3600)))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            drop(connections);
            let mut connection = engine.connect();
            connection.set_stop_signal(self.stop_backup.clone());
            let (next, lines) = keeper.make_automatic(&mut connection, every);
            wait = next;
            for line in lines {
                (self.config.audit)(&format!("(automatic): {line}"));
            }
        }
    }

    pub(crate) fn broken(&self) {
        lock(&self.connections).broken = true;
        self.changed.notify_all();
    }
}

/// The server, as a session's administrator statements see it.
pub(crate) struct HostFor {
    shared: Arc<Shared>,
    /// The session's connection.
    id: u64,
}

impl HostFor {
    pub(crate) fn new(place: &Place) -> HostFor {
        HostFor {
            shared: Arc::clone(&place.shared),
            id: place.id,
        }
    }
}

impl Host for HostFor {
    fn backup(&self, connection: &mut Connection, name: Option<&str>) -> Result<BackupReport> {
        match &self.shared.backups {
            Some(keeper) => keeper.make(connection, name),
            None => Err(Error::InvalidInput(
                "this server has no folder for backups: start it with --backup-dir DIR".into(),
            )),
        }
    }

    fn status(&self) -> Vec<(String, String)> {
        let shared = &self.shared;
        let backup = shared.backups.as_ref().map(Keeper::last);
        let mut status = [
            ("running since", shared.started.clone()),
            (
                "clients",
                format!(
                    "{} of at most {}",
                    lock(&shared.connections).open.len(),
                    shared.config.max_connections
                ),
            ),
            (
                "statements",
                shared.statements.load(Ordering::Relaxed).to_string(),
            ),
            (
                "last backup",
                backup.unwrap_or_else(|| "no backup folder".into()),
            ),
        ]
        .map(|(name, value)| (name.to_string(), value))
        .to_vec();
        let Some(engine) = shared.engine() else {
            return status;
        };
        let facts = engine.facts();
        if let Some(follow) = &shared.config.follow {
            if facts.kind == FileKind::Copy {
                let state = lock(&shared.followed).describe(facts.last_lsn);
                status.push((format!("follows {}", follow.address), state));
            }
        }
        let Some(history) = engine.history() else {
            status.push(("history".into(), "not kept".into()));
            return status;
        };
        let (last, time) = history.position();
        status.push((
            "history".into(),
            match history.failure() {
                Some(why) => format!("CANNOT BE WRITTEN: {why}"),
                None if time == 0 => format!("in {}", history.dir().display()),
                None => format!("in {}, to {}", history.dir().display(), utc(time / 1000)),
            },
        ));
        for handle in lock(&shared.connections).open.values() {
            let Some(session) = &handle.session else {
                continue;
            };
            let Some(applied) = lock(&session.follower).as_ref().map(|f| f.applied) else {
                continue;
            };
            let behind = last.saturating_sub(applied);
            status.push((
                format!("copy at {}", lock(&session.activity).address),
                match behind {
                    0 => "up to date".into(),
                    n => format!("{n} log records behind"),
                },
            ));
        }
        status
    }

    fn sessions(&self) -> Vec<Row> {
        let seconds = |since: Instant| Value::Integer(since.elapsed().as_secs() as i64);
        let connections = lock(&self.shared.connections);
        let mut rows: Vec<(u64, Row)> = Vec::new();
        for (&id, handle) in &connections.open {
            // Those who are logging in are not sessions yet.
            let Some(session) = &handle.session else {
                continue;
            };
            let activity = lock(&session.activity);
            let row = vec![
                Value::Integer(id as i64),
                activity.user.clone().map_or(Value::Null, Value::Text),
                Value::Text(activity.address.clone()),
                seconds(activity.since),
                Value::Boolean(activity.in_transaction),
                activity.running.map_or(Value::Null, seconds),
            ];
            rows.push((id, row));
        }
        rows.sort_unstable_by_key(|(id, _)| *id);
        rows.into_iter().map(|(_, row)| row).collect()
    }

    fn stop_session(&self, id: u64) -> Result<()> {
        if id == self.id {
            return Err(Error::InvalidInput(format!("session {id} is your own")));
        }
        let connections = lock(&self.shared.connections);
        let session = connections.open.get(&id).and_then(|h| h.session.as_ref());
        let Some(session) = session else {
            return Err(Error::InvalidInput(format!("there is no session {id}")));
        };
        // Sent first: the session looks for it as soon as its statement has stopped.
        let _ = session.events.send(Event::Ended);
        lock(&session.running).stop();
        Ok(())
    }
}

/// A connection's place among the server's. Gives it up when dropped, however the
/// connection's thread ends.
pub(crate) struct Place {
    pub(crate) shared: Arc<Shared>,
    pub(crate) id: u64,
    /// Who is behind a session the program made itself. It stays inside the program, so it
    /// is not encrypted.
    pub(crate) origin: Option<SocketAddr>,
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut connections = lock(&self.shared.connections);
        if let Some(handle) = connections.open.remove(&self.id) {
            // Ends the reading thread, if this one could not.
            handle.control.close();
        }
        connections.broken |= thread::panicking();
        drop(connections);
        self.shared.changed.notify_all();
    }
}

/// The listener thread.
fn accept(shared: &Arc<Shared>, listener: &TcpListener) {
    loop {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) => {
                if shared.stopping.load(Ordering::SeqCst) {
                    return;
                }
                // Out of file handles, for example: other connections may end soon.
                shared.log(&format!("cannot accept a connection: {e}"));
                thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        if shared.stopping.load(Ordering::SeqCst) {
            return;
        }
        let Ok(transport) = Transport::plain(stream) else {
            continue; // Gone already.
        };
        admit(shared, transport, None);
    }
}

/// Gives a connection its place and its thread, or tells it that there is none.
fn admit(shared: &Arc<Shared>, transport: Transport, origin: Option<SocketAddr>) {
    let (id, full) = {
        let mut connections = lock(&shared.connections);
        connections.last_id += 1;
        let id = connections.last_id;
        let full = connections.open.len() >= shared.config.max_connections;
        if !full {
            let control = transport.control.clone();
            connections.open.insert(
                id,
                Handle {
                    control,
                    session: None,
                },
            );
        }
        (id, full)
    };
    if full {
        shared.log(&format!(
            "connection {id}: refused, there are {} already",
            shared.config.max_connections
        ));
        // In the caller's own thread: more threads are what the limit is against.
        connection::refuse(transport, "the server has too many connections: try later");
        return;
    }
    let place = Place {
        shared: Arc::clone(shared),
        id,
        origin,
    };
    let started = thread::Builder::new()
        .name(format!("connection {id}"))
        .spawn(move || connection::serve(&place, transport));
    if let Err(e) = started {
        shared.log(&format!("connection {id}: cannot start a thread: {e}"));
    }
}
