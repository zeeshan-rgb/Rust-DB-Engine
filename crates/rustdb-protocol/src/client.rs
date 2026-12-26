//! The client side: what `rustdb connect` uses.
//!
//! ```text
//! let mut client = Client::connect("127.0.0.1:4747", &Login::default())?;
//! for result in client.execute("SELECT name FROM people")? { ... }
//! ```
//!
//! A [`Client`] is one session on the server, with its own transaction. Dropping it
//! closes the connection, and the server rolls back a transaction left open.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustdb_catalog::{Row, Value};
use rustdb_common::{Error, Result};
use rustdb_execution::StatementResult;
use rustdb_storage::{page_from, Commit, Page, PageId};

use crate::frame::{read_message, write_message, FrameError};
use crate::message::{Describe, Message, PROTOCOL_VERSION};
use crate::tls::TlsClient;
use crate::transport::{lock, timed_out, Control, Transport};
use crate::MAX_REPLY;

/// How long connecting may take, the answer to the first message included.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a server may be silent while it sends a copy.
const COPY_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a server that is followed may be silent.
const SILENCE: Duration = Duration::from_secs(10);

/// Who connects.
#[derive(Clone, Default)]
pub struct Login {
    pub user: String,
    pub password: Option<String>,
    /// Encrypts the connection, if the server proves with one of these certificates that
    /// it is the right one.
    pub trust: Option<TlsClient>,
}

type Writer = Arc<Mutex<Box<dyn Write + Send>>>;

/// A connection to a server.
pub struct Client {
    reader: Box<dyn Read + Send>,
    writer: Writer,
    control: Control,
    in_transaction: bool,
    /// Why the connection is of no use any more.
    gone: Option<String>,
    server_version: String,
    database: String,
}

/// Stops the statement a [`Client`] is running, from another thread.
#[derive(Clone)]
pub struct Canceller(Writer);

impl Canceller {
    /// Asks the server to stop the running statement; `execute` then gets
    /// [`Error::Stopped`]. Does nothing when none is running.
    pub fn cancel(&self) {
        // If the connection is gone, so is the statement.
        let _ = write_message(&mut *lock(&self.0), &Message::Cancel);
    }
}

impl Client {
    /// Connects to `address` (`host:port`).
    pub fn connect(address: &str, login: &Login) -> Result<Client> {
        let mut transport = Transport::plain(open(address)?)?;
        if let Some(trust) = &login.trust {
            let deadline = Instant::now().checked_add(CONNECT_TIMEOUT);
            transport.control.read_until(deadline);
            transport = transport
                .encrypted_client(trust, host(address))
                .map_err(|e| {
                    Error::Disconnected(format!(
                        "no encrypted connection to {address}: {e} (does the server have \
                         --tls-cert, and is it that certificate?)"
                    ))
                })?;
        }
        Client::start(transport, login)
    }

    /// Says hello on an open connection.
    pub fn start(transport: Transport, login: &Login) -> Result<Client> {
        let Transport {
            reader,
            writer,
            control,
            private,
        } = transport;
        control.read_until(Instant::now().checked_add(CONNECT_TIMEOUT));
        let mut client = Client {
            reader,
            writer: Arc::new(Mutex::new(writer)),
            control,
            in_transaction: false,
            gone: None,
            server_version: String::new(),
            database: String::new(),
        };
        client.send(&Message::Hello {
            version: PROTOCOL_VERSION,
            user: login.user.clone(),
        })?;
        loop {
            match client.receive()? {
                Message::AskPassword => {
                    let Some(password) = &login.password else {
                        return Err(Error::Denied("the server asks for a password".into()));
                    };
                    if !private {
                        return Err(Error::Denied(
                            "a password is not sent to another computer unencrypted: use --ca"
                                .into(),
                        ));
                    }
                    client.send(&Message::Password(password.clone()))?;
                }
                Message::Welcome {
                    server, database, ..
                } => {
                    client.server_version = server;
                    client.database = database;
                    client.control.read_until(None);
                    return Ok(client);
                }
                Message::Failed(failure) => return Err(failure.into()),
                other => return Err(client.unexpected(&other)),
            }
        }
    }

    /// The server's version.
    pub fn server_version(&self) -> &str {
        &self.server_version
    }

    /// The name of the database file the server serves.
    pub fn database(&self) -> &str {
        &self.database
    }

    /// Whether this connection has a transaction open.
    pub fn in_transaction(&self) -> bool {
        self.in_transaction
    }

    /// Whether the connection is lost. Every call fails then.
    pub fn is_gone(&self) -> bool {
        self.gone.is_some()
    }

    pub fn canceller(&self) -> Canceller {
        Canceller(Arc::clone(&self.writer))
    }

