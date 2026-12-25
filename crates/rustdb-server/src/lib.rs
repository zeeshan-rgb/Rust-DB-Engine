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

mod connection;

use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustdb_common::{Error, Result, StopSignal};
use rustdb_execution::{Audit, Engine};
use rustdb_protocol::{Control, TlsServer, Transport, DEFAULT_PORT};

use connection::Event;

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
        }
    }
}

/// A running server.
pub struct Server {
    shared: Arc<Shared>,
    address: SocketAddr,
    listener: Option<JoinHandle<()>>,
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
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // The locks here guard plain bookkeeping, which no panic leaves half done.
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Server {
    /// Starts listening, and serves clients in threads of its own.
    pub fn start(engine: Engine, config: Config) -> Result<Server> {
        if !config.address.ip().is_loopback() {
            let missing = if engine.users().is_empty() {
                "the database has no users (CREATE USER name PASSWORD 'text' ADMIN)"
            } else if config.tls.is_none() {
                "there is no certificate to encrypt with (--tls-cert and --tls-key)"
            } else {
                ""
            };
            if !missing.is_empty() {
                return Err(Error::InvalidInput(format!(
                    "cannot let other computers connect to {}: {missing}",
                    config.address.ip()
                )));
            }
        }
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
        });
        let accepting = Arc::clone(&shared);
        let listener = thread::Builder::new()
            .name("listener".into())
            .spawn(move || accept(&accepting, &listener))?;
        Ok(Server {
            shared,
            address,
            listener: Some(listener),
        })
    }

    /// Where the server listens.
    pub fn address(&self) -> SocketAddr {
        self.address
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

    pub(crate) fn broken(&self) {
        lock(&self.connections).broken = true;
        self.changed.notify_all();
    }
}

/// A connection's place among the server's. Gives it up when dropped, however the
/// connection's thread ends.
pub(crate) struct Place {
    pub(crate) shared: Arc<Shared>,
    pub(crate) id: u64,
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
        drop(connections);
        if full {
            shared.log(&format!(
                "connection {id}: refused, there are {} already",
                shared.config.max_connections
            ));
            // In the listener's own thread: more threads are what the limit is against.
            connection::refuse(transport, "the server has too many connections: try later");
            continue;
        }
        let place = Place {
            shared: Arc::clone(shared),
            id,
        };
        let started = thread::Builder::new()
            .name(format!("connection {id}"))
            .spawn(move || connection::serve(&place, transport));
        if let Err(e) = started {
            shared.log(&format!("connection {id}: cannot start a thread: {e}"));
        }
    }
}
