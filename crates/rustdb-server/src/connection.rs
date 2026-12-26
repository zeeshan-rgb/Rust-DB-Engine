//! One connection, from the first message to the last.

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustdb_catalog::{Row, Value};
use rustdb_common::{Error, Result, StopSignal};
use rustdb_execution::{Session, StatementResult};
use rustdb_protocol::{
    read_message, write_message, Describe, FrameError, Message, Transport, MAX_BEFORE_LOGIN,
    MAX_REQUEST, PROTOCOL_VERSION,
};

use crate::copies;
use crate::{lock, Activity, HostFor, Place, SessionHandle, Shared};

/// Rows are sent in messages of about this many bytes.
const ROWS_MESSAGE: usize = 64 * 1024;

/// How long a client that is told goodbye may take to read it.
const GOODBYE: Duration = Duration::from_millis(500);

/// How long a wrong password waits for its answer, so that guessing is slow.
const WRONG_PASSWORD: Duration = Duration::from_millis(500);

/// What the thread that runs statements hears from others.
pub(crate) enum Event {
    Request(Request, StopSignal),
    /// The client said goodbye or is gone.
    Left(&'static str),
    /// The client sent something it must not.
    Misbehaved(String),
    ServerStops,
    /// An administrator ended the session.
    Ended,
}

pub(crate) enum Request {
    Execute(String, Row),
    Describe(Describe),
    Follow { history: u64, after: u64 },
}

/// Tells a client why it is not served.
pub(crate) fn refuse(mut transport: Transport, why: &str) {
    let _ = transport.control.write_timeout(GOODBYE);
    let _ = write_message(&mut transport.writer, &Message::Closing(why.into()));
    transport.control.finish_writing();
    // Closing with its Hello unread could destroy the message on its way.
    let soon = Instant::now() + Duration::from_millis(50);
    transport.control.read_until(Some(soon));
    let _ = transport.reader.read(&mut [0; 1024]);
    transport.control.close();
}

/// The connection's main thread.
pub(crate) fn serve(place: &Place, transport: Transport) {
    let shared = &place.shared;
    let control = transport.control.clone();
    let ending = match let_in(place, transport) {
        Ok(client) => {
            shared.log(&format!("connection {}: connected", place.id));
            client.run(place)
        }
        Err(why) => why,
    };
    control.close();
    shared.log(&format!("connection {}: closed, {ending}", place.id));
}

struct Client {
    transport: Transport,
    session: Session,
}

/// Reads the first message and answers it. The error says why the client is not let in.
fn let_in(place: &Place, mut transport: Transport) -> std::result::Result<Client, String> {
    let shared = &place.shared;
    let config = &shared.config;
    let broke = |e: io::Error| format!("before it was let in: {e}");
    let control = transport.control.clone();
    control.read_until(Instant::now().checked_add(config.login_timeout));
    control.write_timeout(config.write_timeout).map_err(broke)?;
    if let (Some(tls), None) = (&config.tls, place.origin) {
        if !control.wants_encryption().map_err(broke)? {
            let why = "this server takes only encrypted connections: use --ca FILE";
            refuse(transport, why);
            return Err("not encrypted".into());
        }
        transport = transport
            .encrypted_server(tls)
            .map_err(|e| format!("no encryption: {e}"))?;
    }
    let user = match read_message(&mut transport.reader, MAX_BEFORE_LOGIN) {
        Ok(Message::Hello { version, .. }) if version != PROTOCOL_VERSION => {
            let why = format!(
                "this server speaks version {PROTOCOL_VERSION} of the protocol, and the client \
                 version {version}: use the same RustDB on both sides"
            );
            refuse(transport, &why);
            return Err(why);
        }
        Ok(Message::Hello { user, .. }) => user,
        // Not a word to whoever does not speak the protocol.
        Ok(other) => return Err(format!("its first message was {}", other.name())),
        Err(FrameError::Closed) => return Err("without a word".into()),
        Err(FrameError::Io(e)) => return Err(broke(e)),
        Err(FrameError::Malformed(e)) => return Err(e.to_string()),
    };
    let Some(engine) = shared.engine() else {
        refuse(transport, "the server is shutting down");
        return Err("the server is shutting down".into());
    };
    let mut session = Session::connect(&engine);
    session.set_remote();
    session.set_audit(Arc::clone(&config.audit));
    session.set_host(Arc::new(HostFor::new(place)));
    log_in(place, &mut transport, &mut session, &user)?;
    session.set_busy_timeout(config.busy_timeout);
    session.set_time_limit(config.statement_timeout);
    session.set_max_memory(config.max_memory);
    let database = match engine.path().file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => String::new(),
    };
    let welcome = Message::Welcome {
        version: PROTOCOL_VERSION,
        server: rustdb_common::VERSION.into(),
        database,
    };
    write_message(&mut transport.writer, &welcome).map_err(broke)?;
    control.read_until(None);
    Ok(Client { transport, session })
}

