//! The messages and their bytes. Numbers are little-endian; a text is its length in
//! bytes (4 bytes) and its UTF-8.
//!
//! Decoding trusts nothing: every length is checked against the bytes that are there
//! before anything is reserved, and bytes left over are an error.

use rustdb_catalog::{Row, Value};
use rustdb_common::{Error, Result, PAGE_SIZE};

/// The first bytes of a client's first message.
pub const MAGIC: &[u8; 6] = b"RUSTDB";

/// Goes up with every change that an older client or server would not understand.
pub const PROTOCOL_VERSION: u16 = 4;

/// What a [`Message::Describe`] asks for.
#[derive(Clone, Debug, PartialEq)]
pub enum Describe {
    /// The shell's `.tables`.
    Tables,
    /// The shell's `.schema`, of one table or (empty) of all.
    Schema(String),
}

/// Everything either side can say.
#[derive(Clone, Debug, PartialEq)]
pub enum Message {
    // From the client:
    /// The first message. An empty user means none was given.
    Hello {
        version: u16,
        user: String,
    },
    Password(String),
    /// Run these statements. Answered statement by statement, then with `Ready`.
    Execute(String),
    /// The same, with a value for each `?` in the SQL (version 2).
    ExecuteWith {
        sql: String,
        values: Row,
    },
    /// Stop the request being answered. Has no answer of its own.
    Cancel,
    /// Answered with `Text` or `Failed`, then `Ready`.
    Describe(Describe),
    Bye,
    /// Send every commit after `after`, for as long as the connection lasts; or, if
    /// `history` is 0, a whole copy of the database once (version 4).
    Follow {
        history: u64,
        after: u64,
    },
    /// The follower has the commits up to here on disk. Has no answer.
    Applied(u64),

    // From the server:
    /// The client is let in.
    Welcome {
        version: u16,
        server: String,
        database: String,
    },
    AskPassword,
    /// A SELECT's column names, before its rows.
    Columns(Vec<String>),
    /// Some of its rows.
    Rows(Vec<Row>),
    /// All rows were sent.
    EndOfRows,
    /// INSERT, UPDATE, DELETE.
    Affected(u64),
    /// Any other statement.
    Done(String),
    /// EXPLAIN.
    Plan(String),
    /// The statement failed; those after it did not run.
    Failed(Failure),
    /// The request is answered.
    Ready {
        in_transaction: bool,
    },
    Text(String),
    /// The server closes the connection, and why.
    Closing(String),
    /// Pages of a copy: number and bytes. One can come again; the last one counts.
    Pages(Vec<(u32, Vec<u8>)>),
    /// The copy is complete.
    Copied,
    /// Commits of the history, as `rustdb_storage::Commit` encodes them; one can go on in
    /// the next message.
    Commits(Vec<u8>),
    /// The last commit there is, and the server's clock (milliseconds since 1970). Also
    /// tells that the server lives.
    Position {
        lsn: u64,
        time: u64,
    },
}

/// An [`Error`] on its way through the network: its kind and its text.
#[derive(Clone, Debug, PartialEq)]
pub struct Failure {
    kind: u8,
    text: String,
}

impl From<&Error> for Failure {
    fn from(e: &Error) -> Failure {
        let (kind, text) = match e {
            Error::Io(e) => (1, e.to_string()),
            Error::Corrupt(t) => (2, t.clone()),
            Error::InvalidInput(t) => (3, t.clone()),
            Error::Locked(t) => (4, t.clone()),
            Error::NotImplemented(t) => (5, t.clone()),
            Error::Syntax(t) => (6, t.clone()),
            Error::Constraint(t) => (7, t.clone()),
            Error::Busy(t) => (8, t.clone()),
            Error::Stopped(t) => (9, t.clone()),
            Error::Denied(t) => (10, t.clone()),
            Error::Disconnected(t) => (11, t.clone()),
        };
        Failure { kind, text }
    }
}

impl From<Failure> for Error {
    fn from(f: Failure) -> Error {
        let text = f.text;
        match f.kind {
            1 => Error::Io(std::io::Error::other(text)),
            2 => Error::Corrupt(text),
            4 => Error::Locked(text),
            5 => Error::NotImplemented(text),
            6 => Error::Syntax(text),
            7 => Error::Constraint(text),
            8 => Error::Busy(text),
            9 => Error::Stopped(text),
            10 => Error::Denied(text),
            11 => Error::Disconnected(text),
            _ => Error::InvalidInput(text),
        }
    }
}

