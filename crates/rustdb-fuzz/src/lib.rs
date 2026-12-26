//! Every reader of RustDB, given bytes that nobody checked (docs/phase14/
//! PRODUCTION_DESIGN.md §7). A target may refuse its input; it must not panic, hang, or
//! leave a database that does not pass its own check.
//!
//! Two programs run the targets: libFuzzer, which looks for input that reaches new code
//! (`fuzz/`, on GitHub), and the test of this crate, which only changes good input at
//! random, but runs everywhere.

pub mod mutate;

use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rustdb_catalog::{Database, Value};
use rustdb_common::json::Json;
use rustdb_common::{Watch, PAGE_SIZE};
use rustdb_execution::{Engine, Session};
use rustdb_protocol::{read_message, write_message, Message, MAX_REPLY};
use rustdb_storage::{
    crc32::checksum, BufferPool, Commit, CopyFile, HistoryOptions, HistoryReader, MemFs, PageId,
};

pub type Target = fn(&[u8]);

/// The targets by name.
pub const TARGETS: [(&str, Target); 7] = [
    ("sql", sql),
    ("protocol", protocol),
    ("web", web),
    ("json", json),
    ("database", database),
    ("log", log),
    ("history", history),
];

const FILE: &str = "f.rdb";
const LOG: &str = "f.rdb-wal";

const TABLES: &str = "
    CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT NOT NULL, height REAL,
                         info JSON, face VECTOR(3), old BOOLEAN);
    CREATE TABLE notes (id INTEGER PRIMARY KEY, person INTEGER, text TEXT);
    CREATE TABLE log (n INTEGER, what TEXT);
    CREATE INDEX by_person ON notes (person);
    CREATE FULLTEXT INDEX words ON notes (text);
    CREATE VIEW tall AS SELECT id, name FROM people WHERE height > 1.8;
    INSERT INTO people VALUES (1, 'Ann', 1.9, '{\"a\": [1, 2]}', '[1, 2, 3]', TRUE),
                              (2, 'Bob', 1.7, NULL, '[0, 1, 0]', FALSE),
                              (3, 'Cy', NULL, '{\"a\": null}', NULL, NULL);";

/// A database with everything in it, and its log with the last commits.
fn sample() -> &'static (Vec<u8>, Vec<u8>, MemFs) {
    static SAMPLE: OnceLock<(Vec<u8>, Vec<u8>, MemFs)> = OnceLock::new();
    SAMPLE.get_or_init(|| {
        let fs = MemFs::new();
        let path = Path::new(FILE);
        let run = |db: Database, sql: &str| {
            let engine = Engine::new(db, path);
            let mut session = Session::connect(&engine);
            for result in session.execute(sql) {
                result.unwrap_or_else(|e| panic!("{sql}: {e}"));
            }
            session.close().unwrap();
            drop(session);
            engine.close().unwrap();
        };
        run(Database::create_in(&fs, path, 64).unwrap(), TABLES);
        let options = HistoryOptions::new("h", Duration::from_secs(1000));
        // A backup from here is what the history is applied to.
        let mut db = Database::open_with_history(&fs, path, options.clone()).unwrap();
        db.close().unwrap();
        let mut pool = BufferPool::open_in(&fs, path, 64).unwrap();
        let mut copy = CopyFile::create(&fs, Path::new("b.rdb")).unwrap();
        for n in 1..pool.committed_page_count() {
            copy.write(&mut pool.copy_page(PageId(n)).unwrap()).unwrap();
        }
        copy.write(&mut pool.copy_header(1).unwrap()).unwrap();
        copy.finish().unwrap();
        pool.close().unwrap();
        db = Database::open_with_history(&fs, path, options).unwrap();
        for n in 0..40 {
            let text = Value::from(format!("note {n} {}", "word ".repeat(n * 5)).as_str());
            let n = Value::Integer(n as i64);
            db.insert("notes", vec![n.clone(), n, text]).unwrap();
        }
        // As a crash leaves it: the last commits are in the log only.
        let (file, log) = (fs.read(FILE).unwrap(), fs.read(LOG).unwrap());
        assert!(log.len() > 100_000);
        (file, log, fs)
    })
}

