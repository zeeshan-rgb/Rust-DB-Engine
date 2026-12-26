//! RustDB for Rust programs (Phase 12): the same [`Connection`] for a database file opened
//! by the program itself and for a server (`rustdb serve`).
//!
//! ```
//! use rustdb_client::{values, Connection};
//!
//! # fn main() -> rustdb_client::Result<()> {
//! # let file = std::env::temp_dir().join(format!("rustdb-doc-{}.rdb", std::process::id()));
//! let mut db = Connection::open(&file)?; // or Connection::connect("127.0.0.1:4747")?
//! db.execute("CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT)", &[])?;
//!
//! // Values go where the question marks are. Never paste them into the SQL yourself.
//! db.execute("INSERT INTO people VALUES (?, ?)", values![1, "O'Brien"])?;
//!
//! for row in db.query("SELECT id, name FROM people WHERE id < ?", values![10])? {
//!     let (id, name): (i64, Option<String>) = (row.get("id")?, row.get("name")?);
//!     println!("{id}: {name:?}");
//! }
//!
//! db.transaction(|db| {
//!     db.execute("UPDATE people SET id = id + 1", &[])?;
//!     db.execute("DELETE FROM people WHERE id > ?", values![100])
//! })?; // Saved together, or, after an error, not at all.
//! # db.close()?;
//! # let _ = std::fs::remove_file(&file);
//! # let _ = std::fs::remove_file(file.with_extension("rdb-wal"));
//! # Ok(())
//! # }
//! ```

use std::path::Path;
use std::sync::Arc;

use rustdb_execution::{Session, StatementResult};
use rustdb_protocol::Client;

pub use rustdb_catalog::Value;
pub use rustdb_common::{Error, Result};
pub use rustdb_protocol::{Login, TlsClient};

/// The values for the question marks of a statement: `values![1, "text", None::<i64>]`.
#[macro_export]
macro_rules! values {
    ($($value:expr),* $(,)?) => {
        &[$($crate::ToValue::to_value($value)),*] as &[$crate::Value]
    };
}

/// What can be given for a question mark.
pub trait ToValue {
    fn to_value(self) -> Value;
}

impl ToValue for Value {
    fn to_value(self) -> Value {
        self
    }
}

impl ToValue for &str {
    fn to_value(self) -> Value {
        Value::Text(self.into())
    }
}

impl ToValue for String {
    fn to_value(self) -> Value {
        Value::Text(self)
    }
}

impl ToValue for &String {
    fn to_value(self) -> Value {
        Value::Text(self.clone())
    }
}

impl ToValue for bool {
    fn to_value(self) -> Value {
        Value::Boolean(self)
    }
}

/// NaN and infinity are refused when the statement runs.
impl ToValue for f64 {
    fn to_value(self) -> Value {
        Value::Real(self)
    }
}

impl ToValue for f32 {
    fn to_value(self) -> Value {
        Value::Real(self.into())
    }
}

/// A VECTOR.
impl ToValue for Vec<f32> {
    fn to_value(self) -> Value {
        Value::Vector(self)
    }
}

impl ToValue for &[f32] {
    fn to_value(self) -> Value {
        Value::Vector(self.to_vec())
    }
}

macro_rules! integers {
    ($($t:ty),*) => {$(
        impl ToValue for $t {
            fn to_value(self) -> Value {
                Value::Integer(self.into())
            }
        }
    )*};
}
integers!(i8, i16, i32, i64, u8, u16, u32);

impl<T: ToValue> ToValue for Option<T> {
    fn to_value(self) -> Value {
        self.map_or(Value::Null, T::to_value)
    }
}

/// What a value of a row can be read as. NULL is read as `Option`.
pub trait FromValue: Sized {
    /// `None` if the value is of another type, or out of range.
    fn from_value(value: &Value) -> Option<Self>;
}

impl FromValue for Value {
    fn from_value(value: &Value) -> Option<Value> {
        Some(value.clone())
    }
}

impl FromValue for String {
    fn from_value(value: &Value) -> Option<String> {
        match value {
            // JSON is read as its text.
            Value::Text(text) | Value::Json(text) => Some(text.clone()),
            _ => None,
        }
    }
}

/// From a REAL, or an INTEGER that is exact as one.
impl FromValue for f64 {
    fn from_value(value: &Value) -> Option<f64> {
        match value {
            Value::Real(r) => Some(*r),
            Value::Integer(i) if i.unsigned_abs() <= 1 << 53 => Some(*i as f64),
            _ => None,
        }
    }
}

impl FromValue for Vec<f32> {
    fn from_value(value: &Value) -> Option<Vec<f32>> {
        match value {
            Value::Vector(v) => Some(v.clone()),
            _ => None,
        }
    }
}

impl FromValue for bool {
    fn from_value(value: &Value) -> Option<bool> {
        match value {
            Value::Boolean(b) => Some(*b),
            _ => None,
        }
    }
}

macro_rules! from_integers {
    ($($t:ty),*) => {$(
        impl FromValue for $t {
            fn from_value(value: &Value) -> Option<$t> {
                match value {
                    Value::Integer(i) => (*i).try_into().ok(),
                    _ => None,
                }
            }
        }
    )*};
}
from_integers!(i8, i16, i32, i64, u8, u16, u32, u64, usize);

