//! Sessions for the program itself (docs/phase12/TOOLS_DESIGN.md D2).
//!
//! The web gateway is a client like any other: it speaks the network protocol over a
//! connection that never leaves this program. So its sessions log in, count, are limited,
//! are listed and are stopped like all others.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use rustdb_common::{Error, Result};
use rustdb_protocol::{Client, Login, Transport};

use crate::{admit, may_listen, Shared};

#[derive(Clone)]
pub struct Connector(Arc<Shared>);

impl Connector {
    pub(crate) fn new(shared: Arc<Shared>) -> Connector {
        Connector(shared)
    }

    /// A session for somebody at `origin`. That is only what the logs and SHOW SESSIONS
    /// show.
    pub fn connect(&self, origin: SocketAddr, login: &Login) -> Result<Client> {
        if self.0.stopping.load(Ordering::SeqCst) {
            return Err(Error::Disconnected("the server is shutting down".into()));
        }
        let (ours, theirs) = pair()?;
        admit(&self.0, Transport::plain(theirs)?, Some(origin));
        Client::start(Transport::plain(ours)?, login)
    }

    /// The database file's name.
    pub fn database(&self) -> String {
        let engine = self.0.engine();
        let name = engine.as_ref().and_then(|e| e.path().file_name());
        name.map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// Whether one has to log in.
    pub fn has_users(&self) -> bool {
        self.0.engine().is_some_and(|e| !e.users().is_empty())
    }

    /// Whether a gateway may listen at `ip`: the server's own rule.
    pub fn may_listen(&self, ip: IpAddr, encrypted: bool) -> Result<()> {
        match self.0.engine() {
            Some(engine) => may_listen(ip, &engine, encrypted),
            None => Err(Error::Disconnected("the server is shutting down".into())),
        }
    }
}

/// Two connected ends, both ours.
fn pair() -> Result<(TcpStream, TcpStream)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let ours = TcpStream::connect(listener.local_addr()?)?;
    let me = ours.local_addr()?;
    loop {
        // Another program of this computer could have been faster.
        let (theirs, peer) = listener.accept()?;
        if peer == me {
            return Ok((ours, theirs));
        }
    }
}
