//! Both ends of a copy (docs/phase14/PRODUCTION_DESIGN.md §6): the server that is followed
//! sends its history as it grows; the one that follows repeats it.

use std::io::Write;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustdb_catalog::{BackupReport, IncomingCopy};
use rustdb_common::time::{unix_millis, utc};
use rustdb_common::{Error, Result, StopSignal};
use rustdb_execution::Session;
use rustdb_protocol::{write_message, Client, Control, Login, Message, News};
use rustdb_storage::{FileKind, OsFs};

use crate::connection::Event;
use crate::{lock, Shared};

/// Pages in one message.
const PAGES: usize = 64;
/// Bytes of commits in one message.
const COMMITS: usize = 512 * 1024;
/// How often the server that is followed says where it is.
const HEARTBEAT: Duration = Duration::from_secs(1);
/// How long it waits for a commit before it looks whether it must end.
const LOOK: Duration = Duration::from_millis(100);
/// How long commits may be there without being readable.
const STUCK: Duration = Duration::from_secs(3);
/// How long the one that follows waits before it connects again: the first time, and at
/// most.
const RETRY: (Duration, Duration) = (Duration::from_millis(500), Duration::from_secs(15));

/// The server to follow.
#[derive(Clone)]
pub struct Follow {
    pub address: String,
    pub login: Login,
}

/// What is known of a copy that follows this server.
pub(crate) struct Follower {
    pub(crate) applied: u64,
}

/// What SHOW STATUS on a copy tells about the server it follows.
#[derive(Default)]
pub(crate) struct Followed {
    /// Ends the connection.
    control: Option<Control>,
    /// What went wrong last, while there is no connection.
    trouble: Option<String>,
    /// The other server's last commit.
    lsn: u64,
    /// When this copy last had everything, by the other server's clock.
    complete: Option<u64>,
}

impl Followed {
    pub(crate) fn describe(&self, applied: u64) -> String {
        let state = match (&self.trouble, &self.control) {
            (Some(trouble), _) => format!("not connected ({trouble})"),
            (None, None) => "connecting".into(),
            (None, Some(_)) if applied >= self.lsn => return "up to date".into(),
            (None, Some(_)) => "catching up".into(),
        };
        match self.complete {
            Some(time) => format!("{state}; has everything up to {}", utc(time / 1000)),
            None => state,
        }
    }

    pub(crate) fn close(&self) {
        if let Some(control) = &self.control {
            control.close();
        }
    }
}

/// Makes the new file `path` a copy of the database of another server.
pub fn fetch_copy(path: &Path, from: &Follow) -> Result<BackupReport> {
    let mut client = Client::connect(&from.address, &from.login)?;
    let mut file = IncomingCopy::create(&OsFs, path)?;
    client.fetch_copy(|page| file.write(page))?;
    file.finish()
}

/// Sends the whole database.
pub(crate) fn send_copy(session: &mut Session, writer: &mut Box<dyn Write + Send>) -> Result<()> {
    let mut pages = Vec::with_capacity(PAGES);
    session.send_copy(|page| {
        let id = page.id().0;
        pages.push((id, page.sealed_bytes().to_vec()));
        if pages.len() == PAGES {
            write_message(writer, &Message::Pages(std::mem::take(&mut pages)))?;
        }
        Ok(())
    })?;
    write_message(writer, &Message::Pages(pages))?;
    write_message(writer, &Message::Copied)?;
    Ok(())
}

/// Sends commits until something ends the connection, which is returned; or until they
/// cannot be sent, which is the error.
pub(crate) fn send_commits(
    session: &Session,
    (id, after): (u64, u64),
    signal: &StopSignal,
    inbox: &Receiver<Event>,
    follower: &Mutex<Option<Follower>>,
    writer: &mut Box<dyn Write + Send>,
) -> Result<Event> {
    let history = session.history()?;
    if session.in_transaction() {
        return Err(Error::InvalidInput(
            "a copy cannot follow inside a transaction".into(),
        ));
    }
    if history.id() != id {
        return Err(Error::InvalidInput(
            "the copy is not of this database, or one of the two went its own way since \
             (PROMOTE, restore, compact): make a new copy"
                .into(),
        ));
    }
    if after > history.position().0 {
        return Err(Error::InvalidInput(
            "the copy has changes that this server does not have: make a new copy".into(),
        ));
    }
    let mut reader = history.read_after(after)?;
    *lock(follower) = Some(Follower { applied: after });
    let mut spoke: Option<Instant> = None;
    let mut stuck: Option<Instant> = None;
    let mut bytes = Vec::new();
    loop {
        match inbox.try_recv() {
            Ok(event) => return Ok(event),
            Err(TryRecvError::Disconnected) => return Ok(Event::Left("its reader ended")),
            Err(TryRecvError::Empty) => {}
        }
        signal.check()?;
        while bytes.len() < COMMITS {
            match reader.next()? {
                Some(commit) => commit.encode(&mut bytes),
                None => break,
            }
        }
        let sent = !bytes.is_empty();
        for part in bytes.chunks(COMMITS) {
            write_message(writer, &Message::Commits(part.to_vec()))?;
        }
        bytes.clear();
        let (lsn, _) = history.position();
        if (sent && reader.lsn() >= lsn) || spoke.is_none_or(|at| at.elapsed() >= HEARTBEAT) {
            // Whoever lost the right to this does not go on with it.
            session.history()?;
            let time = unix_millis();
            write_message(writer, &Message::Position { lsn, time })?;
            spoke = Some(Instant::now());
        }
        if history.wait_beyond(reader.lsn(), LOOK).0 <= reader.lsn() || sent {
            stuck = None;
            continue;
        }
        // There is more, but it cannot be read: the disk is full, or the file damaged.
        if stuck.get_or_insert_with(Instant::now).elapsed() >= STUCK {
            return Err(Error::Corrupt(match history.failure() {
                Some(why) => format!("the history cannot be written: {why}"),
                None => format!(
                    "the history is damaged after LSN {}: make a new backup and new copies",
                    reader.lsn()
                ),
            }));
        }
        std::thread::sleep(LOOK);
    }
}

