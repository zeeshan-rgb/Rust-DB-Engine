//! RustDB query execution (Phase 4).
//!
//! - [`binder`]: syntax tree → bound statement. Looks up tables and columns in the
//!   catalog, turns column names into positions, and checks types, all before any row
//!   is touched.
//! - [`expr`]: bound expressions and their evaluation against one row: SQL's
//!   three-valued NULL logic, checked 64-bit arithmetic, byte-wise text order.
//! - [`functions`]: conversions and the functions of expressions (Phase 13).
//! - [`planner`]: bound statement → plan, the cheapest one when the tables have
//!   statistics (Phase 8).
//! - [`cost`]: how many rows a condition keeps and what a step costs.
//! - [`executor`]: runs plans with pull-based operators, and runs INSERT, UPDATE and
//!   DELETE by checking every row before writing any.
//! - [`host`]: what a session can ask of its server (Phase 11).
//! - [`session`]: the open database; runs SQL text statement by statement.
//!
//! Design: docs/phase4/SQL_ENGINE_DESIGN.md §6–§11.

mod access;
pub mod binder;
pub mod cost;
pub mod executor;
pub mod expr;
pub mod functions;
pub mod host;
mod names;
pub mod password;
pub mod planner;
pub mod session;

pub use binder::{
    bind, bind_expression, Aggregate, AggregateFunction, BoundFrom, BoundJoin, BoundSelect,
    BoundStatement, Grouping, JoinKind, OutputColumn, Schemas, SortKey, TableFacts,
};
pub use executor::{execute, execute_with, Limits, Operator, StatementResult};
pub use expr::{compare, Apply, BoundExpr, BoundSubquery, Env, SubqueryKind};
pub use host::Host;
pub use planner::{plan_select, plan_select_with, IndexRange, JoinMethod, Optimizer, Plan};
pub use rustdb_transaction::{Connection, Engine, DEFAULT_BUSY_TIMEOUT};
pub use session::{Audit, Session};
