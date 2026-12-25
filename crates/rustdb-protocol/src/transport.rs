//! One network connection, split into a half that reads and a half that writes, so that
//! two threads can use it at the same time.

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How often a waiting read looks whether the connection was closed. On Windows,
/// `shutdown` does not wake a thread that is reading.
const CLOSED_CHECK: Duration = Duration::from_millis(200);

/// A connection. The halves may go to different threads.
pub struct Transport {
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn Write + Send>,
    pub control: Control,
    /// Nobody on the way can read it: encrypted, or it stays on this computer.
    pub private: bool,
}

/// Time limits and closing, from any thread.
#[derive(Clone)]
pub struct Control(Tcp);

impl Transport {
    /// The bytes as they are, not encrypted.
    pub fn plain(stream: TcpStream) -> io::Result<Transport> {
        let private = stream.peer_addr()?.ip().is_loopback();
        let (tcp, control) = Tcp::new(stream)?;
        Ok(Transport {
            reader: Box::new(tcp.clone()),
            writer: Box::new(tcp),
            control,
            private,
        })
    }
}

impl Control {
    /// Reads fail once this moment has passed, however the bytes trickle in; `None` for
    /// no limit.
    pub fn read_until(&self, deadline: Option<Instant>) {
        *lock(&self.0.deadline) = deadline;
    }

    /// Whether something came from the other side, or it closed the connection, that was
    /// not read yet. Only while no other thread reads or writes.
    pub fn has_news(&self) -> bool {
        let stream = &self.0.stream;
        if stream.set_nonblocking(true).is_err() {
            return true;
        }
        let nothing = matches!(stream.peek(&mut [0]), Err(e) if timed_out(&e));
        stream.set_nonblocking(false).is_err() || !nothing
    }

    /// Who is on the other side.
    pub fn peer(&self) -> io::Result<SocketAddr> {
        self.0.stream.peer_addr()
    }

    /// Whether the other side starts an encrypted connection. Waits for its first byte,
    /// and does not take it.
    pub fn wants_encryption(&self) -> io::Result<bool> {
        let mut first = [0];
        let count = self.0.wait(|stream| stream.peek(&mut first))?;
        const TLS_HANDSHAKE: u8 = 22;
        Ok(count == 1 && first[0] == TLS_HANDSHAKE)
    }

    pub(crate) fn tcp(&self) -> Tcp {
        self.0.clone()
    }

    /// A write fails when the other side takes no byte for this long.
    pub fn write_timeout(&self, timeout: Duration) -> io::Result<()> {
        self.0.stream.set_write_timeout(Some(timeout))
    }

    /// Tells the other side that nothing more will come.
    pub fn finish_writing(&self) {
        let _ = self.0.stream.shutdown(Shutdown::Write);
    }

    /// Closes the connection: a read or write waiting in another thread ends.
    pub fn close(&self) {
        self.0.closed.store(true, Ordering::SeqCst);
        let _ = self.0.stream.shutdown(Shutdown::Both);
    }
}

/// Whether a read failed because nothing came in time.
pub(crate) fn timed_out(e: &io::Error) -> bool {
    use io::ErrorKind::{TimedOut, WouldBlock};
    matches!(e.kind(), TimedOut | WouldBlock)
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The connection's own bytes.
#[derive(Clone)]
pub(crate) struct Tcp {
    stream: Arc<TcpStream>,
    deadline: Arc<Mutex<Option<Instant>>>,
    closed: Arc<AtomicBool>,
}

impl Tcp {
    pub(crate) fn new(stream: TcpStream) -> io::Result<(Tcp, Control)> {
        // Answers are written whole: waiting to fill a packet only delays them.
        stream.set_nodelay(true)?;
        let tcp = Tcp {
            stream: Arc::new(stream),
            deadline: Arc::default(),
            closed: Arc::default(),
        };
        Ok((tcp.clone(), Control(tcp)))
    }

    /// Calls `f`, which reads, until it has something, the deadline passes, or the
    /// connection is closed.
    fn wait(&self, mut f: impl FnMut(&mut &TcpStream) -> io::Result<usize>) -> io::Result<usize> {
        loop {
            if self.closed.load(Ordering::SeqCst) {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            let deadline = *lock(&self.deadline);
            let left = deadline.map_or(CLOSED_CHECK, |deadline| {
                deadline.saturating_duration_since(Instant::now())
            });
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            self.stream.set_read_timeout(Some(left.min(CLOSED_CHECK)))?;
            match f(&mut &*self.stream) {
                Err(e) if timed_out(&e) => {}
                other => return other,
            }
        }
    }
}

impl Read for Tcp {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.wait(|stream| stream.read(buf))
    }
}

impl Write for Tcp {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self.stream).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