    /// Runs the statements in `sql`, like `Session::execute`: one result per statement
    /// run, the last one an error if it failed. The outer error is for the connection:
    /// the statement not answered may or may not have been done.
    pub fn execute(&mut self, sql: &str) -> Result<Vec<Result<StatementResult>>> {
        self.execute_with(sql, &[])
    }

    /// [`Client::execute`], with a value for each `?` in `sql`, in order.
    pub fn execute_with(
        &mut self,
        sql: &str,
        values: &[Value],
    ) -> Result<Vec<Result<StatementResult>>> {
        let mut results = Vec::new();
        self.execute_each(sql, values, |result| results.push(result))?;
        Ok(results)
    }

    /// [`Client::execute_with`], handing over each result as soon as it is here.
    pub fn execute_each(
        &mut self,
        sql: &str,
        values: &[Value],
        mut give: impl FnMut(Result<StatementResult>),
    ) -> Result<()> {
        let size = |value: &Value| match value {
            Value::Text(text) => 5 + text.len(),
            _ => 9,
        };
        let size = sql.len() + values.iter().map(size).sum::<usize>();
        if size > crate::MAX_REQUEST - 1024 {
            give(Err(Error::InvalidInput(format!(
                "SQL text of {size} bytes is too long for a server: at most 16 MB, values \
                 included"
            ))));
            return Ok(());
        }
        self.hear_goodbye()?;
        self.send(&match values {
            [] => Message::Execute(sql.into()),
            _ => Message::ExecuteWith {
                sql: sql.into(),
                values: values.to_vec(),
            },
        })?;
        let mut open: Option<(Vec<String>, Vec<Row>)> = None;
        loop {
            match (self.receive()?, &mut open) {
                (Message::Columns(columns), None) => open = Some((columns, Vec::new())),
                (Message::Rows(more), Some((_, rows))) => rows.extend(more),
                (Message::EndOfRows, Some(_)) => {
                    if let Some((columns, rows)) = open.take() {
                        give(Ok(StatementResult::Rows { columns, rows }));
                    }
                }
                (Message::Affected(count), None) => give(Ok(StatementResult::Affected { count })),
                (Message::Done(message), None) => give(Ok(StatementResult::Done { message })),
                (Message::Plan(plan), None) => give(Ok(StatementResult::Explain { plan })),
                (Message::Failed(failure), None) => give(Err(failure.into())),
                (Message::Ready { in_transaction }, None) => {
                    self.in_transaction = in_transaction;
                    return Ok(());
                }
                (other, _) => return Err(self.unexpected(&other)),
            }
        }
    }

    /// The text of the shell's `.tables` or `.schema`.
    pub fn describe(&mut self, what: Describe) -> Result<String> {
        self.hear_goodbye()?;
        self.send(&Message::Describe(what))?;
        let answer = match self.receive()? {
            Message::Text(text) => Ok(text),
            Message::Failed(failure) => Err(failure.into()),
            other => return Err(self.unexpected(&other)),
        };
        match self.receive()? {
            Message::Ready { in_transaction } => self.in_transaction = in_transaction,
            other => return Err(self.unexpected(&other)),
        }
        answer
    }

    /// Closes the connection from another thread, whatever this one waits for.
    pub fn control(&self) -> Control {
        self.control.clone()
    }

    /// Has the server send a copy of its database, page by page. A page can come again;
    /// the last one counts. Page 0 comes last.
    pub fn fetch_copy(&mut self, mut put: impl FnMut(Page) -> Result<()>) -> Result<()> {
        self.send(&Message::Follow {
            history: 0,
            after: 0,
        })?;
        loop {
            match self.receive_within(COPY_TIMEOUT)? {
                Message::Pages(pages) => {
                    for (id, bytes) in pages {
                        put(page_from(PageId(id), &bytes)?)?;
                    }
                }
                Message::Copied => break,
                Message::Failed(failure) => return Err(failure.into()),
                other => return Err(self.unexpected(&other)),
            }
        }
        match self.receive_within(COPY_TIMEOUT)? {
            Message::Ready { .. } => Ok(()),
            other => Err(self.unexpected(&other)),
        }
    }

    /// Has the server send all commits after `after` of history `history`, from now on.
    /// The connection is for nothing else then.
    pub fn follow(mut self, history: u64, after: u64) -> Result<Following> {
        self.send(&Message::Follow { history, after })?;
        Ok(Following {
            client: self,
            unread: Vec::new(),
        })
    }

    /// [`Client::receive`], but the server must say something within `time`.
    fn receive_within(&mut self, time: Duration) -> Result<Message> {
        self.control.read_until(Instant::now().checked_add(time));
        let message = self.receive();
        self.control.read_until(None);
        message
    }