/// Seeds for the target called `name`: good input to begin with.
pub fn seeds(name: &str) -> Vec<Vec<u8>> {
    let messages = || {
        let text = || "some text".to_string();
        [
            Message::Hello {
                version: rustdb_protocol::PROTOCOL_VERSION,
                user: text(),
            },
            Message::Password(text()),
            Message::Execute("SELECT 1".into()),
            Message::ExecuteWith {
                sql: text(),
                values: vec![
                    Value::Null,
                    Value::Integer(-5),
                    Value::Boolean(true),
                    Value::Real(1.5),
                    Value::from("x"),
                    Value::Vector(vec![1.0, 2.0]),
                    Value::Json("{}".into()),
                ],
            },
            Message::Follow {
                history: 7,
                after: 9,
            },
            Message::Applied(3),
            Message::Columns(vec![text(), text()]),
            Message::Rows(vec![vec![Value::Null, Value::Integer(1)]; 3]),
            Message::Pages(vec![(1, vec![7; PAGE_SIZE]); 2]),
            Message::Commits(vec![1, 2, 3]),
            Message::Position { lsn: 1, time: 2 },
        ]
        .map(|message| {
            let mut bytes = Vec::new();
            write_message(&mut bytes, &message).unwrap();
            bytes
        })
        .to_vec()
    };
    let texts = |all: &[&str]| all.iter().map(|t| t.as_bytes().to_vec()).collect();
    match name {
        "sql" => texts(&SQL),
        "protocol" => messages(),
        "web" => texts(&[
            "GET / HTTP/1.1\r\nHost: x\r\n\r\nPOST /api/v1/query HTTP/1.1\r\nhost: localhost:1\r\n\
             content-type: application/json\r\nContent-Length: 14\r\n\r\n{\"sql\": \"x\"} ",
            "DELETE /api/v1/session?x=1 HTTP/1.1\r\nHost: [::1]:80\r\nConnection: close\r\n\
             Authorization: Bearer abc\r\nOrigin: http://x\r\nContent-Length: 0\r\n\r\n",
        ]),
        "json" => texts(&[
            r#"{"a": [1, -2.5e10, true, false, null, "x\u00e9\n\ud83d\ude00"], "b": {"c": {}}}"#,
            "[[[[[[1]]]]], 0.1, 1E+3, \"\\\\\"]",
        ]),
        // Changes to the sample: see `patched`.
        "database" => vec![vec![0; 6], vec![1, 0, 24, 0, 1, 255, 2, 0, 30, 0, 1, 9]],
        "log" => vec![vec![0; 6], sample().1[..9000].to_vec()],
        "history" => vec![history_bytes()],
        _ => Vec::new(),
    }
}

/// Runs on a copy of the sample database. What is left must be sound.
pub fn sql(data: &[u8]) {
    let text = String::from_utf8_lossy(data);
    let Ok(statements) = rustdb_sql::parse(&text) else {
        return;
    };
    // What a statement prints as is the same statement.
    for statement in &statements {
        let printed = statement.to_string();
        match rustdb_sql::parse(&printed) {
            Ok(again) => assert_eq!(again[0].to_string(), printed),
            // Passwords are not printed, for example.
            Err(e) => assert!(printed.contains("PASSWORD"), "{printed}: {e}"),
        }
    }
    let fs = MemFs::new();
    fs.write(FILE, sample().0.clone());
    fs.write(LOG, sample().1.clone());
    let engine = Engine::new(
        open(&fs, FILE).expect("the sample is sound"),
        Path::new(FILE),
    );
    let mut session = Session::connect(&engine);
    session.set_remote(); // No files.
    session.set_time_limit(Some(Duration::from_millis(500)));
    session.set_max_memory(Some(16 * 1024 * 1024));
    session.execute(&text);
    drop(session);
    drop(engine);
    let mut db = open(&fs, FILE).expect("it opens again");
    db.check_tables().expect("it is still sound");
}

pub fn protocol(data: &[u8]) {
    let mut stream = data;
    while let Ok(message) = read_message(&mut stream, MAX_REPLY) {
        let mut bytes = Vec::new();
        message.encode(&mut bytes);
        let mut again = Vec::new();
        match Message::decode(&bytes) {
            Ok(message) => message.encode(&mut again),
            Err(e) => panic!("{} cannot be read again: {e}", message.name()),
        }
        assert_eq!(bytes, again);
    }
}

pub fn web(data: &[u8]) {
    rustdb_web::read_requests(data.to_vec());
}

pub fn json(data: &[u8]) {
    if let Ok(json) = Json::parse(&String::from_utf8_lossy(data)) {
        let printed = json.to_string();
        let again = Json::parse(&printed).expect("what was printed is JSON");
        assert_eq!(again.to_string(), printed);
    }
}

