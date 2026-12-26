//! `rustdb serve` and `rustdb connect` (Phase 9): their options, and running them.

use std::io::{BufRead, IsTerminal, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustdb_common::time::{interval, utc_now};
use rustdb_common::{Error, Result};
use rustdb_execution::{Audit, Engine};
use rustdb_protocol::{Client, Login, TlsClient, TlsServer, DEFAULT_PORT};
use rustdb_server::{fetch_copy, Backups, Config, Follow, Server};
use rustdb_storage::{FileKind, HistoryOptions};
use rustdb_web::{Web, WebConfig, DEFAULT_WEB_PORT};

use crate::shell::{Interrupt, Options, Output, Shell, StdOutput, Target};

pub const SERVE_HELP: &str = "\
Usage: rustdb serve <FILE> [OPTIONS]

Opens FILE and serves it to programs on this computer, until Ctrl+C. Connect with
`rustdb connect`. If the database has no users, every user of this computer can read and
change it while it is served. Make the first one with `rustdb sql <FILE>`:
CREATE USER name PASSWORD 'text' ADMIN;

Options:
  --port <N>                    Port to listen on (default 4747; 0: any free one)
  --max-connections <N>         Clients at the same time (default 100)
  --statement-timeout <SECONDS> Stop a statement that runs longer (default 30; 0: never)
  --idle-transaction <SECONDS>  Roll back and disconnect a client that is silent this
                                long inside a transaction (default 60; 0: never)
  --max-memory <MB>             Memory for the rows of one statement (default 256)
  --audit-log <FILE>            Also append logins, refused statements and changes of
                                users to FILE (they are always shown here)

In the browser (docs/phase12/WEB_GUIDE.md):
  --web-port <N>                Also serve RustDB Studio and the REST API on this port, at
                                the same address and with the same certificate

Backups, while clients go on:
  --backup-dir <DIR>            Folder that BACKUP writes to
  --backup-every <TIME>         Also make a backup this often, by itself: 30m, 24h, 7d
  --keep <N>                    After each of those, delete all but the newest N of the
                                backups named <database>-<date>-<time>.rdb (default: keep
                                all)

History, for restoring to any moment and for copies (docs/phase14/OPERATIONS_GUIDE.md):
  --history <DIR>               Keep every change in files in this folder
  --keep-history <TIME>         Delete them when they are older (default 7d)

Other computers can connect if the database has users and there is a certificate:
  --listen <IP>                 Address to listen on (0.0.0.0: all of this computer's)
  --tls-cert <FILE>             Certificate (PEM). Then every connection is encrypted
  --tls-key <FILE>              Its private key (PEM)";

pub const CONNECT_HELP: &str = "\
Usage: rustdb connect [ADDRESS] [OPTIONS]

Opens the SQL shell on a server started with `rustdb serve`. ADDRESS is HOST:PORT, HOST
or :PORT (default 127.0.0.1:4747). Works like `rustdb sql`, piped scripts included.
Ctrl+C stops the running statement.

Options:
  --user <NAME>           Log in as this user. The password is asked for, unless it is in
                          the environment variable RUSTDB_PASSWORD
  --password-file <FILE>  Read the password from the first line of FILE
  --ca <FILE>             Encrypt, and trust the certificates in FILE (PEM) only
  -c, --command <SQL>     Run SQL and leave, instead of reading statements";

pub const FOLLOW_HELP: &str = "\
Usage: rustdb follow <FILE> --from <ADDRESS> [OPTIONS]

Serves FILE as a copy of the database of another server (started with --history), and keeps
it up to date. If FILE does not exist, the copy is fetched first. Clients can read it.
When the other server is lost for good, PROMOTE (in `rustdb connect`) makes the copy a main
database that can be changed.

Options:
  --from <ADDRESS>        The server to follow: HOST:PORT, HOST or :PORT
  --user <NAME>           An administrator there. The password is asked for, unless it is in
                          the environment variable RUSTDB_PASSWORD
  --password-file <FILE>  Read the password from the first line of FILE
  --ca <FILE>             Encrypt, and trust the certificates in FILE (PEM) only

and those of `rustdb serve` (rustdb serve --help), but not --history.";

pub const STUDIO_HELP: &str = "\
Usage: rustdb studio <FILE> [OPTIONS]

Opens FILE and serves RustDB Studio, to look at it and change it in a browser, until
Ctrl+C. Like `rustdb serve` with --web-port 4748 and --port 0, and takes the same options
(rustdb serve --help).";

/// `rustdb serve FILE ...`.
pub struct Serve {
    pub file: String,
    pub config: Config,
    pub certificate: Option<PathBuf>,
    pub key: Option<PathBuf>,
    pub audit_log: Option<PathBuf>,
    pub web_port: Option<u16>,
    pub history: Option<HistoryOptions>,
}

fn wrong(what: impl std::fmt::Display) -> Error {
    Error::InvalidInput(what.to_string())
}

impl Serve {
    /// Reads the arguments after `serve`.
    pub fn parse(args: &[String]) -> Result<Serve> {
        let mut config = Config::default();
        let mut file = None;
        let (mut certificate, mut key, mut audit_log) = (None, None, None);
        let mut web_port = None;
        let (mut folder, mut every, mut keep) = (None, None, None);
        let (mut history, mut history_keep) = (None, None);
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            if !arg.starts_with("--") {
                if file.replace(arg.clone()).is_some() {
                    return Err(wrong(format!("one FILE only, not also {arg}")));
                }
                continue;
            }
            let mut value = |what: &str| {
                let value = args.next();
                value.ok_or_else(|| wrong(format!("{arg} needs {what}")))
            };
            match arg.as_str() {
                "--listen" => {
                    let ip = value("an IP address")?;
                    let ip = ip
                        .parse()
                        .map_err(|_| wrong(format!("{ip} is not an IP address")))?;
                    config.address.set_ip(ip);
                    continue;
                }
                "--tls-cert" => {
                    certificate = Some(value("a file")?.into());
                    continue;
                }
                "--tls-key" => {
                    key = Some(value("a file")?.into());
                    continue;
                }
                "--audit-log" => {
                    audit_log = Some(value("a file")?.into());
                    continue;
                }
                "--backup-dir" => {
                    folder = Some(PathBuf::from(value("a folder")?));
                    continue;
                }
                "--history" => {
                    history = Some(PathBuf::from(value("a folder")?));
                    continue;
                }
                "--backup-every" | "--keep-history" => {
                    let time = value("a time")?;
                    let time = interval(time).ok_or_else(|| {
                        wrong(format!(
                            "{arg} needs a time like 30m, 24h or 7d, not {time}"
                        ))
                    })?;
                    if arg == "--backup-every" {
                        every = Some(time);
                    } else {
                        history_keep = Some(time);
                    }
                    continue;
                }
                _ => {}
            }
            let mut number = |most: u64| -> Result<u64> {
                let value = value("a number")?;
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
                "--web-port" => web_port = Some(number(65535)? as u16),
                "--max-connections" => config.max_connections = number(100_000)? as usize,
                "--statement-timeout" => config.statement_timeout = seconds(number(DAY)?),
                "--idle-transaction" => config.idle_transaction_timeout = seconds(number(DAY)?),
                "--max-memory" => {
                    let bytes = number(1024 * 1024)? * 1024 * 1024;
                    config.max_memory = Some(usize::try_from(bytes).unwrap_or(usize::MAX));
                }
                "--keep" => match number(1_000_000)? {
                    0 => return Err(wrong("--keep needs at least 1")),
                    n => keep = Some(n as usize),
                },
                _ => return Err(wrong(format!("unknown option {arg}"))),
            }
        }
        if keep.is_some() && every.is_none() {
            return Err(wrong("--keep goes with --backup-every"));
        }
        if every.is_some() && folder.is_none() {
            return Err(wrong("--backup-every needs --backup-dir"));
        }
        if history_keep.is_some() && history.is_none() {
            return Err(wrong("--keep-history goes with --history"));
        }
        let history = history.map(|dir| {
            HistoryOptions::new(
                dir,
                history_keep.unwrap_or(Duration::from_secs(7 * 24 * 60 * 60)),
            )
        });
        config.backups = folder.map(|folder| Backups {
            folder,
            every,
            keep,
        });
        if certificate.is_some() != key.is_some() {
            return Err(wrong("--tls-cert and --tls-key go together"));
        }
        Ok(Serve {
            file: file.ok_or_else(|| wrong("serve needs a FILE"))?,
            config,
            certificate,
            key,
            audit_log,
            web_port,
            history,
        })
    }

    /// The arguments after `follow`: those of a server, and which one it follows.
    pub fn parse_follow(args: &[String]) -> Result<Serve> {
        let (mut own, mut from, mut serve) = (Vec::new(), None, Vec::new());
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let needs = || wrong(format!("{arg} needs a value"));
            match arg.as_str() {
                "--from" => from = Some(args.next().ok_or_else(needs)?.clone()),
                "--user" | "--password-file" | "--ca" => {
                    own.push(arg.clone());
                    own.push(args.next().ok_or_else(needs)?.clone());
                }
                _ => serve.push(arg.clone()),
            }
        }
        own.push(from.ok_or_else(|| wrong("follow needs --from ADDRESS"))?);
        let connect = Connect::parse(&own)?;
        let mut serve = Serve::parse(&serve)?;
        if serve.history.is_some() {
            return Err(wrong(
                "the server that is followed keeps the history, not the copy",
            ));
        }
        serve.config.follow = Some(Follow {
            login: connect.login()?,
            address: connect.address,
        });
        Ok(serve)
    }

    /// Opens the file, or gets it first if it is to be a copy.
    fn open(&self) -> Result<Engine> {
        let path = Path::new(&self.file);
        let say = |line: std::fmt::Arguments| {
            let _ = writeln!(std::io::stderr().lock(), "{line}");
        };
        if let (Some(follow), false) = (&self.config.follow, path.exists()) {
            say(format_args!("fetching a copy from {}", follow.address));
            say(format_args!("{}", fetch_copy(path, follow)?));
        }
        if !path.exists() {
            return Err(wrong(format!(
                "{} does not exist: create it with `rustdb create {}`",
                self.file, self.file
            )));
        }
        let engine = match &self.history {
            Some(history) => Engine::open_with_history(path, history.clone())?,
            None => Engine::open(path)?,
        };
        let copy = engine.facts().kind == FileKind::Copy;
        match (&self.config.follow, copy) {
            (Some(_), false) => {
                return Err(wrong(format!(
                    "{} is not a copy: to make one, give the name of a file that does not exist",
                    self.file
                )))
            }
            (None, true) => say(format_args!(
                "{} is a copy. It is served, but follows no server (rustdb follow), and can only \
                 be read until PROMOTE",
                self.file
            )),
            _ => {}
        }
        Ok(engine)
    }

    /// The arguments after `studio`: a server only the browser needs to find.
    pub fn parse_studio(args: &[String]) -> Result<Serve> {
        let mut serve = Serve::parse(args)?;
        serve.web_port.get_or_insert(DEFAULT_WEB_PORT);
        if !args.iter().any(|a| a == "--port") {
            serve.config.address.set_port(0);
        }
        Ok(serve)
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
        let engine = self.open()?;
        let mut config = self.config;
        if let (Some(certificate), Some(key)) = (&self.certificate, &self.key) {
            config.tls = Some(TlsServer::from_files(certificate, key)?);
        }
        let encrypted = config.tls.is_some();
        config.log = Arc::new(|line| {
            let _ = writeln!(std::io::stderr().lock(), "{} {line}", utc_now());
        });
        config.audit = audit(self.audit_log.as_deref())?;
        let grace = config.stop_grace;
        let web = self.web_port.map(|port| WebConfig {
            address: SocketAddr::new(config.address.ip(), port),
            tls: config.tls.clone(),
            ..WebConfig::default()
        });
        let server = Server::start(engine, config)?;
        let web = match web {
            Some(web) => Some(Web::start(server.connector(), web)?),
            None => None,
        };
        let mut stdout = std::io::stdout();
        let _ = writeln!(
            stdout,
            "serving {} on {} ({}{}); Ctrl+C stops it",
            self.file,
            server.address(),
            if server.address().ip().is_loopback() {
                "this computer only"
            } else {
                "other computers too"
            },
            if encrypted { ", encrypted" } else { "" },
        );
        if let Some(web) = &web {
            let _ = writeln!(stdout, "Studio and REST API: {}", web.url());
        }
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
        if let Some(web) = web {
            web.stop();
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

/// Shows security events on stderr, and appends them to a file.
fn audit(file: Option<&Path>) -> Result<Audit> {
    let file = match file {
        Some(path) => {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .map_err(|e| wrong(format!("cannot write to {}: {e}", path.display())))?;
            Some(Mutex::new(file))
        }
        None => None,
    };
    Ok(Arc::new(move |line| {
        let line = format!("{} audit: {line}\n", utc_now());
        let mut stderr = std::io::stderr().lock();
        let _ = stderr.write_all(line.as_bytes());
        if let Some(file) = &file {
            let mut file = file.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(e) = file.write_all(line.as_bytes()) {
                let _ = writeln!(stderr, "the audit log cannot be written: {e}");
            }
        }
    }))
}

/// `rustdb connect [ADDRESS] ...`.
#[derive(Debug, Default, PartialEq)]
pub struct Connect {
    pub address: String,
    pub user: String,
    pub password_file: Option<PathBuf>,
    pub ca: Option<PathBuf>,
    pub command: Option<String>,
}

impl Connect {
    /// Reads the arguments after `connect`.
    pub fn parse(args: &[String]) -> Result<Connect> {
        let mut address = None;
        let mut connect = Connect::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let mut value = |what: &str| {
                let value = args.next();
                value.ok_or_else(|| wrong(format!("{arg} needs {what}")))
            };
            match arg.as_str() {
                "--user" => connect.user = value("a name")?.clone(),
                "--password-file" => connect.password_file = Some(value("a file")?.into()),
                "-c" | "--command" => connect.command = Some(value("SQL")?.clone()),
                "--ca" => connect.ca = Some(value("a file")?.into()),
                _ if arg.starts_with("--") => {
                    return Err(wrong(format!("unknown option {arg}")));
                }
                _ if address.replace(arg.as_str()).is_some() => {
                    return Err(wrong(format!("one ADDRESS only, not also {arg}")));
                }
                _ => {}
            }
        }
        connect.address = full_address(address.unwrap_or(""));
        Ok(connect)
    }

    fn password(&self) -> Result<Option<String>> {
        if let Some(file) = &self.password_file {
            let text = std::fs::read_to_string(file)
                .map_err(|e| wrong(format!("cannot read {}: {e}", file.display())))?;
            return Ok(Some(text.lines().next().unwrap_or("").to_string()));
        }
        if let Ok(password) = std::env::var("RUSTDB_PASSWORD") {
            return Ok(Some(password));
        }
        if self.user.is_empty() {
            return Ok(None);
        }
        if !std::io::stdin().is_terminal() {
            return Err(wrong(
                "no terminal to ask for the password: use --password-file or RUSTDB_PASSWORD",
            ));
        }
        let password = rpassword::prompt_password(format!("password of {}: ", self.user))?;
        Ok(Some(password))
    }

    fn login(&self) -> Result<Login> {
        Ok(Login {
            user: self.user.clone(),
            password: self.password()?,
            trust: self.ca.as_deref().map(TlsClient::trusting).transpose()?,
        })
    }

    /// Runs the shell. Returns whether every statement succeeded.
    pub fn run(self) -> Result<bool> {
        let login = self.login()?;
        let client = Client::connect(&self.address, &login)?;
        let mut out = StdOutput;
        if let Some(sql) = self.command {
            return run_command(client, &sql, &mut out);
        }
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
pub fn run_shell(shell: Shell, out: &mut dyn Output) -> Result<bool> {
    run_input(shell, std::io::stdin().lock(), out)
}

/// Runs the SQL given with `-c`.
pub fn run_command(target: impl Into<Target>, sql: &str, out: &mut dyn Output) -> Result<bool> {
    run_input(Shell::new(target, Options::SCRIPT), sql.as_bytes(), out)
}

fn run_input(mut shell: Shell, input: impl BufRead, out: &mut dyn Output) -> Result<bool> {
    let interrupt = Interrupt::default();
    shell.set_interrupt(interrupt.clone());
    on_interrupt(move || {
        if !interrupt.interrupt() {
            // A transaction left open is rolled back by the next open (or the server).
            std::process::exit(130);
        }
    })?;
    let ok = shell.run(input, out);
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
        let s = Serve::parse(&args(&[
            "a.rdb",
            "--listen",
            "::",
            "--tls-cert",
            "c",
            "--tls-key",
            "k",
            "--audit-log",
            "l",
        ]))
        .unwrap();
        assert_eq!(s.config.address.to_string(), "[::]:4747");
        let files = [s.certificate, s.key, s.audit_log].map(|f| f.unwrap());
        assert_eq!(files, ["c", "k", "l"].map(PathBuf::from));
        let s = Serve::parse(&args(&[
            "a.rdb",
            "--backup-dir",
            "d",
            "--backup-every",
            "2d",
            "--keep",
            "7",
        ]))
        .unwrap();
        let backups = s.config.backups.unwrap();
        assert_eq!(backups.every, Some(Duration::from_secs(172_800)));
        assert_eq!((backups.folder, backups.keep), ("d".into(), Some(7)));
        for (bad, why) in [
            (&["a.rdb", "--listen", "here"][..], "here is not an IP"),
            (&["a.rdb", "--tls-cert", "c"], "go together"),
            (&["a.rdb", "--audit-log"], "needs a file"),
            (&["a.rdb", "b.rdb"], "one FILE only"),
            (&[], "needs a FILE"),
            (&["a.rdb", "--port"], "--port needs a number"),
            (&["a.rdb", "--port", "70000"], "0 to 65535, not 70000"),
            (&["a.rdb", "--port", "x"], "not x"),
            (&["a.rdb", "--open"], "unknown option --open"),
            (&["a.rdb", "--backup-every", "1h"], "needs --backup-dir"),
            (&["a.rdb", "--backup-dir", "d", "--keep", "2"], "goes with"),
            (&["a.rdb", "--keep", "0"], "at least 1"),
            (&["a.rdb", "--backup-every", "5s"], "30m, 24h or 7d, not 5s"),
            (&["a.rdb", "--backup-every", "0h"], "not 0h"),
            (&["a.rdb", "--backup-every", "é"], "not é"),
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
        assert!(Connect::parse(&args(&["--user"])).is_err());
        let all = ["--ca", "c", "db", "--user", "ann", "--password-file", "p"];
        assert_eq!(
            Connect::parse(&args(&all)).unwrap(),
            Connect {
                address: "db:4747".into(),
                user: "ann".into(),
                password_file: Some("p".into()),
                ca: Some("c".into()),
                command: None,
            }
        );
    }
}
