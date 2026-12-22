//! RustDB query execution (Phase 4).
//!
//! - [`binder`]: syntax tree → bound statement. Looks up tables and columns in the
//!   catalog, turns column names into positions, and checks types, all before any row
//!   is touched.
//! - [`expr`]: bound expressions and their evaluation against one row: SQL's
//!   three-valued NULL logic, checked 64-bit arithmetic, byte-wise text order.
//! - [`planner`]: bound statement → plan (`Project ← Limit ← Sort ← Filter ← Scan` or
//!   `IndexScan`).
//! - [`executor`]: runs plans with pull-based operators, and runs INSERT, UPDATE and
//!   DELETE by checking every row before writing any.
//! - [`session`]: the open database; runs SQL text statement by statement.
//!
//! Design: docs/phase4/SQL_ENGINE_DESIGN.md §6–§11.

pub mod binder;
pub mod executor;
pub mod expr;
pub mod planner;
pub mod session;

pub use binder::{
    bind, bind_expression, Aggregate, AggregateFunction, BoundFrom, BoundJoin, BoundSelect,
    BoundStatement, Grouping, JoinKind, OutputColumn, Schemas, SortKey,
};
pub use executor::{execute, Operator, StatementResult};
pub use expr::{compare, BoundExpr, BoundSubquery, Env, SubqueryKind};
pub use planner::{plan_select, IndexRange, Plan};
pub use rustdb_transaction::{Engine, DEFAULT_BUSY_TIMEOUT};
pub use session::Session;
