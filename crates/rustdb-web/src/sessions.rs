//! The sessions of web clients: each is a session of the server, found by its secret token.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustdb_common::Result;
use rustdb_protocol::{Canceller, Client};

use crate::lock;

pub(crate) struct Session {
    /// Locked while a request uses it.
    pub(crate) client: Mutex<Client>,
    canceller: Canceller,
    used: Mutex<Instant>,
}

impl Session {
    pub(crate) fn cancel(&self) {
        self.canceller.cancel();
    }

    pub(crate) fn touch(&self) {
        *lock(&self.used) = Instant::now();
    }
}

pub(crate) struct Sessions {
    by_token: Mutex<HashMap<String, Arc<Session>>>,
    /// A session not used for this long ends.
    pub(crate) idle: Duration,
}

impl Sessions {
    pub(crate) fn new(idle: Duration) -> Sessions {
        Sessions {
            by_token: Mutex::default(),
            idle,
        }
    }

    /// Returns the token: 256 random bits.
    pub(crate) fn add(&self, client: Client) -> Result<(String, Arc<Session>)> {
        let mut secret = [0u8; 32];
        getrandom::fill(&mut secret).map_err(|e| std::io::Error::other(e.to_string()))?;
        let token: String = secret.iter().map(|b| format!("{b:02x}")).collect();
        let session = Arc::new(Session {
            canceller: client.canceller(),
            client: Mutex::new(client),
            used: Mutex::new(Instant::now()),
        });
        lock(&self.by_token).insert(token.clone(), Arc::clone(&session));
        Ok((token, session))
    }

    pub(crate) fn get(&self, token: &str) -> Option<Arc<Session>> {
        lock(&self.by_token).get(token).cloned()
    }

    /// Ends a session, its running statement included.
    pub(crate) fn end(&self, token: &str) -> bool {
        let session = lock(&self.by_token).remove(token);
        if let Some(session) = &session {
            session.cancel();
        }
        session.is_some()
    }

    /// For a session whose connection is gone.
    pub(crate) fn forget(&self, session: &Session) {
        lock(&self.by_token).retain(|_, s| !std::ptr::eq(&**s, session));
    }

    /// Ends the sessions nobody has used for a while.
    pub(crate) fn end_idle(&self) {
        let idle = |s: &Session| {
            // One that is running is not idle.
            s.client.try_lock().is_ok() && lock(&s.used).elapsed() >= self.idle
        };
        let mut gone = Vec::new();
        lock(&self.by_token).retain(|_, s| {
            let ends = idle(s);
            if ends {
                gone.push(Arc::clone(s));
            }
            !ends
        });
        drop(gone); // Says goodbye to the server, outside the lock.
    }

    pub(crate) fn end_all(&self) {
        let all = std::mem::take(&mut *lock(&self.by_token));
        for session in all.values() {
            session.cancel();
        }
    }
}