/// Asks for the password, if the database has users. The error says why the client is not
/// let in; it has been told.
fn log_in(
    place: &Place,
    transport: &mut Transport,
    session: &mut Session,
    user: &str,
) -> std::result::Result<(), String> {
    let shared = &place.shared;
    let peer = match place.origin.map_or_else(|| transport.control.peer(), Ok) {
        Ok(peer) => peer.ip().to_string(),
        Err(e) => return Err(e.to_string()),
    };
    // What the client sent, shortened and with control characters made visible.
    let shown: String = user
        .chars()
        .take(64)
        .collect::<String>()
        .escape_debug()
        .collect();
    let fail = |transport: &mut Transport, error: Error| {
        let _ = write_message(&mut transport.writer, &Message::Failed((&error).into()));
        transport.control.finish_writing();
        error.to_string()
    };
    match session.has_users() {
        false if !transport.private => {
            let error = Error::Denied("without users, only this computer may connect".into());
            return Err(fail(transport, error));
        }
        false if user.is_empty() => return Ok(()),
        false => {
            let error = Error::Denied("this database has no users: connect without a name".into());
            return Err(fail(transport, error));
        }
        true if user.is_empty() => {
            let error = Error::Denied("this database has users: give a name with --user".into());
            return Err(fail(transport, error));
        }
        true => {}
    }
    let broke = |e: io::Error| format!("while logging in: {e}");
    write_message(&mut transport.writer, &Message::AskPassword).map_err(broke)?;
    let password = match read_message(&mut transport.reader, MAX_BEFORE_LOGIN) {
        Ok(Message::Password(password)) => password,
        Ok(other) => return Err(format!("{} instead of a password", other.name())),
        Err(FrameError::Closed) => return Err("left when asked for a password".into()),
        Err(FrameError::Io(e)) => return Err(broke(e)),
        Err(FrameError::Malformed(e)) => return Err(e.to_string()),
    };
    let result = {
        let _one_at_a_time = lock(&shared.login);
        session.log_in(user, &password)
    };
    match result {
        Ok(()) => {
            (shared.config.audit)(&format!("{shown}: logged in from {peer}"));
            Ok(())
        }
        Err(e) => {
            (shared.config.audit)(&format!("{shown}: login from {peer} failed: {e}"));
            thread::sleep(WRONG_PASSWORD);
            Err(fail(transport, e))
        }
    }
}

impl Client {
    /// Answers requests until the connection ends. Returns why it did.
    fn run(self, place: &Place) -> String {
        let Client {
            transport,
            mut session,
        } = self;
        let Transport {
            reader,
            mut writer,
            control,
            private: _,
        } = transport;
        let shared = &place.shared;
        let (events, inbox) = mpsc::channel();
        let handle = SessionHandle {
            events: events.clone(),
            running: Arc::default(),
            activity: Arc::new(Mutex::new(Activity {
                user: session.user().map(String::from),
                address: match place.origin {
                    Some(origin) => format!("{origin} (web)"),
                    None => control.peer().map_or("?".into(), |peer| peer.to_string()),
                },
                since: Instant::now(),
                in_transaction: false,
                running: None,
            })),
            follower: Arc::default(),
        };
        if !shared.let_in(place.id, handle.clone()) {
            let _ = events.send(Event::ServerStops);
        }
        let answering = Arc::new(AtomicBool::new(false));
        let (reader_done, wait_for_reader) = mpsc::channel::<()>();
        let listening = {
            let (handle, answering) = (handle.clone(), Arc::clone(&answering));
            thread::Builder::new()
                .name(format!("reader {}", place.id))
                .spawn(move || {
                    let _done = reader_done; // Dropped when the thread ends.
                    listen(reader, &handle, &answering);
                })
        };
        let listening = match listening {
            Ok(thread) => thread,
            Err(e) => return format!("cannot start a thread: {e}"),
        };

        let ending = answer(
            shared,
            place.id,
            &inbox,
            &answering,
            &handle,
            &mut session,
            &mut writer,
        );
        // Gives up the transaction and the place in line before the goodbyes.
        drop(session);
        if let Some(goodbye) = ending.goodbye {
            let _ = control.write_timeout(GOODBYE);
            let _ = write_message(&mut writer, &Message::Closing(goodbye));
            control.finish_writing();
            // The client closes when it has read that.
            let _ = wait_for_reader.recv_timeout(GOODBYE);
        }
        control.close();
        let _ = listening.join();
        ending.why
    }
}