impl<T: FromValue> FromValue for Option<T> {
    fn from_value(value: &Value) -> Option<Option<T>> {
        match value {
            Value::Null => Some(None),
            value => T::from_value(value).map(Some),
        }
    }
}

/// One row of a result.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    columns: Arc<[String]>,
    values: Vec<Value>,
}

impl Row {
    /// The value of a column, by its name.
    pub fn get<T: FromValue>(&self, column: &str) -> Result<T> {
        let mut found = self
            .columns
            .iter()
            .enumerate()
            .filter(|(_, c)| *c == column);
        match (found.next(), found.next()) {
            (Some((i, _)), None) => self.at(i),
            (None, _) => Err(Error::InvalidInput(format!(
                "the result has no column {column}, but {}",
                self.columns.join(", ")
            ))),
            _ => Err(Error::InvalidInput(format!(
                "the result has several columns {column}: name them with AS"
            ))),
        }
    }

    /// The value of a column, by its place, from 0.
    pub fn at<T: FromValue>(&self, index: usize) -> Result<T> {
        let value = self.values.get(index).ok_or_else(|| {
            Error::InvalidInput(format!("the result has no column number {index}"))
        })?;
        T::from_value(value).ok_or_else(|| {
            let kind = match value {
                Value::Null => "NULL (read it as an Option)",
                Value::Integer(_) => "an INTEGER",
                Value::Text(_) => "a TEXT",
                Value::Boolean(_) => "a BOOLEAN",
                Value::Real(_) => "a REAL",
                Value::Json(_) => "a JSON value",
                Value::Vector(_) => "a VECTOR",
            };
            Error::InvalidInput(format!(
                "column {} holds {kind}, which does not fit {}",
                self.columns[index],
                std::any::type_name::<T>()
            ))
        })
    }

    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    pub fn values(&self) -> &[Value] {
        &self.values
    }
}

/// An open database file, or a session on a server.
pub struct Connection(Inner);

enum Inner {
    File(Box<Session>),
    Server(Box<Client>),
}

impl Connection {
    /// Opens a database file in this program, and creates it if it does not exist. No
    /// other program can use it meanwhile.
    pub fn open(path: impl AsRef<Path>) -> Result<Connection> {
        let mut session = Session::new();
        session.open(path)?;
        Ok(Connection(Inner::File(Box::new(session))))
    }

    /// Connects to a server without users, at `host:port`.
    pub fn connect(address: &str) -> Result<Connection> {
        Connection::log_in(address, &Login::default())
    }

    /// Connects to a server as a user, encrypted if `login.trust` is set.
    pub fn log_in(address: &str, login: &Login) -> Result<Connection> {
        let client = Client::connect(address, login)?;
        Ok(Connection(Inner::Server(Box::new(client))))
    }

    /// Runs one or more statements and returns how many rows they changed. Stops at the
    /// first that fails.
    pub fn execute(&mut self, sql: &str, values: &[Value]) -> Result<u64> {
        let mut changed = 0;
        for result in self.run(sql, values)? {
            if let StatementResult::Affected { count } = result? {
                changed += count;
            }
        }
        Ok(changed)
    }

    /// Runs a statement that gives rows.
    pub fn query(&mut self, sql: &str, values: &[Value]) -> Result<Vec<Row>> {
        let mut last = None;
        for result in self.run(sql, values)? {
            last = Some(result?);
        }
        let Some(StatementResult::Rows { columns, rows }) = last else {
            return Err(Error::InvalidInput("the statement gives no rows".into()));
        };
        let columns: Arc<[String]> = columns.into();
        let row = |values| Row {
            columns: Arc::clone(&columns),
            values,
        };
        Ok(rows.into_iter().map(row).collect())
    }

    /// The first row, if there is one.
    pub fn query_first(&mut self, sql: &str, values: &[Value]) -> Result<Option<Row>> {
        Ok(self.query(sql, values)?.into_iter().next())
    }

    /// Runs `f` inside a transaction: saved when it succeeds, rolled back when it fails.
    pub fn transaction<T>(&mut self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        self.execute("BEGIN", &[])?;
        let result = f(self).and_then(|value| self.execute("COMMIT", &[]).map(|_| value));
        if result.is_err() && self.in_transaction() {
            // The first error says more than one of this would.
            let _ = self.execute("ROLLBACK", &[]);
        }
        result
    }

    pub fn in_transaction(&self) -> bool {
        match &self.0 {
            Inner::File(session) => session.in_transaction(),
            Inner::Server(client) => client.in_transaction(),
        }
    }

    /// Closes the file or the connection; an open transaction is rolled back. Dropping
    /// does the same, but cannot tell about an error.
    pub fn close(self) -> Result<()> {
        match self.0 {
            Inner::File(mut session) => session.close(),
            Inner::Server(_) => Ok(()),
        }
    }

    fn run(&mut self, sql: &str, values: &[Value]) -> Result<Vec<Result<StatementResult>>> {
        // A server would take these for a broken message.
        for value in values {
            match value {
                Value::Real(r) => Value::real(*r).map(|_| ())?,
                Value::Json(text) => Value::json(text).map(|_| ())?,
                Value::Vector(v) => Value::vector(v.clone()).map(|_| ())?,
                _ => {}
            }
        }
        match &mut self.0 {
            Inner::File(session) => Ok(session.execute_with(sql, values)),
            Inner::Server(client) => client.execute_with(sql, values),
        }
    }
}
