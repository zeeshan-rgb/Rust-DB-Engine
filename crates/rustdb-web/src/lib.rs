//! RustDB in the browser (Phase 12): a REST API and Studio, a page that uses it.
//! Design: docs/phase12/TOOLS_DESIGN.md; for users: docs/phase12/WEB_GUIDE.md.
//!
//! ```text
//! let web = Web::start(server.connector(), WebConfig::default())?;
//! println!("{}", web.url());
//! ...
//! web.stop();        // before the server
//! ```
//!
//! Each connection has a thread. Statements run in sessions of the server, never here.

mod api;
mod http;
mod sessions;

use std::collections::HashMap;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustdb_common::{Error, Result};
use rustdb_protocol::{Control, TlsServer, Transport};
use rustdb_server::Connector;

use http::{HeadError, Incoming, Response};
use sessions::Sessions;

/// Reads `bytes` as requests, for the fuzz tests.
#[doc(hidden)]
pub fn read_requests(bytes: Vec<u8>) {
    let mut incoming = Incoming::new(Box::new(std::io::Cursor::new(bytes)));
    while let Ok(request) = incoming.head() {
        if request.length > MAX_BODY || incoming.body(request.length).is_err() {
            break;
        }
    }
}

/// The port of the examples.
pub const DEFAULT_WEB_PORT: u16 = 4748;

/// The longest body of a request: SQL of up to 16 MB.
const MAX_BODY: usize = 16 * 1024 * 1024;
/// The longest body of somebody on another computer who has not logged in.
const MAX_BODY_OF_STRANGERS: usize = 64 * 1024;

/// How long the headers of a request may take, once they began.
const HEAD_TIME: Duration = Duration::from_secs(10);
const BODY_TIME: Duration = Duration::from_secs(60);
/// How long a connection may wait for its next request.
const NEXT_TIME: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct WebConfig {
    pub address: SocketAddr,
    pub tls: Option<TlsServer>,
    /// A session not used for this long ends.
    pub idle_session: Duration,
    pub max_connections: usize,
}

impl Default for WebConfig {
    fn default() -> WebConfig {
        WebConfig {
            address: SocketAddr::from(([127, 0, 0, 1], DEFAULT_WEB_PORT)),
            tls: None,
            idle_session: Duration::from_secs(15 * 60),
            max_connections: 100,
        }
    }
}

/// The running gateway.
pub struct Web {
    shared: Arc<Shared>,
    address: SocketAddr,
    threads: Vec<JoinHandle<()>>,
}

pub(crate) struct Shared {
    connector: Connector,
    sessions: Sessions,
    tls: Option<TlsServer>,
    encrypted: bool,
    /// Listens on this computer's own address only.
    here_only: bool,
    max_connections: usize,
    stopping: AtomicBool,
    open: Mutex<Open>,
    /// Signalled when a connection ends, and to stop.
    changed: Condvar,
}