    fn send(&mut self, message: &Message) -> Result<()> {
        if let Some(why) = &self.gone {
            return Err(Error::Disconnected(why.clone()));
        }
        let sent = write_message(&mut *lock(&self.writer), message);
        if let Err(e) = sent {
            // The server may have said why before it closed.
            self.receive()?;
            return Err(self.lost(e.to_string()));
        }
        Ok(())
    }

    /// Between requests a server only speaks to say goodbye. Sending on such a
    /// connection would lose its reason.
    fn hear_goodbye(&mut self) -> Result<()> {
        if self.is_gone() || !self.control.has_news() {
            return Ok(());
        }
        let soon = Instant::now() + Duration::from_millis(50);
        self.control.read_until(Some(soon));
        let news = read_message(&mut self.reader, MAX_REPLY);
        self.control.read_until(None);
        match news {
            // Bytes that are no message: the encryption's own.
            Err(FrameError::Io(e)) if timed_out(&e) => Ok(()),
            Err(FrameError::Io(_) | FrameError::Closed) => {
                Err(self.lost("the server closed the connection".into()))
            }
            Err(FrameError::Malformed(_)) => Err(self.lost("a malformed message".into())),
            Ok(Message::Closing(why)) => Err(self.lost(why)),
            Ok(other) => Err(self.unexpected(&other)),
        }
    }

    fn receive(&mut self) -> Result<Message> {
        match read_message(&mut self.reader, MAX_REPLY) {
            Ok(Message::Closing(why)) => Err(self.lost(why)),
            Ok(message) => Ok(message),
            Err(FrameError::Closed) => Err(self.lost("the server closed the connection".into())),
            Err(FrameError::Io(e)) if timed_out(&e) => {
                Err(self.lost("the server does not answer".into()))
            }
            Err(FrameError::Io(e)) => Err(self.lost(format!("the connection broke: {e}"))),
            Err(FrameError::Malformed(_)) => {
                Err(self.lost("the other side does not speak RustDB's protocol".into()))
            }
        }
    }

    fn unexpected(&mut self, message: &Message) -> Error {
        self.lost(format!(
            "the server answered with {} where it makes no sense",
            message.name()
        ))
    }

    fn lost(&mut self, why: String) -> Error {
        self.gone = Some(why.clone());
        self.in_transaction = false;
        self.control.close();
        Error::Disconnected(why)
    }
}

/// What a server sends to whoever follows it.
#[derive(Debug)]
pub enum News {
    Commits(Vec<Commit>),
    /// See [`Message::Position`].
    Position {
        lsn: u64,
        time: u64,
    },
}

/// A connection from [`Client::follow`].
pub struct Following {
    client: Client,
    /// The beginning of a commit.
    unread: Vec<u8>,
}

impl Following {
    /// Waits for news. A server that lives says something every second.
    pub fn wait(&mut self) -> Result<News> {
        loop {
            match self.client.receive_within(SILENCE)? {
                Message::Commits(bytes) => {
                    self.unread.extend(bytes);
                    let (mut commits, mut at) = (Vec::new(), 0);
                    while let Some((commit, len)) = Commit::decode(&self.unread[at..])? {
                        commits.push(commit);
                        at += len;
                    }
                    self.unread.drain(..at);
                    if !commits.is_empty() {
                        return Ok(News::Commits(commits));
                    }
                }
                Message::Position { lsn, time } => return Ok(News::Position { lsn, time }),
                Message::Failed(failure) => return Err(failure.into()),
                other => return Err(self.client.unexpected(&other)),
            }
        }
    }

    /// Tells the server what is safely here.
    pub fn applied(&mut self, lsn: u64) -> Result<()> {
        self.client.send(&Message::Applied(lsn))
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if self.gone.is_none() {
            let _ = write_message(&mut *lock(&self.writer), &Message::Bye);
        }
        self.control.close();
    }
}

/// `host:port` without the port, and an IPv6 address without its brackets.
fn host(address: &str) -> &str {
    let host = address.rsplit_once(':').map_or(address, |(host, _)| host);
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
}

/// Connects to the first address of `address` that answers.
pub fn open(address: &str) -> Result<TcpStream> {
    let cannot = |why: String| Error::Disconnected(format!("cannot connect to {address}: {why}"));
    let mut last = "it has no address".to_string();
    for a in address
        .to_socket_addrs()
        .map_err(|e| cannot(e.to_string()))?
    {
        match TcpStream::connect_timeout(&a, CONNECT_TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(e) => last = e.to_string(),
        }
    }
    Err(cannot(last))
}
