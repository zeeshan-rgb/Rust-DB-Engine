//! The long mixed run (Phase 14 design note §7): clients move money on a server that keeps a
//! history, a copy follows it, backups are made, and both programs are killed again and
//! again. In the end everything must agree.
//!
//! It takes a few seconds; `RUSTDB_LONG_RUN=600` makes it ten minutes, and `RUSTDB_SEED`
//! chooses another course.

use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use rustdb_catalog::{Row, Value};
use rustdb_common::time::{unix_millis, utc};
use rustdb_common::Result;
use rustdb_execution::{Session, StatementResult};
use rustdb_protocol::{Client, Login};

const ACCOUNTS: i64 = 40;
const WRITERS: i64 = 3;

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn rustdb(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rustdb"));
    command
        .args(args)
        .current_dir(dir)
        .env_remove("RUSTDB_PASSWORD")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command
}

/// Runs the program to its end, which must be a good one.
fn run(dir: &Path, args: &[&str]) -> String {
    let output = rustdb(dir, args).stderr(Stdio::piped()).output().unwrap();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        text(&output.stderr)
    );
    text(&output.stdout)
}

/// A server program; killed when dropped.
struct Program {
    child: Child,
    port: String,
}

impl Program {
    /// Starts it, again if the port of the one killed before is not free yet.
    fn start(dir: &Path, args: &[&str]) -> Program {
        for _ in 0..200 {
            let mut child = rustdb(dir, args).spawn().unwrap();
            let mut line = String::new();
            let mut stdout = BufReader::new(child.stdout.take().unwrap());
            stdout.read_line(&mut line).unwrap();
            if let Some(port) = line
                .split_once("127.0.0.1:")
                .and_then(|(_, rest)| rest.split_whitespace().next())
            {
                let port = port.to_string();
                return Program { child, port };
            }
            let _ = child.wait();
            thread::sleep(Duration::from_millis(50));
        }
        panic!("{args:?} does not start");
    }