#[derive(Default)]
struct Open {
    last_id: u64,
    controls: HashMap<u64, Control>,
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // The locks here guard plain bookkeeping, which no panic leaves half done.
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Web {
    pub fn start(connector: Connector, config: WebConfig) -> Result<Web> {
        connector.may_listen(config.address.ip(), config.tls.is_some())?;
        let listener = TcpListener::bind(config.address).map_err(|e| {
            Error::Io(std::io::Error::new(
                e.kind(),
                format!("cannot listen on {}: {e}", config.address),
            ))
        })?;
        let address = listener.local_addr()?;
        let shared = Arc::new(Shared {
            connector,
            sessions: Sessions::new(config.idle_session),
            encrypted: config.tls.is_some(),
            tls: config.tls,
            here_only: address.ip().is_loopback(),
            max_connections: config.max_connections,
            stopping: AtomicBool::new(false),
            open: Mutex::default(),
            changed: Condvar::new(),
        });
        let mut web = Web {
            shared: Arc::clone(&shared),
            address,
            threads: Vec::new(),
        };
        let sweeping = Arc::clone(&shared);
        let sweeper = thread::Builder::new().name("web sessions".into());
        web.threads.push(sweeper.spawn(move || sweep(&sweeping))?);
        let accepting = thread::Builder::new().name("web listener".into());
        web.threads
            .push(accepting.spawn(move || accept(&shared, &listener))?);
        Ok(web)
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// What to type in a browser.
    pub fn url(&self) -> String {
        let scheme = if self.shared.encrypted {
            "https"
        } else {
            "http"
        };
        format!("{scheme}://{}/", self.address)
    }

    /// Ends every session and connection.
    pub fn stop(mut self) {
        self.end();
    }

    fn end(&mut self) {
        let shared = &self.shared;
        shared.stopping.store(true, Ordering::SeqCst);
        // Wakes the listener.
        let mut address = self.address;
        if address.ip().is_unspecified() {
            address.set_ip(match address {
                SocketAddr::V4(_) => std::net::Ipv4Addr::LOCALHOST.into(),
                SocketAddr::V6(_) => std::net::Ipv6Addr::LOCALHOST.into(),
            });
        }
        let _ = TcpStream::connect_timeout(&address, Duration::from_secs(1));
        let mut open = lock(&shared.open);
        shared.changed.notify_all();
        while !open.controls.is_empty() {
            for control in open.controls.values() {
                control.close();
            }
            // Again each time: one may just have started a statement.
            shared.sessions.end_all();
            open = shared
                .changed
                .wait_timeout(open, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        drop(open);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        shared.sessions.end_all();
    }
}

impl Drop for Web {
    fn drop(&mut self) {
        if !self.threads.is_empty() {
            self.end();
        }
    }
}

/// Ends idle sessions.
fn sweep(shared: &Shared) {
    let pause = (shared.sessions.idle / 4).clamp(Duration::from_millis(10), Duration::from_secs(5));
    let mut open = lock(&shared.open);
    while !shared.stopping.load(Ordering::SeqCst) {
        open = shared
            .changed
            .wait_timeout(open, pause)
            .unwrap_or_else(|e| e.into_inner())
            .0;
        drop(open);
        shared.sessions.end_idle();
        open = lock(&shared.open);
    }
}

fn accept(shared: &Arc<Shared>, listener: &TcpListener) {
    loop {
        let accepted = listener.accept();
        if shared.stopping.load(Ordering::SeqCst) {
            return;
        }
        let Ok((stream, _)) = accepted else {
            thread::sleep(Duration::from_millis(100));
            continue;
        };
        let Ok(transport) = Transport::plain(stream) else {
            continue; // Gone already.
        };
        let mut open = lock(&shared.open);
        if open.controls.len() >= shared.max_connections {
            continue; // Dropped, which closes it.
        }
        open.last_id += 1;
        let place = Place {
            shared: Arc::clone(shared),
            id: open.last_id,
        };
        open.controls.insert(place.id, transport.control.clone());
        drop(open);
        // Without a thread, the place is dropped, and the connection with it.
        let _ = thread::Builder::new()
            .name(format!("web {}", place.id))
            .spawn(move || serve(&place.shared, transport));
    }
}

/// A connection's place; gives it up however its thread ends.
struct Place {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for Place {
    fn drop(&mut self) {
        if let Some(control) = lock(&self.shared.open).controls.remove(&self.id) {
            control.close();
        }
        self.shared.changed.notify_all();
    }
}

fn serve(shared: &Shared, mut transport: Transport) {
    let control = transport.control.clone();
    let within = |time: Duration| control.read_until(Instant::now().checked_add(time));
    let _ = control.write_timeout(Duration::from_secs(30));
    let Ok(from) = control.peer() else { return };
    within(HEAD_TIME);
    if let Some(tls) = &shared.tls {
        match control.wants_encryption() {
            Ok(true) => {}
            Ok(false) => {
                let why = api::refuse(
                    400,
                    "this server takes only encrypted connections: https://",
                );
                let _ = why.write(&mut transport.writer, false);
                control.finish_writing();
                return;
            }
            Err(_) => return,
        }
        transport = match transport.encrypted_server(tls) {
            Ok(transport) => transport,
            Err(_) => return,
        };
    }
    let mut writer = transport.writer;
    let mut incoming = Incoming::new(transport.reader);
    loop {
        within(NEXT_TIME);
        if !matches!(incoming.wait(), Ok(true)) {
            return;
        }
        within(HEAD_TIME);
        let request = match incoming.head() {
            Ok(request) => request,
            Err(HeadError::Refused(status, why)) => {
                let _ = api::refuse(status, why).write(&mut writer, false);
                control.finish_writing();
                return;
            }
            Err(HeadError::Closed | HeadError::Io) => return,
        };
        let refused = api::check(shared, &request).err().or_else(|| {
            let known = from.ip().is_loopback() || api::session_of(shared, &request).is_some();
            let most = if known {
                MAX_BODY
            } else {
                MAX_BODY_OF_STRANGERS
            };
            (request.length > most).then(|| api::refuse(413, "the request is too long"))
        });
        if let Some(response) = refused {
            // Its body is not read, so nothing after it can be.
            let keep = request.length == 0 && request.keep_alive;
            if response.write(&mut writer, keep).is_err() || !keep {
                control.finish_writing();
                // Closing with bytes unread could destroy the answer on its way.
                within(Duration::from_millis(500));
                let _ = incoming.body(request.length.min(MAX_BODY));
                return;
            }
            continue;
        }
        let waits = request.header("expect").is_some();
        if waits
            && std::io::Write::write_all(&mut writer, b"HTTP/1.1 100 Continue\r\n\r\n").is_err()
        {
            return;
        }
        within(BODY_TIME);
        let Ok(body) = incoming.body(request.length) else {
            return;
        };
        let response = page(&request).unwrap_or_else(|| api::answer(shared, &request, &body, from));
        let keep = request.keep_alive && !shared.stopping.load(Ordering::SeqCst);
        if response.write(&mut writer, keep).is_err() || !keep {
            control.finish_writing();
            return;
        }
    }
}

/// Studio's files.
fn page(request: &http::Request) -> Option<Response> {
    let (kind, body) = match request.path.as_str() {
        "/" => ("text/html", include_str!("studio/index.html")),
        "/studio.css" => ("text/css", include_str!("studio/studio.css")),
        "/studio.js" => ("text/javascript", include_str!("studio/studio.js")),
        "/icon.svg" => ("image/svg+xml", include_str!("studio/icon.svg")),
        _ => return None,
    };
    if request.method != "GET" {
        return Some(api::refuse(405, "use GET"));
    }
    Some(Response {
        status: 200,
        kind,
        body: body.as_bytes().to_vec(),
    })
}
