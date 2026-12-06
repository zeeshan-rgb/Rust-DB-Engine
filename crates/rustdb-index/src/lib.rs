//! RustDB indexes (Phase 5): a B+Tree of byte entries on Index pages.
//!
//! Design: docs/phase5/INDEX_DESIGN.md. Layers:
//! - [`node`]: one tree node and its page layout
//! - [`tree`]: the B+Tree (search, insert, delete, range cursor, bulk build, check)
//!
//! The tree stores sorted, unique byte strings and knows nothing about tables. Turning
//! values into keys whose byte order is the SQL order is `rustdb_catalog::key`; the
//! catalog appends the row id to make every entry unique (decision D4).

pub mod node;
pub mod tree;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod testutil;

pub use node::{MAX_ENTRY_SIZE, MAX_LEVEL};
pub use tree::{BTree, KeyBound, RangeCursor, TreeStats};