const HELLO: u8 = 1;
const PASSWORD: u8 = 2;
const EXECUTE: u8 = 3;
const CANCEL: u8 = 4;
const DESCRIBE: u8 = 5;
const BYE: u8 = 6;
const EXECUTE_WITH: u8 = 7;
const FOLLOW: u8 = 8;
const APPLIED: u8 = 9;
const WELCOME: u8 = 64;
const ASK_PASSWORD: u8 = 65;
const COLUMNS: u8 = 66;
const ROWS: u8 = 67;
const END_OF_ROWS: u8 = 68;
const AFFECTED: u8 = 69;
const DONE: u8 = 70;
const PLAN: u8 = 71;
const FAILED: u8 = 72;
const READY: u8 = 73;
const TEXT: u8 = 74;
const CLOSING: u8 = 75;
const PAGES: u8 = 76;
const COPIED: u8 = 77;
const COMMITS: u8 = 78;
const POSITION: u8 = 79;

const NULL: u8 = 0;
const INTEGER: u8 = 1;
const TEXT_VALUE: u8 = 2;
const FALSE: u8 = 3;
const TRUE: u8 = 4;
const REAL: u8 = 5;
const JSON: u8 = 6;
const VECTOR: u8 = 7;

fn put_text(out: &mut Vec<u8>, text: &str) {
    out.extend((text.len() as u32).to_le_bytes());
    out.extend(text.as_bytes());
}

fn put_value(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Null => out.push(NULL),
        Value::Integer(i) => {
            out.push(INTEGER);
            out.extend(i.to_le_bytes());
        }
        Value::Text(t) => {
            out.push(TEXT_VALUE);
            put_text(out, t);
        }
        Value::Boolean(false) => out.push(FALSE),
        Value::Boolean(true) => out.push(TRUE),
        Value::Real(r) => {
            out.push(REAL);
            out.extend(r.to_le_bytes());
        }
        Value::Json(t) => {
            out.push(JSON);
            put_text(out, t);
        }
        Value::Vector(v) => {
            out.push(VECTOR);
            out.extend((v.len() as u32).to_le_bytes());
            v.iter().for_each(|n| out.extend(n.to_le_bytes()));
        }
    }
}