/// The sample file with changes, each six bytes: page (2), place (2), how many bytes (1),
/// and the value (1) that is added to them. Checksums are made right again: this is what
/// somebody who means harm, or a mistake in RustDB itself, could write.
fn patched(data: &[u8]) -> Vec<u8> {
    let mut file = sample().0.clone();
    let pages = file.len() / PAGE_SIZE;
    for change in data.as_chunks::<6>().0.iter().take(200) {
        let two = |at: usize| usize::from(u16::from_le_bytes([change[at], change[at + 1]]));
        let page = two(0) % pages;
        let place = 4 + two(2) % (PAGE_SIZE - 4);
        let end = (place + 1 + usize::from(change[4] % 16)).min(PAGE_SIZE);
        for byte in &mut file[page * PAGE_SIZE..][place..end] {
            *byte = byte.wrapping_add(change[5]);
        }
    }
    for page in file.as_chunks_mut::<PAGE_SIZE>().0 {
        page[..4].fill(0);
        let sum = checksum(page);
        page[..4].copy_from_slice(&sum.to_le_bytes());
    }
    file
}

pub fn database(data: &[u8]) {
    let fs = MemFs::new();
    fs.write(FILE, patched(data));
    use_all(&fs);
    // With its log, if that still belongs to it.
    let fs = MemFs::new();
    fs.write(FILE, patched(data));
    fs.write(LOG, sample().1.clone());
    use_all(&fs);
}

/// The first four bytes say where the rest goes into the log; the checksums stay wrong,
/// unless the fuzzer finds the right ones.
pub fn log(data: &[u8]) {
    let mut bytes = sample().1.clone();
    if let Some((place, rest)) = data.split_first_chunk::<4>() {
        let place = u32::from_le_bytes(*place) as usize % bytes.len();
        bytes.truncate(place.max(rest.len()));
        let from = place.min(bytes.len() - rest.len().min(bytes.len()));
        bytes.splice(
            from..(from + rest.len()).min(bytes.len()),
            rest.iter().copied(),
        );
    }
    let fs = MemFs::new();
    fs.write(FILE, sample().0.clone());
    fs.write(LOG, bytes);
    use_all(&fs);
}

fn history_bytes() -> Vec<u8> {
    use rustdb_storage::FileSystem;
    let fs = &sample().2;
    let file = fs.list(Path::new("h")).unwrap().remove(0);
    fs.read(file).unwrap()
}

/// `data` is the history file. Its commits are repeated on the backup.
pub fn history(data: &[u8]) {
    if let Ok(Some((commit, len))) = Commit::decode(data.get(64..).unwrap_or(data)) {
        let mut bytes = Vec::new();
        commit.encode(&mut bytes);
        assert_eq!(bytes.len(), len);
    }
    use rustdb_storage::FileSystem;
    let fs = MemFs::new();
    let name = sample().2.list(Path::new("h")).unwrap().remove(0);
    fs.write(&name, data.to_vec());
    fs.write(FILE, sample().2.read("b.rdb").unwrap());
    let mut db = open(&fs, FILE).expect("the backup is sound");
    let (id, lsn) = (db.header().history_id, db.facts().last_lsn);
    let Ok(mut reader) = HistoryReader::new(Arc::new(fs.clone()), Path::new("h"), id, lsn) else {
        return;
    };
    while let Ok(Some(commit)) = reader.next() {
        if db.apply(&commit).is_err() {
            break;
        }
    }
    drop(db);
    use_all(&fs);
}

fn open(fs: &MemFs, name: &str) -> rustdb_common::Result<Database> {
    Database::open_in(fs, Path::new(name), 64)
}

/// Looks at everything in the file and changes some of it, as far as it goes.
fn use_all(fs: &MemFs) {
    if let Ok(mut db) = Database::open_read_only_in(fs, Path::new(FILE), 64) {
        db.set_watch(Watch::new(None, Some(Duration::from_secs(2))));
        let _ = db.check_tables();
        let _ = db.dump(&mut Vec::new());
    }
    let Ok(db) = open(fs, FILE) else { return };
    let engine = Engine::new(db, Path::new(FILE));
    let mut session = Session::connect(&engine);
    session.set_time_limit(Some(Duration::from_millis(500)));
    session.set_max_memory(Some(16 * 1024 * 1024));
    // Making a password hash takes longer than all the rest.
    for sql in SQL.iter().filter(|sql| !sql.contains("PASSWORD")) {
        session.execute(sql);
    }
    let _ = session.check_tables();
}

