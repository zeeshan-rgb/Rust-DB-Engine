//! `rustdb serve` and `rustdb connect` (Phase 9): their options, and running them.

use std::io::{IsTerminal, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustdb_common::{Error, Result};
use rustdb_execution::Engine;
use rustdb_protocol::{Client, Login, DEFAULT_PORT};
use rustdb_server::{Config, Server};

use crate::shell::{Interrupt, Options, Output, Shell, StdOutput};

pub const SERVE_HELP: &str = "\
Usage: rustdb serve <FILE> [OPTIONS]

Opens FILE and serves it to programs on this computer, until Ctrl+C. Connect with
`rustdb connect`. There are no passwords yet: every user of this computer can read
and change the database while it is served.

Options:
  --port <N>                    Port to listen on (default 4747; 0: any free one)
  --max-connections <N>         Clients at the same time (default 100)
  --statement-timeout <SECONDS> Stop a statement that runs longer (default 30; 0: never)
  --idle-transaction <SECONDS>  Roll back and disconnect a client that is silent this
                                long inside a transaction (default 60; 0: never)
  --max-memory <MB>             Memory for the rows of one statement (default 256)";

pub const CONNECT_HELP: &str = "\
Usage: rustdb connect [ADDRESS]

Opens the SQL shell on a server started with `rustdb serve`. ADDRESS is HOST:PORT, HOST
or :PORT (default 127.0.0.1:4747). Works like `rustdb sql`, piped scripts included.
Ctrl+C stops the running statement.";

/// `rustdb serve FILE ...`.
pub struct Serve {
    pub file: String,
    pub config: Config,
}

fn wrong(what: impl std::fmt::Display) -> Error {
    Error::InvalidInput(what.to_string())
}

impl Serve {
    /// Reads the arguments after `serve`.
    pub fn parse(args: &[String]) -> Result<Serve> {
        let mut config = Config::default();
        let mut file = None;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            if !arg.starts_with("--") {
                if file.replace(arg.clone()).is_some() {
                    return Err(wrong(format!("one FILE only, not also {arg}")));
                }
                continue;
            }
            let mut number = |most: u64| -> Result<u64> {
                let value = args
                    .next()
                    .ok_or_else(|| wrong(format!("{arg} needs a number")))?;
                match value.parse() {
                    Ok(n) if n <= most => Ok(n),
                    _ => Err(wrong(format!(
                        "{arg} needs a number from 0 to {most}, not {value}"
                    ))),
                }
            };
            let seconds = |n: u64| (n > 0).then(|| Duration::from_secs(n));
            const DAY: u64 = 24 * 60 * 60;
            match arg.as_str() {
                "--port" => config.address.set_port(number(65535)? as u16),
                "--max-connections" => config.max_connections = number(100_000)? as usize,
                "--statement-timeout" => config.statement_timeout = seconds(number(DAY)?),
                "--idle-transaction" => config.idle_transaction_timeout = seconds(number(DAY)?),
                "--max-memory" => {
                    let bytes = number(1024 * 1024)? * 1024 * 1024;
                    config.max_memory = Some(usize::try_from(bytes).unwrap_or(usize::MAX));
                }
                _ => return Err(wrong(format!("unknown option {arg}"))),
            }
        }
        Ok(Serve {
            file: file.ok_or_else(|| wrong("serve needs a FILE"))?,
            config,
        })
    }

    /// Serves until Ctrl+C.
    pub fn run(self) -> Result<()> {
        // Counted before anything is open, so that no Ctrl+C is missed.
        let interrupts = Arc::new(AtomicU32::new(0));
        let count = Arc::clone(&interrupts);
        on_interrupt(move || {
            if count.fetch_add(1, Ordering::SeqCst) > 0 {
                // The second one: at once. The next start recovers from the log.
                std::process::exit(130);
            }
        })?;
        if !Path::new(&self.file).exists() {
            return Err(wrong(format!(
                "{} does not exist: create it with `rustdb create {}`",
                self.file, self.file
            )));
        }
        let engine = Engine::open(&self.file)?;
        let mut config = self.config;
        config.log = Arc::new(|line| {
            let _ = writeln!(std::io::stderr().lock(), "{} {line}", utc_now());
        });
        let grace = config.stop_grace;
        let server = Server::start(engine, config)?;
        let mut stdout = std::io::stdout();
        let _ = writeln!(
            stdout,
            "serving {} on {} (this computer only); Ctrl+C stops it",
            self.file,
            server.address()
        );
        let _ = stdout.flush();
        let failed = loop {
            if server.wait_for_failure(Duration::from_millis(200)) {
                break true;
            }
            if interrupts.load(Ordering::SeqCst) > 0 {
                break false;
            }
        };
        if !failed {
            let _ = writeln!(
                std::io::stderr().lock(),
                "stopping: running statements get {} seconds (Ctrl+C again: at once)",
                grace.as_secs()
            );
        }
        let stopped = server.stop();
        if failed {
            return Err(Error::Io(std::io::Error::other(
                "the server stopped after an internal error; start it again",
            )));
        }
        stopped
    }
}

