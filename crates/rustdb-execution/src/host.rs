//! What a session can ask of the server it belongs to (docs/phase11/BACKUP_DESIGN.md §5).

use rustdb_catalog::{BackupReport, Row};
use rustdb_common::Result;
use rustdb_transaction::Connection;

/// The columns of [`Host::sessions`].
pub const SESSION_COLUMNS: [&str; 6] = [
    "session",
    "user",
    "address",
    "connected_seconds",
    "in_transaction",
    "running_seconds",
];

/// The server, for the statements of administrators. The session has checked that the
/// user is one.
pub trait Host: Send + Sync {
    /// Makes a backup, called `name` or after the time.
    fn backup(&self, connection: &mut Connection, name: Option<&str>) -> Result<BackupReport>;
    /// Names and values that only the server knows.
    fn status(&self) -> Vec<(String, String)>;
    /// Everybody who is connected.
    fn sessions(&self) -> Vec<Row>;
    /// Ends another session.
    fn stop_session(&self, id: u64) -> Result<()>;
}