impl Message {
    /// Appends the message, its kind first, to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        let mut text = |kind: u8, text: &str| {
            out.push(kind);
            put_text(out, text);
        };
        match self {
            Message::Password(t) => text(PASSWORD, t),
            Message::Execute(t) => text(EXECUTE, t),
            Message::Done(t) => text(DONE, t),
            Message::Plan(t) => text(PLAN, t),
            Message::Text(t) => text(TEXT, t),
            Message::Closing(t) => text(CLOSING, t),
            Message::Hello { version, user } => {
                out.push(HELLO);
                out.extend(MAGIC);
                out.extend(version.to_le_bytes());
                put_text(out, user);
            }
            Message::ExecuteWith { sql, values } => {
                out.push(EXECUTE_WITH);
                put_text(out, sql);
                out.extend((values.len() as u32).to_le_bytes());
                for value in values {
                    put_value(out, value);
                }
            }
            Message::Cancel => out.push(CANCEL),
            Message::Describe(what) => {
                out.push(DESCRIBE);
                match what {
                    Describe::Tables => out.push(0),
                    Describe::Schema(table) => {
                        out.push(1);
                        put_text(out, table);
                    }
                }
            }
            Message::Bye => out.push(BYE),
            Message::Follow { history, after } => {
                out.push(FOLLOW);
                out.extend(history.to_le_bytes());
                out.extend(after.to_le_bytes());
            }
            Message::Applied(lsn) => {
                out.push(APPLIED);
                out.extend(lsn.to_le_bytes());
            }
            Message::Pages(pages) => {
                out.push(PAGES);
                out.extend((pages.len() as u32).to_le_bytes());
                for (id, bytes) in pages {
                    out.extend(id.to_le_bytes());
                    out.extend(bytes);
                }
            }
            Message::Copied => out.push(COPIED),
            Message::Commits(bytes) => {
                out.push(COMMITS);
                out.extend(bytes);
            }
            Message::Position { lsn, time } => {
                out.push(POSITION);
                out.extend(lsn.to_le_bytes());
                out.extend(time.to_le_bytes());
            }
            Message::Welcome {
                version,
                server,
                database,
            } => {
                out.push(WELCOME);
                out.extend(version.to_le_bytes());
                put_text(out, server);
                put_text(out, database);
            }
            Message::AskPassword => out.push(ASK_PASSWORD),
            Message::Columns(names) => {
                out.push(COLUMNS);
                out.extend((names.len() as u32).to_le_bytes());
                for name in names {
                    put_text(out, name);
                }
            }
            Message::Rows(rows) => {
                out.push(ROWS);
                out.extend((rows.len() as u32).to_le_bytes());
                for row in rows {
                    out.extend((row.len() as u32).to_le_bytes());
                    for value in row {
                        put_value(out, value);
                    }
                }
            }
            Message::EndOfRows => out.push(END_OF_ROWS),
            Message::Affected(count) => {
                out.push(AFFECTED);
                out.extend(count.to_le_bytes());
            }
            Message::Failed(failure) => {
                out.push(FAILED);
                out.push(failure.kind);
                put_text(out, &failure.text);
            }
            Message::Ready { in_transaction } => {
                out.push(READY);
                out.push(u8::from(*in_transaction));
            }
        }
    }

    /// The message `bytes` hold, all of them.
    pub fn decode(bytes: &[u8]) -> Result<Message> {
        let mut r = Reader(bytes);
        let message = match r.u8()? {
            HELLO => {
                if r.take(MAGIC.len())? != MAGIC {
                    return Err(malformed("this is not a RustDB client"));
                }
                // The rest may differ in another version: do not read it.
                let version = r.u16()?;
                if version != PROTOCOL_VERSION {
                    return Ok(Message::Hello {
                        version,
                        user: String::new(),
                    });
                }
                Message::Hello {
                    version,
                    user: r.text()?,
                }
            }
            PASSWORD => Message::Password(r.text()?),
            EXECUTE => Message::Execute(r.text()?),
            EXECUTE_WITH => {
                let sql = r.text()?;
                let mut values = Row::new();
                for _ in 0..r.u32()? {
                    values.push(r.value()?);
                }
                Message::ExecuteWith { sql, values }
            }
            CANCEL => Message::Cancel,
            DESCRIBE => Message::Describe(match r.u8()? {
                0 => Describe::Tables,
                1 => Describe::Schema(r.text()?),
                other => return Err(malformed(&format!("unknown description {other}"))),
            }),
            BYE => Message::Bye,
            FOLLOW => Message::Follow {
                history: r.u64()?,
                after: r.u64()?,
            },
            APPLIED => Message::Applied(r.u64()?),
            PAGES => {
                let mut pages = Vec::new();
                for _ in 0..r.u32()? {
                    pages.push((r.u32()?, r.take(PAGE_SIZE)?.to_vec()));
                }
                Message::Pages(pages)
            }
            COPIED => Message::Copied,
            COMMITS => {
                let all = r.0.len();
                Message::Commits(r.take(all)?.to_vec())
            }
            POSITION => Message::Position {
                lsn: r.u64()?,
                time: r.u64()?,
            },
            WELCOME => Message::Welcome {
                version: r.u16()?,
                server: r.text()?,
                database: r.text()?,
            },
            ASK_PASSWORD => Message::AskPassword,
            COLUMNS => {
                let mut names = Vec::new();
                for _ in 0..r.u32()? {
                    names.push(r.text()?);
                }
                Message::Columns(names)
            }
            ROWS => {
                let mut rows = Vec::new();
                for _ in 0..r.u32()? {
                    let mut row = Row::new();
                    let width = r.u32()?;
                    if width == 0 {
                        // Would let a few bytes stand for any number of rows.
                        return Err(malformed("a row without columns"));
                    }
                    for _ in 0..width {
                        row.push(r.value()?);
                    }
                    rows.push(row);
                }
                Message::Rows(rows)
            }
            END_OF_ROWS => Message::EndOfRows,
            AFFECTED => Message::Affected(r.u64()?),
            DONE => Message::Done(r.text()?),
            PLAN => Message::Plan(r.text()?),
            FAILED => Message::Failed(Failure {
                kind: r.u8()?,
                text: r.text()?,
            }),
            READY => Message::Ready {
                in_transaction: match r.u8()? {
                    0 => false,
                    1 => true,
                    other => return Err(malformed(&format!("{other} is not a yes or no"))),
                },
            },
            TEXT => Message::Text(r.text()?),
            CLOSING => Message::Closing(r.text()?),
            other => return Err(malformed(&format!("unknown message {other}"))),
        };
        if !r.0.is_empty() {
            return Err(malformed(&format!("{} bytes too many", r.0.len())));
        }
        Ok(message)
    }

    /// The message's name, for messages about messages. Never its content, which may
    /// be a password or private data.
    pub fn name(&self) -> &'static str {
        match self {
            Message::Hello { .. } => "Hello",
            Message::Password(_) => "Password",
            Message::Execute(_) | Message::ExecuteWith { .. } => "Execute",
            Message::Cancel => "Cancel",
            Message::Describe(_) => "Describe",
            Message::Bye => "Bye",
            Message::Follow { .. } => "Follow",
            Message::Applied(_) => "Applied",
            Message::Pages(_) => "Pages",
            Message::Copied => "Copied",
            Message::Commits(_) => "Commits",
            Message::Position { .. } => "Position",
            Message::Welcome { .. } => "Welcome",
            Message::AskPassword => "AskPassword",
            Message::Columns(_) => "Columns",
            Message::Rows(_) => "Rows",
            Message::EndOfRows => "EndOfRows",
            Message::Affected(_) => "Affected",
            Message::Done(_) => "Done",
            Message::Plan(_) => "Plan",
            Message::Failed(_) => "Failed",
            Message::Ready { .. } => "Ready",
            Message::Text(_) => "Text",
            Message::Closing(_) => "Closing",
        }
    }
}

