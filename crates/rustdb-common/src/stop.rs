//! Stopping a statement while it runs (Phase 9 design note §6): because its user asked,
//! its client is gone, or it ran longer than its time limit.
//!
//! Whoever wants to stop a statement keeps a [`StopSignal`] and calls
//! [`StopSignal::stop`] from any thread. The statement's side has a [`Watch`] and calls
//! [`Watch::check`] in its loops; the check fails with [`Error::Stopped`], and the
//! statement ends like any failed one: undone.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::{Error, Result};

/// How many [`Watch::check`] calls there are for each one that really looks. A call
/// goes with a row read or two rows compared, so this is well under a millisecond.
const EVERY: u32 = 64;

/// A request to stop, shared between threads. Clones are the same signal. It stays
/// set: use a new one for the next statement.
#[derive(Clone, Debug, Default)]
pub struct StopSignal(Arc<AtomicBool>);

impl StopSignal {
    pub fn new() -> StopSignal {
        StopSignal::default()
    }

    pub fn stop(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    /// Fails if the signal is set.
    pub fn check(&self) -> Result<()> {
        if self.is_set() {
            return Err(Error::Stopped("the statement was cancelled".into()));
        }
        Ok(())
    }
}

/// What a running statement looks at to know whether it must stop. The default one
/// never stops it.
#[derive(Clone, Debug, Default)]
pub struct Watch {
    signal: Option<StopSignal>,
    /// When the time is up, and the limit, for the message.
    deadline: Option<(Instant, Duration)>,
    calls: u32,
    /// Look at every call, not only at every 64th (for tests).
    eager: bool,
}

impl Watch {
    /// Watches `signal`, and the clock from now on.
    pub fn new(signal: Option<StopSignal>, limit: Option<Duration>) -> Watch {
        Watch {
            signal,
            // A limit beyond the clock's range is no limit.
            deadline: limit.and_then(|l| Some((Instant::now().checked_add(l)?, l))),
            calls: 0,
            eager: false,
        }
    }

    /// Looks at every call from now on, for tests that need every place.
    pub fn eager(mut self) -> Watch {
        self.eager = true;
        self
    }

    /// Time that does not count towards the limit, because the statement waited.
    pub fn extend(&mut self, waited: Duration) {
        if let Some((deadline, _)) = &mut self.deadline {
            *deadline = deadline.checked_add(waited).unwrap_or(*deadline);
        }
    }

    /// Fails if the statement must stop. Cheap enough to call for every row.
    #[inline]
    pub fn check(&mut self) -> Result<()> {
        self.looked().map(|_| ())
    }

    /// [`Watch::check`], which also says whether this call really looked.
    #[inline]
    pub fn looked(&mut self) -> Result<bool> {
        self.calls = self.calls.wrapping_add(1);
        if self.calls % EVERY != 1 && !self.eager {
            return Ok(false);
        }
        self.check_now()?;
        Ok(true)
    }

    /// [`Watch::check`], looking every time.
    pub fn check_now(&self) -> Result<()> {
        if let Some(signal) = &self.signal {
            signal.check()?;
        }
        match self.deadline {
            Some((deadline, limit)) if Instant::now() >= deadline => Err(Error::Stopped(format!(
                "the statement ran longer than its time limit of {} ms",
                limit.as_millis()
            ))),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_watch_notices_the_signal_and_the_clock() {
        let mut never = Watch::default();
        assert!((0..1000).all(|_| never.check().is_ok()));

        let signal = StopSignal::new();
        let mut watch = Watch::new(Some(signal.clone()), None);
        assert!((0..1000).all(|_| watch.check().is_ok()));
        signal.stop();
        let calls = (0..1000).take_while(|_| watch.check().is_ok()).count();
        assert!(calls < EVERY as usize, "noticed after {calls} calls");
        let err = watch.check_now().unwrap_err();
        assert_eq!(err.to_string(), "stopped: the statement was cancelled");

        let watch = Watch::new(None, Some(Duration::ZERO));
        let err = watch.check_now().unwrap_err();
        assert!(err.to_string().contains("time limit of 0 ms"), "{err}");
        assert!(Watch::new(None, Some(Duration::MAX)).check_now().is_ok());
    }

    #[test]
    fn the_first_check_looks() {
        let signal = StopSignal::new();
        signal.stop();
        assert!(Watch::new(Some(signal), None).check().is_err());
    }
}
