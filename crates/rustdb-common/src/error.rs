//! The single error type returned by RustDB library code.

use std::fmt;

/// Result alias used across RustDB.
pub type Result<T> = std::result::Result<T, Error>;

/// Everything that can go wrong inside RustDB.
///
/// New variants are added as phases need them.
#[derive(Debug)]
pub enum Error {
    /// The operating system reported a file or disk failure.
    Io(std::io::Error),
    /// A database file or page failed validation (bad magic, checksum, version...).
    Corrupt(String),
    /// The caller asked for something invalid (unknown page, bad argument...).
    InvalidInput(String),
    /// The database file is already open by another handle or process.
    Locked(String),
    /// The feature exists in the roadmap but is not built yet.
    NotImplemented(String),
    /// SQL text that is not valid SQL. The message starts with `line:column`.
    Syntax(String),
    /// A change would break a rule of the table: a NULL in a NOT NULL column, or a
    /// PRIMARY KEY value another row already has. Nothing was changed.
    Constraint(String),
    /// Another session holds the writer token for longer than this session's busy
    /// timeout (Phase 7). Nothing was changed; trying again later may work.
    Busy(String),
    /// The statement was stopped before it finished: cancelled, or over its time limit
    /// (Phase 9). Nothing was changed.
    Stopped(String),
    /// The user may not do this (Phase 10). Nothing was changed.
    Denied(String),
    /// The connection to the server is gone (Phase 9). What was not confirmed may or may
    /// not have happened.
    Disconnected(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::Corrupt(msg) => write!(f, "database corrupt: {msg}"),
            Error::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
            Error::Locked(msg) => write!(f, "database locked: {msg}"),
            Error::NotImplemented(what) => write!(f, "not implemented yet: {what}"),
            Error::Syntax(msg) => write!(f, "syntax error at {msg}"),
            Error::Constraint(msg) => write!(f, "constraint violated: {msg}"),
            Error::Busy(msg) => write!(f, "database busy: {msg}"),
            Error::Stopped(msg) => write!(f, "stopped: {msg}"),
            Error::Denied(msg) => write!(f, "permission denied: {msg}"),
            Error::Disconnected(msg) => write!(f, "disconnected: {msg}"),
        }
    }
}

impl Error {
    /// A short name for programs, as in the REST API.
    pub fn kind(&self) -> &'static str {
        match self {
            Error::Io(_) => "io",
            Error::Corrupt(_) => "corrupt",
            Error::InvalidInput(_) => "invalid",
            Error::Locked(_) => "locked",
            Error::NotImplemented(_) => "not_implemented",
            Error::Syntax(_) => "syntax",
            Error::Constraint(_) => "constraint",
            Error::Busy(_) => "busy",
            Error::Stopped(_) => "stopped",
            Error::Denied(_) => "denied",
            Error::Disconnected(_) => "disconnected",
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_errors_convert_with_question_mark() {
        fn fails() -> Result<()> {
            Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing"))?;
            Ok(())
        }
        let err = fails().unwrap_err();
        assert!(matches!(err, Error::Io(_)));
        assert!(err.to_string().contains("missing"));
    }

    #[test]
    fn messages_are_readable() {
        let err = Error::Corrupt("bad checksum on page 3".into());
        assert_eq!(err.to_string(), "database corrupt: bad checksum on page 3");
        let err = Error::Syntax("1:8: expected FROM, found WHERE".into());
        assert_eq!(
            err.to_string(),
            "syntax error at 1:8: expected FROM, found WHERE"
        );
        let err = Error::Constraint("column users.name cannot be NULL".into());
        assert_eq!(
            err.to_string(),
            "constraint violated: column users.name cannot be NULL"
        );
    }
}