/// `rustdb connect [ADDRESS]`.
#[derive(Debug)]
pub struct Connect {
    pub address: String,
}

impl Connect {
    /// Reads the arguments after `connect`.
    pub fn parse(args: &[String]) -> Result<Connect> {
        let mut address = None;
        for arg in args {
            if arg.starts_with("--") {
                return Err(wrong(format!("unknown option {arg}")));
            }
            if address.replace(arg.as_str()).is_some() {
                return Err(wrong(format!("one ADDRESS only, not also {arg}")));
            }
        }
        Ok(Connect {
            address: full_address(address.unwrap_or("")),
        })
    }

    /// Runs the shell. Returns whether every statement succeeded.
    pub fn run(self) -> Result<bool> {
        let client = Client::connect(&self.address, &Login::default())?;
        let mut out = StdOutput;
        let interactive = std::io::stdin().is_terminal();
        if interactive {
            out.out(&format!(
                "connected to {} on {} (RustDB {})\nType .help for help. Statements end with ';'.\n",
                client.database(),
                self.address,
                client.server_version()
            ));
        }
        run_shell(Shell::new(client, options(interactive)), &mut out)
    }
}

/// How the shell behaves for this input.
pub fn options(interactive: bool) -> Options {
    if interactive {
        Options::INTERACTIVE
    } else {
        Options::SCRIPT
    }
}

/// Runs a shell on standard input, with Ctrl+C stopping the running statement, or the
/// program if none is running.
pub fn run_shell(mut shell: Shell, out: &mut dyn Output) -> Result<bool> {
    let interrupt = Interrupt::default();
    shell.set_interrupt(interrupt.clone());
    on_interrupt(move || {
        if !interrupt.interrupt() {
            // A transaction left open is rolled back by the next open (or the server).
            std::process::exit(130);
        }
    })?;
    let ok = shell.run(std::io::stdin().lock(), out);
    shell.close()?;
    Ok(ok)
}

/// Calls `f`, in a thread of its own, on Ctrl+C and when the system asks the program to
/// end.
fn on_interrupt(f: impl FnMut() + Send + 'static) -> Result<()> {
    ctrlc::set_handler(f).map_err(|e| {
        Error::Io(std::io::Error::other(format!(
            "cannot watch for Ctrl+C: {e}"
        )))
    })
}

/// `HOST:PORT` from what the user typed: either may be missing.
fn full_address(given: &str) -> String {
    let local = IpAddr::from(Ipv4Addr::LOCALHOST);
    if given.is_empty() {
        return SocketAddr::new(local, DEFAULT_PORT).to_string();
    }
    if let Some(port) = given.strip_prefix(':').filter(|p| !p.contains(':')) {
        return format!("{local}:{port}");
    }
    if let Ok(ip) = given.parse::<IpAddr>() {
        return SocketAddr::new(ip, DEFAULT_PORT).to_string(); // `::1` too.
    }
    if given.contains(':') {
        return given.into();
    }
    format!("{given}:{DEFAULT_PORT}")
}

