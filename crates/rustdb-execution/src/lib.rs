//! RustDB query execution (Phase 4).
//!
//! - [`binder`]: syntax tree → bound statement. Looks up tables and columns in the
//!   catalog, turns column names into positions, and checks types, all before any row
//!   is touched.
//! - [`expr`]: bound expressions and their evaluation against one row: SQL's
//!   three-valued NULL logic, checked 64-bit arithmetic, byte-wise text order.
//!
//! The planner, executor and session come in step 4. Design:
//! docs/phase4/SQL_ENGINE_DESIGN.md §6–§7.

pub mod binder;
pub mod expr;

pub use binder::{
    bind, bind_expression, BoundSelect, BoundStatement, OutputColumn, Schemas, SortKey,
};
pub use expr::{compare, BoundExpr};