/// Statements of every kind, on the tables of the sample.
const SQL: [&str; 36] = [
    "SELECT * FROM people",
    "SELECT * FROM notes ORDER BY id DESC LIMIT 3",
    "SELECT text FROM notes WHERE id = 7 OR person >= 3 AND person < 9",
    "SELECT p.name, COUNT(*) AS n, MAX(LENGTH(n.text)) AS longest FROM people p LEFT JOIN \
     notes n ON n.person = p.id GROUP BY p.name HAVING COUNT(*) > 0 ORDER BY n, name",
    "SELECT name FROM people WHERE id IN (SELECT person FROM notes WHERE MATCH(text, 'word'))",
    "SELECT id, MATCH_SCORE(text, 'note 3') AS s FROM notes WHERE MATCH(text, 'no*') ORDER BY s",
    "SELECT id, COSINE_DISTANCE(face, '[1, 0, 0]') AS d FROM people ORDER BY d LIMIT 2",
    "SELECT JSON_TEXT(info, '$.a[0]'), CAST(height AS INTEGER), CONCAT(UPPER(name), 'x', id) \
     FROM people",
    "SELECT JSON_LENGTH(info, '$.a'), ROUND(height * 1.5, 1), ABS(-id), LOWER(name) FROM people",
    "SELECT id / 0 FROM people WHERE NOT (id = 3) OR info IS NULL",
    "SELECT id + 1, -id * 3 - height FROM people WHERE height IS NOT NULL AND old <> FALSE",
    "SELECT COUNT(*), SUM(id), AVG(height), MIN(name), MAX(text) FROM people CROSS JOIN notes",
    "SELECT person, COUNT(*) AS n FROM notes GROUP BY person ORDER BY n DESC LIMIT 5",
    "SELECT person + 1 AS p, SUM(LENGTH(text)) FROM notes WHERE id > 5 GROUP BY person",
    "SELECT name FROM people p WHERE EXISTS (SELECT 1 FROM notes n WHERE n.person = p.id)",
    "SELECT name, (SELECT text FROM notes n WHERE n.id = p.id) AS t FROM people p",
    "SELECT a.id, b.id FROM notes a JOIN notes b ON a.person = b.id + 1 AND a.id < 9",
    "SELECT a.id, t.name FROM notes a INNER JOIN tall t ON a.person = t.id CROSS JOIN log",
    "SELECT * FROM tall WHERE id = 1",
    "SELECT id FROM notes WHERE id IN (1, 2, NULL, 9223372036854775807) OR id NOT IN (3, 4)",
    "EXPLAIN SELECT * FROM notes WHERE person = 5 ORDER BY person",
    "ANALYZE; SELECT text FROM notes WHERE person > 38 ORDER BY person, id",
    "UPDATE notes SET text = CONCAT(text, ' more'), person = person + 1 WHERE person < 20",
    "UPDATE people SET id = id + 1; UPDATE people SET face = '[4, 5, 6]', info = '[1]'",
    "INSERT INTO notes VALUES (1000, 5, 'new words'), (1001, NULL, NULL)",
    "INSERT INTO people (id, name, height) VALUES (77, 'x', 1e-3), (78, '', -5)",
    "BEGIN; DELETE FROM notes WHERE id > 30; INSERT INTO notes VALUES (1, 1, 'x'); ROLLBACK",
    "BEGIN; DELETE FROM notes WHERE id < 10; INSERT INTO log VALUES (1, 'x'); COMMIT",
    "CREATE TABLE more (a INTEGER NOT NULL, b TEXT); INSERT INTO more VALUES (1, 'a'); \
     CREATE UNIQUE INDEX u ON more (a, b); SELECT * FROM more WHERE a = 1; DROP INDEX u",
    "CREATE TRIGGER t AFTER INSERT ON notes WHEN new.id > 5 DO INSERT INTO log VALUES \
     (new.id, new.text); INSERT INTO notes VALUES (2000, 1, 'z'); DROP TRIGGER t",
    "CREATE TRIGGER r AFTER UPDATE ON notes WHEN old.id = 1 DO RAISE 'no'; UPDATE notes SET \
     text = NULL",
    "CREATE FUNCTION twice(x INTEGER) RETURNS INTEGER AS x * 2; SELECT twice(id) FROM people",
    "CREATE VIEW v AS SELECT person, COUNT(*) AS n FROM notes GROUP BY person; SELECT * FROM v",
    "CREATE USER ann PASSWORD 'long enough' ADMIN; GRANT SELECT ON notes TO ann; SHOW GRANTS",
    "SHOW TABLES; SHOW COLUMNS FROM people; SHOW INDEXES FROM notes; SHOW VIEWS; SHOW STATUS",
    "REINDEX people; REINDEX notes; DROP VIEW tall; DROP TABLE notes; DROP TABLE people",
];