/// `2026-12-25 14:03:07Z`.
pub fn utc_now() -> String {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    utc(since.as_secs())
}

/// Seconds since 1970 as a date and time, in the Gregorian calendar without leap seconds.
fn utc(seconds: u64) -> String {
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    let every = |y: u64, n: u64| y.is_multiple_of(n);
    let leap = |y: u64| (every(y, 4) && !every(y, 100)) || every(y, 400);
    let (mut year, mut day) = (1970, days);
    while day >= 365 + u64::from(leap(year)) {
        day -= 365 + u64::from(leap(year));
        year += 1;
    }
    let mut month = 1;
    for length in [
        31,
        28 + u64::from(leap(year)),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
    ] {
        if day < length {
            break;
        }
        day -= length;
        month += 1;
    }
    format!(
        "{year:04}-{month:02}-{:02} {:02}:{:02}:{:02}Z",
        day + 1,
        rest / 3600,
        rest / 60 % 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn serve_options() {
        let s = Serve::parse(&args(&["a.rdb"])).unwrap();
        assert_eq!(s.file, "a.rdb");
        assert_eq!(s.config.address.to_string(), "127.0.0.1:4747");
        assert_eq!(s.config.statement_timeout, Some(Duration::from_secs(30)));
        let s = Serve::parse(&args(&[
            "--port",
            "0",
            "a.rdb",
            "--statement-timeout",
            "0",
            "--idle-transaction",
            "5",
            "--max-connections",
            "3",
            "--max-memory",
            "2",
        ]))
        .unwrap();
        assert_eq!(s.config.address.port(), 0);
        assert_eq!(s.config.statement_timeout, None);
        assert_eq!(
            s.config.idle_transaction_timeout,
            Some(Duration::from_secs(5))
        );
        assert_eq!(s.config.max_connections, 3);
        assert_eq!(s.config.max_memory, Some(2 * 1024 * 1024));
        for (bad, why) in [
            (&["a.rdb", "b.rdb"][..], "one FILE only"),
            (&[], "needs a FILE"),
            (&["a.rdb", "--port"], "--port needs a number"),
            (&["a.rdb", "--port", "70000"], "0 to 65535, not 70000"),
            (&["a.rdb", "--port", "x"], "not x"),
            (&["a.rdb", "--open"], "unknown option --open"),
        ] {
            let err = Serve::parse(&args(bad)).err().unwrap().to_string();
            assert!(err.contains(why), "{bad:?}: {err}");
        }
    }

    #[test]
    fn addresses() {
        for (given, full) in [
            ("", "127.0.0.1:4747"),
            (":5000", "127.0.0.1:5000"),
            ("localhost", "localhost:4747"),
            ("db.example:99", "db.example:99"),
            ("10.0.0.1", "10.0.0.1:4747"),
            ("::1", "[::1]:4747"),
            ("[::1]:99", "[::1]:99"),
        ] {
            assert_eq!(full_address(given), full);
        }
        assert!(Connect::parse(&args(&["a", "b"])).is_err());
        assert!(Connect::parse(&args(&["--x"])).is_err());
    }

    #[test]
    fn times() {
        for (seconds, text) in [
            (0, "1970-01-01 00:00:00Z"),
            (951_782_399, "2000-02-28 23:59:59Z"),
            (951_782_400, "2000-02-29 00:00:00Z"),
            (978_307_199, "2000-12-31 23:59:59Z"),
            (1_709_251_200, "2024-03-01 00:00:00Z"),
            (4_107_542_400, "2100-03-01 00:00:00Z"),
        ] {
            assert_eq!(utc(seconds), text);
        }
    }
}
