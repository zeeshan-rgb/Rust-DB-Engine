//! RustDB's network protocol (Phase 9): what a client and `rustdb serve` say to each
//! other. Design: docs/phase9/SERVER_DESIGN.md §4; bytes: docs/RUSTDB_PROTOCOL.md.
//!
//! - [`message`]: the messages and their bytes
//! - [`frame`]: messages on a stream, with size limits
//! - [`transport`]: the network connection under them
//! - [`client`]: the client side of a conversation

pub mod client;
pub mod frame;
pub mod message;
pub mod tls;
mod transport;

pub use client::{Canceller, Client, Following, Login, News};
pub use frame::{read_message, write_message, FrameError};
pub use message::{Describe, Failure, Message, MAGIC, PROTOCOL_VERSION};
pub use tls::{TlsClient, TlsServer};
pub use transport::{Control, Transport};

/// The longest message a client may send: SQL text of up to 16 MB.
pub const MAX_REQUEST: usize = 16 * 1024 * 1024 + 1024;

/// The longest message a client may send before it is let in.
pub const MAX_BEFORE_LOGIN: usize = 4 * 1024;

/// The longest message a client accepts.
pub const MAX_REPLY: usize = 64 * 1024 * 1024;

/// The port `rustdb serve` listens on if none is given.
pub const DEFAULT_PORT: u16 = 4747;
