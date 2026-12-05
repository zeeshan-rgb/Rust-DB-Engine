//! RustDB SQL front end (Phase 4, step 1): text → tokens → syntax tree.
//!
//! - [`token`]: the token kinds and source positions
//! - [`lexer`]: SQL text → tokens
//! - [`ast`]: the syntax tree; every node prints back as valid SQL
//! - [`parser`]: tokens → syntax tree (hand-written recursive descent)
//!
//! This crate knows nothing about tables or types in a database: it only checks
//! syntax. Names are resolved later by the binder (`rustdb-execution`).
//! Design: docs/phase4/SQL_ENGINE_DESIGN.md §3–§5.

pub mod ast;
pub mod lexer;
pub mod parser;
pub mod token;

pub use ast::{
    BinaryOp, ColumnDef, Expr, Literal, OrderBy, Select, SelectItem, Statement, TypeName, UnaryOp,
};
pub use lexer::tokenize;
pub use parser::{parse, parse_expression};
pub use token::{Keyword, Pos, Token, TokenKind};

/// Longest identifier, in bytes (same as the catalog's name limit).
pub const MAX_IDENTIFIER_LEN: usize = 63;