fn malformed(what: &str) -> Error {
    Error::InvalidInput(format!("malformed message: {what}"))
}

/// The bytes not read yet.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.0.len() {
            return Err(malformed("it ends too early"));
        }
        let (taken, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(taken)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut bytes = [0; N];
        bytes.copy_from_slice(self.take(N)?);
        Ok(bytes)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn text(&mut self) -> Result<String> {
        let len = self.u32()? as usize;
        match std::str::from_utf8(self.take(len)?) {
            Ok(text) => Ok(text.to_string()),
            Err(_) => Err(malformed("a text is not UTF-8")),
        }
    }

    fn value(&mut self) -> Result<Value> {
        Ok(match self.u8()? {
            NULL => Value::Null,
            INTEGER => Value::Integer(i64::from_le_bytes(self.array()?)),
            TEXT_VALUE => Value::Text(self.text()?),
            FALSE => Value::Boolean(false),
            TRUE => Value::Boolean(true),
            REAL => Value::real(f64::from_le_bytes(self.array()?))
                .map_err(|_| malformed("a REAL is not a finite number"))?,
            JSON => Value::json(&self.text()?).map_err(|_| malformed("a JSON text is wrong"))?,
            VECTOR => {
                let len = self.u32()? as usize;
                let bytes = self.take(len.checked_mul(4).ok_or_else(|| malformed("too long"))?)?;
                Value::vector(
                    bytes
                        .as_chunks()
                        .0
                        .iter()
                        .map(|b| f32::from_le_bytes(*b))
                        .collect(),
                )
                .map_err(|_| malformed("a VECTOR is wrong"))?
            }
            other => return Err(malformed(&format!("unknown type of value {other}"))),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn samples() -> Vec<Message> {
        let failure = |e: Error| Message::Failed(Failure::from(&e));
        vec![
            Message::Hello {
                version: PROTOCOL_VERSION,
                user: "ada".into(),
            },
            Message::Password("pässword".into()),
            Message::Execute("SELECT 'ü' FROM t;".into()),
            Message::Cancel,
            Message::Describe(Describe::Tables),
            Message::Describe(Describe::Schema("t".into())),
            Message::Bye,
            Message::Welcome {
                version: 1,
                server: "0.0.1".into(),
                database: "company.rdb".into(),
            },
            Message::AskPassword,
            Message::Columns(vec![]),
            Message::Columns(vec!["id".into(), "".into()]),
            Message::Rows(vec![]),
            Message::Rows(vec![
                vec![Value::Integer(i64::MIN), Value::Null],
                vec![Value::Boolean(true), Value::Boolean(false)],
                vec![Value::Text("a\0b\n".into()), Value::Text(String::new())],
                vec![Value::Real(-0.1), Value::Json("{\"a\":[1.5]}".into())],
                vec![Value::Vector(vec![1.5, -0.1]), Value::Real(f64::MIN)],
            ]),
            Message::EndOfRows,
            Message::Affected(u64::MAX),
            Message::Done("created table t".into()),
            Message::Plan("Scan t\n".into()),
            failure(Error::Syntax("1:1: no".into())),
            Message::Ready {
                in_transaction: true,
            },
            Message::Text("t\n".into()),
            Message::Closing("shutting down".into()),
        ]
    }

    fn bytes(m: &Message) -> Vec<u8> {
        let mut out = Vec::new();
        m.encode(&mut out);
        out
    }

    #[test]
    fn every_message_comes_back_as_it_was() {
        for m in samples() {
            assert_eq!(Message::decode(&bytes(&m)).unwrap(), m);
        }
    }

    #[test]
    fn cut_or_longer_messages_are_refused() {
        for m in samples() {
            let good = bytes(&m);
            for n in 0..good.len() {
                assert!(Message::decode(&good[..n]).is_err(), "{m:?} cut at {n}");
            }
            let mut long = good.clone();
            long.push(0);
            assert!(Message::decode(&long).is_err(), "{m:?} with a byte more");
        }
    }

    #[test]
    fn changed_and_random_bytes_never_panic_or_reserve_much() {
        let mut rng = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let samples: Vec<Vec<u8>> = samples().iter().map(bytes).collect();
        for round in 0..200_000 {
            let mut b = if round % 4 == 0 {
                let len = next() as usize % 40;
                (0..len).map(|_| next() as u8).collect()
            } else {
                samples[next() as usize % samples.len()].clone()
            };
            for _ in 0..next() % 4 {
                if !b.is_empty() {
                    let i = next() as usize % b.len();
                    b[i] = next() as u8;
                }
            }
            // What decodes also encodes to the same bytes: nothing is read two ways. Only
            // JSON and -0.0 are written in other ways than their own; once read they are not.
            if let Ok(m) = Message::decode(&b) {
                let other =
                    matches!(m, Message::Hello { version, .. } if version != PROTOCOL_VERSION);
                if !other && bytes(&m) != b {
                    let text = format!("{m:?}");
                    assert!(text.contains("Json(") || text.contains("Real("), "{text}");
                    assert_eq!(Message::decode(&bytes(&m)).unwrap(), m);
                }
            }
        }
        // Huge counts and lengths with nothing behind them.
        for kind in [EXECUTE, COLUMNS, ROWS] {
            let mut b = vec![kind];
            b.extend(u32::MAX.to_le_bytes());
            assert!(Message::decode(&b).is_err());
        }
        let mut b = vec![ROWS];
        b.extend(u32::MAX.to_le_bytes());
        b.extend([0; 400]);
        let err = Message::decode(&b).unwrap_err().to_string();
        assert!(err.contains("a row without columns"), "{err}");
    }

    #[test]
    fn errors_keep_their_kind_and_text() {
        let all = [
            Error::Io(std::io::Error::other("disk")),
            Error::Corrupt("c".into()),
            Error::InvalidInput("i".into()),
            Error::Locked("l".into()),
            Error::NotImplemented("n".into()),
            Error::Syntax("1:2: s".into()),
            Error::Constraint("k".into()),
            Error::Busy("b".into()),
            Error::Stopped("t".into()),
            Error::Denied("d".into()),
            Error::Disconnected("x".into()),
        ];
        for e in all {
            let back = Error::from(Failure::from(&e));
            assert_eq!(back.to_string(), e.to_string());
            assert_eq!(std::mem::discriminant(&back), std::mem::discriminant(&e));
        }
    }

    #[test]
    fn a_hello_of_another_version_is_understood_as_far_as_the_version() {
        let mut b = vec![HELLO];
        b.extend(MAGIC);
        b.extend(9u16.to_le_bytes());
        b.extend(b"something new");
        let m = Message::decode(&b).unwrap();
        assert!(matches!(m, Message::Hello { version: 9, .. }));
        b[1] = b'X';
        let err = Message::decode(&b).unwrap_err().to_string();
        assert!(err.contains("not a RustDB client"), "{err}");
    }
}