    fn address(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn connect(address: &str) -> Client {
    let start = Instant::now();
    loop {
        match Client::connect(address, &Login::default()) {
            Ok(client) => return client,
            Err(e) => assert!(start.elapsed() < Duration::from_secs(30), "{e}"),
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn all(client: &mut Client, sql: &str) -> Result<Vec<Row>> {
    match client.execute(sql)?.pop().expect("an answer")? {
        StatementResult::Rows { rows, .. } => Ok(rows),
        _ => Ok(Vec::new()),
    }
}

const EVERYTHING: [&str; 2] = [
    "SELECT id, money FROM accounts ORDER BY id",
    "SELECT id, writer, n, note FROM moves ORDER BY id",
];

fn contents(client: &mut Client) -> Vec<Vec<Row>> {
    EVERYTHING.map(|sql| all(client, sql).unwrap()).to_vec()
}

fn contents_of(file: &Path) -> Vec<Vec<Row>> {
    let mut session = Session::new();
    session.open(file).unwrap();
    session.check_tables().unwrap();
    EVERYTHING
        .map(|sql| match session.execute(sql).pop().unwrap().unwrap() {
            StatementResult::Rows { rows, .. } => rows,
            other => panic!("{other:?}"),
        })
        .to_vec()
}

/// Moves money, and notes it, in one transaction; connects again whenever the server is
/// killed. `confirmed` gets the ids of what the server said is done.
fn writer(
    address: String,
    me: i64,
    gate: Arc<RwLock<()>>,
    stop: Arc<AtomicBool>,
    confirmed: Arc<Mutex<Vec<i64>>>,
) {
    let mut rng = Rng(me as u64 * 7919 + 1);
    let mut client = connect(&address);
    let mut n = 0;
    while !stop.load(Ordering::SeqCst) {
        let _open = gate.read().unwrap();
        n += 1;
        let (from, to) = (rng.below(ACCOUNTS as u64), rng.below(ACCOUNTS as u64));
        let amount = rng.below(50);
        let note = "n".repeat(rng.below(300) as usize);
        let id = n * WRITERS + me;
        let sql = format!(
            "BEGIN; UPDATE accounts SET money = money - {amount} WHERE id = {from}; \
             UPDATE accounts SET money = money + {amount} WHERE id = {to}; \
             INSERT INTO moves VALUES ({id}, {me}, {n}, '{note}'); COMMIT"
        );
        match client.execute(&sql) {
            Ok(results) => {
                for result in results {
                    result.unwrap();
                }
                confirmed.lock().unwrap().push(id);
            }
            // Killed: the last one may be there or not.
            Err(_) => client = connect(&address),
        }
    }
}

#[test]
fn everything_agrees_after_a_long_mixed_run() {
    let number = |name: &str| std::env::var(name).ok().and_then(|n| n.parse::<u64>().ok());
    let length = Duration::from_secs(number("RUSTDB_LONG_RUN").unwrap_or(8));
    let seed = number("RUSTDB_SEED").unwrap_or(20_261_226);
    let mut rng = Rng(seed);
    let dir = Dir(std::env::temp_dir().join(format!("rustdb-long-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    std::fs::create_dir_all(dir.0.join("backups")).unwrap();
    let path = &dir.0;
    {
        let mut session = Session::new();
        session.open(path.join("main.rdb")).unwrap();
        let mut sql = String::from(
            "CREATE TABLE accounts (id INTEGER PRIMARY KEY, money INTEGER);
             CREATE TABLE moves (id INTEGER PRIMARY KEY, writer INTEGER, n INTEGER, note TEXT);
             CREATE INDEX by_writer ON moves (writer, n);",
        );
        for id in 0..ACCOUNTS {
            sql += &format!("INSERT INTO accounts VALUES ({id}, 1000);");
        }
        for result in session.execute(&sql) {
            result.unwrap();
        }
        session.close().unwrap();
    }
    let serve = |port: &str| {
        let options = ["--history", "history", "--backup-dir", "backups"];
        let args = [&["serve", "main.rdb", "--port", port][..], &options].concat();
        Program::start(path, &args)
    };
    let mut main = serve("0");
    let (port, address) = (main.port.clone(), main.address());
    let follow = || {
        Program::start(
            path,
            &["follow", "copy.rdb", "--from", &address, "--port", "0"],
        )
    };
    let mut copy = follow();

    let gate = Arc::new(RwLock::new(()));
    let stop = Arc::new(AtomicBool::new(false));
    let confirmed: Vec<_> = (0..WRITERS)
        .map(|_| Arc::new(Mutex::new(Vec::new())))
        .collect();
    let writers: Vec<_> = (0..WRITERS)
        .map(|me| {
            let (address, gate, stop) = (address.clone(), Arc::clone(&gate), Arc::clone(&stop));
            let confirmed = Arc::clone(&confirmed[me as usize]);
            thread::spawn(move || writer(address, me, gate, stop, confirmed))
        })
        .collect();

    let start = Instant::now();
    let (mut kills, mut looks, mut backups) = (0, 0, 0);
    let mut moments: Vec<(u64, Vec<Vec<Row>>)> = Vec::new();
    while start.elapsed() < length || kills < 2 || backups < 1 || moments.is_empty() {
        match rng.below(12) {
            0 => {
                drop(main);
                main = serve(&port);
                kills += 1;
            }
            1 => {
                drop(copy);
                copy = follow();
                kills += 1;
            }
            2 => {
                let mut client = connect(&address);
                all(&mut client, &format!("BACKUP TO 'b{backups}'")).unwrap();
                backups += 1;
            }
            3 if backups > 0 && moments.len() < 5 => {
                let _closed = gate.write().unwrap();
                thread::sleep(Duration::from_millis(5));
                let now = contents(&mut connect(&address));
                moments.push((unix_millis(), now));
                thread::sleep(Duration::from_millis(5));
            }
            n => {
                // The copy may be behind, but never shows half a transaction.
                let mut client = connect(&copy.address());
                let sum = all(&mut client, "SELECT SUM(money) FROM accounts").unwrap();
                assert_eq!(sum, [[Value::Integer(ACCOUNTS * 1000)]], "seed {seed}");
                looks += 1;
                thread::sleep(Duration::from_millis(n * 15));
            }
        }
    }
    stop.store(true, Ordering::SeqCst);
    for writer in writers {
        writer.join().unwrap();
    }

    let mut client = connect(&address);
    let wanted = contents(&mut client);
    let there: HashSet<i64> = wanted[1]
        .iter()
        .map(|row| match row[0] {
            Value::Integer(id) => id,
            ref other => panic!("{other:?}"),
        })
        .collect();
    let mut done = 0;
    for confirmed in &confirmed {
        let confirmed = confirmed.lock().unwrap();
        done += confirmed.len();
        assert!(
            confirmed.iter().all(|id| there.contains(id)),
            "seed {seed}: a move is lost"
        );
    }
    // Each kill can leave one move per writer that is there but was not confirmed.
    assert!(there.len() <= done + kills * WRITERS as usize);
    println!("seed {seed}: {done} moves, {kills} kills, {backups} backups, {looks} looks");

    let since = Instant::now();
    let mut on_copy = connect(&copy.address());
    while contents(&mut on_copy) != wanted {
        assert!(
            since.elapsed() < Duration::from_secs(60),
            "the copy does not catch up"
        );
        thread::sleep(Duration::from_millis(100));
    }
    // From the first backup to the end, and to every moment that was noted.
    let restore = |name: &str, more: &[&str]| {
        let args = ["restore", "backups/b0.rdb", name, "--history", "history"];
        run(path, &[&args[..], more].concat())
    };
    restore("end.rdb", &[]);
    assert!(contents_of(&path.join("end.rdb")) == wanted, "seed {seed}");
    for (n, (time, wanted)) in moments.iter().enumerate() {
        let until = utc(time / 1000).replace('Z', &format!(".{:03}Z", time % 1000));
        let name = format!("m{n}.rdb");
        let said = restore(&name, &["--until", &until]);
        assert!(
            contents_of(&path.join(&name)) == *wanted,
            "seed {seed}, {until}: {said}"
        );
    }

    // The main server is lost; the copy takes over.
    drop(client);
    drop(main);
    assert!(all(&mut on_copy, "PROMOTE").unwrap().is_empty());
    all(&mut on_copy, "INSERT INTO moves VALUES (-1, -1, 0, 'mine')").unwrap();
    drop(on_copy);
    drop(copy);
    let after = contents_of(&path.join("copy.rdb"));
    assert_eq!(after[0], wanted[0]);
    assert_eq!(after[1][1..], wanted[1][..]);
    assert!(contents_of(&path.join("main.rdb")) == wanted);
}