impl Shared {
    /// The thread of a copy: follows the other server, until this one stops or is
    /// promoted.
    pub(crate) fn follow(&self, from: &Follow) {
        let mut wait = RETRY.0;
        let mut told = None;
        while self.is_copy() {
            let mut connected = false;
            let result = self.follow_once(from, &mut connected);
            if connected {
                wait = RETRY.0;
                told = None;
            }
            let Err(e) = result else { return };
            if !self.is_copy() {
                break;
            }
            let trouble = e.to_string();
            {
                let mut followed = lock(&self.followed);
                followed.control = None;
                followed.trouble = Some(trouble.clone());
            }
            if told.as_ref() != Some(&trouble) {
                self.log(&format!("not following {}: {trouble}", from.address));
                told = Some(trouble);
            }
            self.sleep(wait);
            wait = (wait * 2).min(RETRY.1);
        }
        if !self.stopping.load(Ordering::SeqCst) {
            self.log(&format!(
                "follows {} no more: it was promoted",
                from.address
            ));
        }
        let mut followed = lock(&self.followed);
        followed.close();
        followed.control = None;
    }

    /// Whether there still is something to follow for.
    fn is_copy(&self) -> bool {
        !self.stopping.load(Ordering::SeqCst)
            && self
                .engine()
                .is_some_and(|e| !e.is_stopped() && e.facts().kind == FileKind::Copy)
    }

    /// Returns `Ok` when it is over for good.
    fn follow_once(&self, from: &Follow, connected: &mut bool) -> Result<()> {
        let client = Client::connect(&from.address, &from.login)?;
        let control = client.control();
        let Some(facts) = self.engine().map(|engine| engine.facts()) else {
            return Ok(());
        };
        let mut following = client.follow(facts.history_id, facts.last_lsn)?;
        lock(&self.followed).control = Some(control);
        let mut applied = facts.last_lsn;
        loop {
            let news = following.wait()?;
            if !*connected {
                *connected = true;
                lock(&self.followed).trouble = None;
                self.log(&format!("following {}", from.address));
            }
            match news {
                News::Commits(commits) => {
                    // The server does not take the engine away in the middle.
                    let _applying = lock(&self.applying);
                    let Some(engine) = self.engine() else {
                        return Ok(());
                    };
                    let mut connection = engine.connect();
                    connection.set_busy_timeout(Duration::from_secs(600));
                    let result = connection.apply(&commits);
                    if engine.is_stopped() {
                        self.broken();
                    }
                    applied = result?;
                    following.applied(applied)?;
                }
                News::Position { lsn, time } => {
                    let mut followed = lock(&self.followed);
                    followed.lsn = lsn;
                    if applied >= lsn {
                        followed.complete = Some(time);
                    }
                    drop(followed);
                    if !self.is_copy() {
                        return Ok(());
                    }
                }
            }
        }
    }

    fn sleep(&self, time: Duration) {
        let connections = lock(&self.connections);
        let _ = self.changed.wait_timeout_while(connections, time, |c| {
            !c.broken && !self.stopping.load(Ordering::SeqCst)
        });
    }

    /// The thread that deletes old history.
    pub(crate) fn tidy_history(&self, history: &Arc<rustdb_storage::History>) {
        while !self.stopping.load(Ordering::SeqCst) && !lock(&self.connections).broken {
            match history.delete_old(unix_millis()) {
                Ok(0) => {}
                Ok(n) => self.log(&format!("deleted {n} old history files")),
                Err(e) => self.log(&format!("old history could not be deleted: {e}")),
            }
            self.sleep(Duration::from_secs(600));
        }
    }
}