/// The reading thread: passes requests on, and notices cancels and lost clients while a
/// request is being answered.
fn listen(mut reader: Box<dyn Read + Send>, session: &SessionHandle, answering: &AtomicBool) {
    let end = |event: Event| {
        lock(&session.running).stop();
        let _ = session.events.send(event);
    };
    loop {
        let request = match read_message(&mut reader, MAX_REQUEST) {
            Ok(Message::Execute(sql)) => Request::Execute(sql, Row::new()),
            Ok(Message::ExecuteWith { sql, values }) => Request::Execute(sql, values),
            Ok(Message::Describe(what)) => Request::Describe(what),
            Ok(Message::Follow { history, after }) => Request::Follow { history, after },
            Ok(Message::Applied(lsn)) => {
                if let Some(follower) = lock(&session.follower).as_mut() {
                    follower.applied = lsn;
                }
                continue;
            }
            Ok(Message::Cancel) => {
                lock(&session.running).stop();
                continue;
            }
            Ok(Message::Bye) => return end(Event::Left("the client left")),
            Err(FrameError::Closed | FrameError::Io(_)) => {
                return end(Event::Left("the client is gone"))
            }
            Ok(other) => {
                end(Event::Misbehaved(format!(
                    "{} makes no sense here",
                    other.name()
                )));
                break;
            }
            Err(FrameError::Malformed(e)) => {
                end(Event::Misbehaved(e.to_string()));
                break;
            }
        };
        // One at a time: requests piling up here would have no limit.
        if answering.swap(true, Ordering::SeqCst) {
            end(Event::Misbehaved(
                "a request before the last one was answered".into(),
            ));
            break;
        }
        // A new signal for each request, so that a late cancel cannot stop the next one.
        let signal = StopSignal::new();
        *lock(&session.running) = signal.clone();
        if session
            .events
            .send(Event::Request(request, signal))
            .is_err()
        {
            return;
        }
    }
    // Closing with bytes unread could destroy the goodbye on its way: read them.
    let _ = io::copy(&mut reader, &mut io::sink());
}

struct Ending {
    /// For the log.
    why: String,
    /// For the client, if it can still hear it.
    goodbye: Option<String>,
}

impl Ending {
    fn told(why: impl Into<String>) -> Ending {
        let why = why.into();
        Ending {
            goodbye: Some(why.clone()),
            why,
        }
    }

    fn untold(why: impl Into<String>) -> Ending {
        Ending {
            why: why.into(),
            goodbye: None,
        }
    }
}

