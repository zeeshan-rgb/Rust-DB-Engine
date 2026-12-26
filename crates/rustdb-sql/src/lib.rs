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
    BinaryOp, CallArgs, ColumnDef, ColumnRef, Defined, Expr, FromClause, Function, InSet,
    InsertSource, Join, JoinKind, Literal, OrderBy, Real, Select, SelectItem, Statement, TableRef,
    Trigger, TriggerAction, TriggerEvent, TypeName, UnaryOp,
};
pub use lexer::tokenize;
pub use parser::{parse, parse_expression, parse_with};
pub use token::{Keyword, Pos, Token, TokenKind};

/// Longest identifier, in bytes (same as the catalog's name limit).
pub const MAX_IDENTIFIER_LEN: usize = 63;

/// Deepest expression tree the parser accepts (a literal or a name is depth 1;
/// `a + b` is 2, `a OR b OR c` is 3). A subquery counts as one level plus the deepest
/// expression inside it, so the limit holds across subqueries too (Phase 4b part 3). Deeper input is a syntax error rather than a
/// stack overflow, which would abort the whole process. The limit tests check that
/// parsing, printing, comparing and dropping trees at these limits fit in 1 MiB of
/// stack (a Windows main thread) in a debug build.
pub const MAX_EXPRESSION_DEPTH: usize = 128;

/// Most brackets one inside another in an expression. Smaller than the tree limit
/// because each bracket re-enters every precedence level of the parser. A subquery's
/// brackets count together with those around it.
pub const MAX_BRACKET_DEPTH: usize = 32;

/// Most tables in one FROM, the first one included (Phase 4b part 2). A guard against
/// runaway plans: every join step holds its right table in memory.
pub const MAX_JOIN_TABLES: usize = 16;

/// Most subqueries one inside another (Phase 4b part 3): `(SELECT ... (SELECT ...))`
/// is 2. A SELECT that is a whole statement, or the SELECT of INSERT ... SELECT, does
/// not count.
pub const MAX_SUBQUERY_DEPTH: usize = 16;