/// Runs requests as they come, until something ends the connection.
fn answer(
    shared: &Shared,
    id: u64,
    inbox: &Receiver<Event>,
    answering: &AtomicBool,
    handle: &SessionHandle,
    session: &mut Session,
    writer: &mut Box<dyn Write + Send>,
) -> Ending {
    let activity = &handle.activity;
    let mut next = None;
    loop {
        let event = match shared.config.idle_transaction_timeout {
            _ if next.is_some() => next.take(),
            Some(limit) if session.in_transaction() => match inbox.recv_timeout(limit) {
                Err(RecvTimeoutError::Timeout) => {
                    return Ending::told(format!(
                        "the transaction was idle for {} seconds and is rolled back: it kept \
                         others from writing",
                        limit.as_secs_f32()
                    ))
                }
                other => other.ok(),
            },
            _ => inbox.recv().ok(),
        };
        let (request, signal) = match event {
            Some(Event::Request(request, signal)) => (request, signal),
            Some(Event::Left(why)) => return Ending::untold(why),
            Some(Event::Misbehaved(what)) => return Ending::told(what),
            Some(Event::ServerStops) => return Ending::told("the server is shutting down"),
            Some(Event::Ended) => return Ending::told("an administrator ended the session"),
            None => return Ending::untold("its reader ended"),
        };
        session.set_stop_signal(signal.clone());
        lock(activity).running = Some(Instant::now());
        let sent = match request {
            Request::Execute(sql, values) => execute(shared, id, session, (&sql, &values), writer),
            Request::Describe(what) => {
                let text = match what {
                    Describe::Tables => session.describe_tables(),
                    Describe::Schema(table) => session.describe_schema(&table),
                };
                let message = match text {
                    Ok(text) => Message::Text(text),
                    Err(e) => Message::Failed((&e).into()),
                };
                write_message(writer, &message)
            }
            Request::Follow { history: 0, .. } => match copies::send_copy(session, writer) {
                Ok(()) => Ok(()),
                Err(e) => write_message(writer, &Message::Failed((&e).into())),
            },
            Request::Follow { history, after } => {
                let place = (history, after);
                let follower = &handle.follower;
                let sent = copies::send_commits(session, place, &signal, inbox, follower, writer);
                *lock(follower) = None;
                match sent {
                    Ok(event) => {
                        next = Some(event);
                        Ok(())
                    }
                    Err(e) => {
                        shared.log(&format!("connection {id}: a copy cannot follow: {e}"));
                        write_message(writer, &Message::Failed((&e).into()))
                    }
                }
            }
        };
        if next.is_some() {
            continue; // Nothing more to answer.
        }
        if session.engine().is_some_and(|engine| engine.is_stopped()) {
            shared.broken();
            return Ending::told("the server stopped after an internal error");
        }
        {
            let mut activity = lock(activity);
            activity.running = None;
            activity.in_transaction = session.in_transaction();
        }
        // Before Ready: the client may send its next request the moment it reads that.
        answering.store(false, Ordering::SeqCst);
        let ready = Message::Ready {
            in_transaction: session.in_transaction(),
        };
        if let Err(e) = sent.and_then(|()| write_message(writer, &ready)) {
            return Ending::untold(format!("it does not take its answers: {e}"));
        }
    }
}

/// Runs `sql`, sending each statement's result before the next one starts. An error
/// means the client cannot be reached; the statements left do not run then.
fn execute(
    shared: &Shared,
    id: u64,
    session: &mut Session,
    (sql, values): (&str, &[Value]),
    writer: &mut Box<dyn Write + Send>,
) -> io::Result<()> {
    let mut sent = Ok(());
    session.execute_each(sql, values, |result| {
        shared.statements.fetch_add(1, Ordering::Relaxed);
        if let Err(e @ (Error::Stopped(_) | Error::Io(_) | Error::Corrupt(_))) = &result {
            shared.log(&format!("connection {id}: a statement failed: {e}"));
        }
        sent = send_result(result, writer);
        sent.is_ok()
    });
    sent
}

fn send_result(
    result: Result<StatementResult>,
    writer: &mut Box<dyn Write + Send>,
) -> io::Result<()> {
    let message = match result {
        Ok(StatementResult::Rows { columns, rows }) => {
            write_message(writer, &Message::Columns(columns))?;
            let mut part: Vec<Row> = Vec::new();
            let mut size = 0;
            for row in rows {
                size += row.iter().map(size_of_value).sum::<usize>();
                part.push(row);
                if size >= ROWS_MESSAGE {
                    write_message(writer, &Message::Rows(std::mem::take(&mut part)))?;
                    size = 0;
                }
            }
            if !part.is_empty() {
                write_message(writer, &Message::Rows(part))?;
            }
            Message::EndOfRows
        }
        Ok(StatementResult::Affected { count }) => Message::Affected(count),
        Ok(StatementResult::Done { message }) => Message::Done(message),
        Ok(StatementResult::Explain { plan }) => Message::Plan(plan),
        Err(e) => Message::Failed((&e).into()),
    };
    write_message(writer, &message)
}

fn size_of_value(value: &Value) -> usize {
    match value {
        Value::Text(text) | Value::Json(text) => 5 + text.len(),
        Value::Vector(v) => 5 + 4 * v.len(),
        _ => 9,
    }
}
