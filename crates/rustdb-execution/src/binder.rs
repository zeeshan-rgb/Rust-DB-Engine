//! Binder: syntax tree → bound statement (design note §6).
//!
//! The parser only knows that text is well-formed SQL. The binder checks it against
//! the database:
//! - every table and column named exists; column names become row positions. In a
//!   SELECT with joins the row is the FROM tables' rows side by side, and names are
//!   resolved over all of them (Phase 4b part 2, design note §4);
//! - every expression is well-typed: arithmetic on INTEGER, `AND OR NOT` on BOOLEAN,
//!   comparisons between values of the same type, WHERE is BOOLEAN, INSERT and SET
//!   values match their column. NULL fits anywhere. There are no implicit conversions;
//! - INSERT column lists have no duplicates, every VALUES row has the right number of
//!   values, and a NOT NULL column cannot be left out;
//! - a subquery is bound as a SELECT of its own, with the queries around it as outer
//!   scopes (Phase 4b part 3, design note §4): its shape, its type, where it may appear,
//!   and whether it is correlated.
//!
//! All of this happens before any row is read or written, so these mistakes never
//! leave a statement half done. What the binder cannot know (a value that turns out
//! NULL, a key another row has, an overflow) is checked when the statement runs.
//!
//! Errors: a wrong name, type or count is `InvalidInput`; leaving out a NOT NULL
//! column is `Constraint`.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::sync::Arc;

use rustdb_catalog::{Column, DataType, Database, IndexInfo, TableSchema, TableStatistics, Value};
use rustdb_common::{Error, Result};
use rustdb_sql::{
    ast, BinaryOp, InSet, InsertSource, Literal, SelectItem, Statement, TypeName, UnaryOp,
};

use crate::expr::{BoundExpr, BoundSubquery, SubqueryKind};

/// Where the binder finds table definitions. [`Database`] is one; tests use a list.
pub trait Schemas {
    /// The table called `name` (already lowercase), if there is one.
    fn table(&self, name: &str) -> Option<&TableSchema>;

    /// The indexes of the table called `name`, for the planner. None by default.
    fn indexes(&self, _name: &str) -> Vec<IndexInfo> {
        Vec::new()
    }

    /// What the last ANALYZE of the table called `name` found, for the planner.
    fn statistics(&self, _name: &str) -> Option<Arc<TableStatistics>> {
        None
    }
}

/// What the planner knows about a table.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TableFacts {
    /// Number of columns.
    pub width: usize,
    pub indexes: Vec<IndexInfo>,
    /// `None` without an ANALYZE, and also when it found no rows: the table has most
    /// likely been filled since, and plans made for an empty table would be the worst
    /// ones for a full one.
    pub statistics: Option<Arc<TableStatistics>>,
}

fn facts(schemas: &dyn Schemas, table: &TableSchema) -> TableFacts {
    TableFacts {
        width: table.columns.len(),
        indexes: schemas.indexes(&table.name),
        statistics: schemas.statistics(&table.name).filter(|s| s.rows > 0),
    }
}

impl Schemas for Database {
    fn table(&self, name: &str) -> Option<&TableSchema> {
        // `Database::table` fails only for an unknown name.
        Database::table(self, name).ok()
    }

    fn indexes(&self, name: &str) -> Vec<IndexInfo> {
        self.table_indexes(name).unwrap_or_default()
    }

    fn statistics(&self, name: &str) -> Option<Arc<TableStatistics>> {
        Database::statistics(self, name).ok().flatten()
    }
}

impl Schemas for Vec<TableSchema> {
    fn table(&self, name: &str) -> Option<&TableSchema> {
        self.iter().find(|t| t.name == name)
    }
}

/// A statement ready to plan and run.
#[derive(Debug, Clone, PartialEq)]
pub enum BoundStatement {
    CreateDatabase {
        name: String,
    },
    /// Column names, the number of columns and the single primary key are checked
    /// by the catalog when the table is created.
    CreateTable {
        name: String,
        columns: Vec<Column>,
    },
    DropTable {
        name: String,
    },
    /// Each row has one expression per table column, in table order. Columns the
    /// INSERT did not list are `NULL`.
    Insert {
        table: String,
        rows: Vec<Vec<BoundExpr>>,
    },
    /// INSERT ... SELECT (Phase 4b part 3, decision D7): the SELECT's columns fill the
    /// table columns at `targets`, in order; the other columns are `NULL`.
    InsertSelect {
        table: String,
        targets: Vec<usize>,
        select: Box<BoundSelect>,
    },
    Select(BoundSelect),
    /// `(column position, new value)`; each column at most once.
    Update {
        table: String,
        assignments: Vec<(usize, BoundExpr)>,
        filter: Option<BoundExpr>,
        facts: TableFacts,
    },
    Delete {
        table: String,
        filter: Option<BoundExpr>,
        facts: TableFacts,
    },
    /// The table and its columns exist (names as the catalog spells them); the
    /// index name, repeated columns and the rows are checked by the database.
    CreateIndex {
        name: String,
        table: String,
        columns: Vec<String>,
        unique: bool,
    },
    DropIndex {
        name: String,
    },
    Reindex {
        table: String,
    },
    /// ANALYZE of one table, or of all.
    Analyze {
        table: Option<String>,
    },
    /// EXPLAIN of a SELECT, INSERT, UPDATE or DELETE: bound in full, never run.
    Explain(Box<BoundStatement>),
    /// EXPLAIN ANALYZE of a SELECT: run, and shown with what each step did (Phase 8).
    ExplainAnalyze(BoundSelect),
    /// `BEGIN`, `COMMIT`, `ROLLBACK` (Phase 7).
    Begin,
    Commit,
    Rollback,
}

/// A SELECT ready to plan.
///
/// Without `grouping`, `columns` and `order_by` read joined rows (with one table in
/// FROM, simply its rows). With it, they read *group rows*: the GROUP BY values, then
/// one value per aggregate (Phase 4b design note §6). `filter` (WHERE) always reads
/// joined rows.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundSelect {
    pub from: BoundFrom,
    pub columns: Vec<OutputColumn>,
    pub filter: Option<BoundExpr>,
    pub grouping: Option<Grouping>,
    pub order_by: Vec<SortKey>,
    pub limit: Option<u64>,
}

/// The tables of a SELECT: the first, then each joined one, left to right. The joined
/// row is their rows side by side, in this order (Phase 4b part 2 design note §5).
#[derive(Debug, Clone, PartialEq)]
pub struct BoundFrom {
    pub table: String,
    pub joins: Vec<BoundJoin>,
    pub facts: TableFacts,
}

impl BoundFrom {
    /// One table, no joins, nothing known about it.
    pub fn table(name: &str) -> BoundFrom {
        BoundFrom {
            table: name.into(),
            joins: Vec::new(),
            facts: TableFacts::default(),
        }
    }
}

/// One join: its kind, the table it adds and, except for CROSS JOIN, the ON condition.
/// ON reads the joined row so far, the new table's columns included.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundJoin {
    pub kind: JoinKind,
    pub table: String,
    pub facts: TableFacts,
    pub on: Option<BoundExpr>,
    /// Where the table's columns start in the joined row: ON's columns below this
    /// belong to the tables joined so far, the others to this table.
    pub offset: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Cross,
}

impl JoinKind {
    pub fn as_str(self) -> &'static str {
        match self {
            JoinKind::Inner => "INNER",
            JoinKind::Left => "LEFT",
            JoinKind::Cross => "CROSS",
        }
    }
}

/// What a grouped SELECT (GROUP BY, or any aggregate) adds.
#[derive(Debug, Clone, PartialEq)]
pub struct Grouping {
    /// GROUP BY columns, as positions in the joined row; empty without GROUP BY (then
    /// the whole input is one group). The group row starts with their values.
    pub keys: Vec<usize>,
    /// Each distinct aggregate call once, in order of first use. The group row goes
    /// on with their values.
    pub aggregates: Vec<Aggregate>,
    /// HAVING, reading group rows.
    pub having: Option<BoundExpr>,
}

/// One aggregate call, such as `SUM(#3)`. Its argument reads table rows.
#[derive(Debug, Clone, PartialEq)]
pub struct Aggregate {
    pub function: AggregateFunction,
    /// `None` for `COUNT(*)`.
    pub arg: Option<BoundExpr>,
    /// The call as first written (`SUM(age)`), for error messages.
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggregateFunction {
    Count,
    Sum,
    Min,
    Max,
}

impl AggregateFunction {
    pub fn as_str(self) -> &'static str {
        match self {
            AggregateFunction::Count => "COUNT",
            AggregateFunction::Sum => "SUM",
            AggregateFunction::Min => "MIN",
            AggregateFunction::Max => "MAX",
        }
    }
}

impl std::fmt::Display for Aggregate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.arg {
            None => write!(f, "{}(*)", self.function.as_str()),
            Some(arg) => write!(f, "{}({arg})", self.function.as_str()),
        }
    }
}

/// One column of a SELECT result.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputColumn {
    /// The `AS` alias; else the column's name for a plain column; else the
    /// expression's SQL text (`id * 2`).
    pub name: String,
    pub expr: BoundExpr,
    /// `None` when the expression is always NULL (`SELECT NULL FROM t`).
    pub data_type: Option<DataType>,
}

/// One ORDER BY key: a column of a FROM table (which need not be selected), a GROUP BY
/// column,
/// or the expression behind a select-list alias (Phase 4b decision D4). It reads the
/// same rows as the select list.
#[derive(Debug, Clone, PartialEq)]
pub struct SortKey {
    pub expr: BoundExpr,
    pub descending: bool,
}

/// Binds one parsed statement against the tables in `schemas`.
pub fn bind(statement: &Statement, schemas: &dyn Schemas) -> Result<BoundStatement> {
    let stmt = Stmt::new(schemas);
    let sub = Sub {
        stmt: &stmt,
        outer: None,
        refused: None,
    };
    match statement {
        Statement::CreateDatabase { name } => {
            Ok(BoundStatement::CreateDatabase { name: name.clone() })
        }
        Statement::CreateTable { name, columns } => Ok(BoundStatement::CreateTable {
            name: name.clone(),
            columns: columns.iter().map(column).collect(),
        }),
        Statement::DropTable { name } => Ok(BoundStatement::DropTable {
            name: table(schemas, name)?.name.clone(),
        }),
        Statement::Insert {
            table: name,
            columns,
            source,
        } => match source {
            InsertSource::Values(rows) => {
                bind_insert(table(schemas, name)?, columns.as_deref(), rows)
            }
            InsertSource::Select(select) => {
                bind_insert_select(table(schemas, name)?, columns.as_deref(), select, sub)
            }
        },
        Statement::Select(select) => bind_select(select, sub).map(BoundStatement::Select),
        Statement::CreateIndex {
            name,
            table: table_name,
            columns,
            unique,
        } => {
            let schema = table(schemas, table_name)?;
            let columns = columns
                .iter()
                .map(|c| column_index(schema, c).map(|i| schema.columns[i].name.clone()))
                .collect::<Result<Vec<_>>>()?;
            Ok(BoundStatement::CreateIndex {
                name: name.clone(),
                table: schema.name.clone(),
                columns,
                unique: *unique,
            })
        }
        Statement::DropIndex { name } => Ok(BoundStatement::DropIndex { name: name.clone() }),
        Statement::CreateUser { .. }
        | Statement::SetPassword { .. }
        | Statement::DropUser { .. }
        | Statement::Grant { .. }
        | Statement::Revoke { .. }
        | Statement::ShowUsers
        | Statement::ShowGrants
        | Statement::ShowTables
        | Statement::ShowColumns { .. }
        | Statement::ShowIndexes { .. }
        | Statement::Backup { .. }
        | Statement::ShowStatus
        | Statement::ShowSessions
        | Statement::StopSession { .. } => Err(Error::InvalidInput(
            "this statement is run by the session, not the executor".into(),
        )),
        Statement::Begin => Ok(BoundStatement::Begin),
        Statement::Commit => Ok(BoundStatement::Commit),
        Statement::Rollback => Ok(BoundStatement::Rollback),
        Statement::Reindex { table: name } => Ok(BoundStatement::Reindex {
            table: table(schemas, name)?.name.clone(),
        }),
        Statement::Analyze { table: name } => Ok(BoundStatement::Analyze {
            table: match name {
                Some(name) => Some(table(schemas, name)?.name.clone()),
                None => None,
            },
        }),
        Statement::ExplainAnalyze(select) => {
            bind_select(select, sub).map(BoundStatement::ExplainAnalyze)
        }
        Statement::Explain(inner) => match inner.as_ref() {
            Statement::Select(_)
            | Statement::Insert { .. }
            | Statement::Update { .. }
            | Statement::Delete { .. } => {
                Ok(BoundStatement::Explain(Box::new(bind(inner, schemas)?)))
            }
            _ => Err(Error::InvalidInput(
                "EXPLAIN shows the plan of SELECT, INSERT, UPDATE or DELETE".into(),
            )),
        },
        Statement::Update {
            table: name,
            assignments,
            filter,
        } => {
            let schema = table(schemas, name)?;
            let scope = Scope::single(schema);
            let mut seen = HashSet::new();
            let mut bound = Vec::with_capacity(assignments.len());
            for (name, value) in assignments {
                let i = column_index(schema, name)?;
                if !seen.insert(i) {
                    return Err(Error::InvalidInput(format!("column {name} is set twice")));
                }
                let mut ctx = Ctx::Row {
                    scope: &scope,
                    clause: "UPDATE SET",
                    sub,
                };
                let expr = bind_value(&schema.columns[i], schema, value, &mut ctx)?;
                bound.push((i, expr));
            }
            Ok(BoundStatement::Update {
                table: schema.name.clone(),
                assignments: bound,
                filter: bind_filter(&scope, filter.as_ref(), sub)?,
                facts: facts(schemas, schema),
            })
        }
        Statement::Delete {
            table: name,
            filter,
        } => {
            let schema = table(schemas, name)?;
            Ok(BoundStatement::Delete {
                table: schema.name.clone(),
                filter: bind_filter(&Scope::single(schema), filter.as_ref(), sub)?,
                facts: facts(schemas, schema),
            })
        }
    }
}

fn table<'a>(schemas: &'a dyn Schemas, name: &str) -> Result<&'a TableSchema> {
    schemas
        .table(name)
        .ok_or_else(|| Error::InvalidInput(format!("no table named {name}")))
}

fn column_index(schema: &TableSchema, name: &str) -> Result<usize> {
    schema.column_index(name).ok_or_else(|| {
        Error::InvalidInput(format!("table {} has no column named {name}", schema.name))
    })
}

/// A CREATE TABLE column. PRIMARY KEY implies NOT NULL.
fn column(def: &ast::ColumnDef) -> Column {
    let data_type = match def.data_type {
        TypeName::Integer => DataType::Integer,
        TypeName::Text => DataType::Text,
        TypeName::Boolean => DataType::Boolean,
    };
    let column = Column::new(def.name.clone(), data_type);
    match (def.primary_key, def.not_null) {
        (true, _) => column.primary_key(),
        (false, true) => column.not_null(),
        (false, false) => column,
    }
}

/// Which table column each value of an INSERT fills: the listed columns, or all of
/// them in table order. A NOT NULL column cannot be left out.
fn insert_targets(schema: &TableSchema, columns: Option<&[String]>) -> Result<Vec<usize>> {
    let targets: Vec<usize> = match columns {
        None => (0..schema.columns.len()).collect(),
        Some(names) => {
            let mut targets = Vec::with_capacity(names.len());
            for name in names {
                let i = column_index(schema, name)?;
                if targets.contains(&i) {
                    return Err(Error::InvalidInput(format!(
                        "column {name} is listed twice"
                    )));
                }
                targets.push(i);
            }
            targets
        }
    };
    for (i, c) in schema.columns.iter().enumerate() {
        if c.not_null && !targets.contains(&i) {
            return Err(Error::Constraint(format!(
                "column {}.{} cannot be NULL, and the INSERT gives no value for it",
                schema.name, c.name
            )));
        }
    }
    Ok(targets)
}

/// INSERT ... SELECT: the SELECT gives one column per column filled, each of the
/// column's type (or always NULL).
fn bind_insert_select(
    schema: &TableSchema,
    columns: Option<&[String]>,
    select: &ast::Select,
    sub: Sub,
) -> Result<BoundStatement> {
    let targets = insert_targets(schema, columns)?;
    let select = bind_select(select, sub)?;
    if select.columns.len() != targets.len() {
        return Err(Error::InvalidInput(format!(
            "the SELECT gives {} columns, but {} columns are being filled",
            select.columns.len(),
            targets.len()
        )));
    }
    for (out, &i) in select.columns.iter().zip(&targets) {
        let column = &schema.columns[i];
        if let Some(t) = out.data_type.filter(|t| *t != column.data_type) {
            return Err(Error::InvalidInput(format!(
                "type error: column {}.{} is {}, but the SELECT's column {} is {t}",
                schema.name, column.name, column.data_type, out.name
            )));
        }
    }
    Ok(BoundStatement::InsertSelect {
        table: schema.name.clone(),
        targets,
        select: Box::new(select),
    })
}

fn bind_insert(
    schema: &TableSchema,
    columns: Option<&[String]>,
    rows: &[Vec<ast::Expr>],
) -> Result<BoundStatement> {
    // Which table column each VALUES position fills.
    let targets = insert_targets(schema, columns)?;
    let mut bound = Vec::with_capacity(rows.len());
    for (r, row) in rows.iter().enumerate() {
        if row.len() != targets.len() {
            return Err(Error::InvalidInput(format!(
                "row {} of VALUES has {} values, but {} columns are being filled",
                r + 1,
                row.len(),
                targets.len()
            )));
        }
        let mut full = vec![BoundExpr::Literal(Value::Null); schema.columns.len()];
        for (value, &i) in row.iter().zip(&targets) {
            // VALUES cannot refer to columns: there is no row yet.
            full[i] = bind_value(&schema.columns[i], schema, value, &mut Ctx::Values)?;
        }
        bound.push(full);
    }
    Ok(BoundStatement::Insert {
        table: schema.name.clone(),
        rows: bound,
    })
}

/// An expression whose value goes into `column`: its type must be the column's.
fn bind_value(
    column: &Column,
    schema: &TableSchema,
    value: &ast::Expr,
    ctx: &mut Ctx,
) -> Result<BoundExpr> {
    let (expr, ty) = bind_in(value, ctx)?;
    if let Some(t) = ty {
        if t != column.data_type {
            return Err(Error::InvalidInput(format!(
                "type error: column {}.{} is {}, but {value} is {t}",
                schema.name, column.name, column.data_type
            )));
        }
    }
    Ok(expr)
}

fn bind_filter(scope: &Scope, filter: Option<&ast::Expr>, sub: Sub) -> Result<Option<BoundExpr>> {
    let Some(filter) = filter else {
        return Ok(None);
    };
    let mut ctx = Ctx::Row {
        scope,
        clause: "WHERE (use HAVING to filter groups)",
        sub,
    };
    let (expr, ty) = bind_in(filter, &mut ctx)?;
    match ty {
        None | Some(DataType::Boolean) => Ok(Some(expr)),
        Some(t) => Err(Error::InvalidInput(format!(
            "type error: WHERE needs a BOOLEAN, but {filter} is {t}"
        ))),
    }
}

/// The tables a statement reads, side by side: what the names in it can mean (Phase
/// 4b part 2 design note §4). UPDATE, DELETE and single-table SELECTs have one table.
struct Scope<'a> {
    tables: Vec<ScopeTable<'a>>,
    /// How many tables, from the left, names may use. All of them, except while an
    /// ON condition is bound: it sees the tables joined so far and the new one.
    visible: usize,
}

struct ScopeTable<'a> {
    /// The alias, if the table has one, else the table's name (decision D4).
    name: String,
    schema: &'a TableSchema,
    /// Where its columns start in the joined row.
    offset: usize,
}

impl<'a> Scope<'a> {
    fn single(schema: &'a TableSchema) -> Scope<'a> {
        Scope {
            tables: vec![ScopeTable {
                name: schema.name.clone(),
                schema,
                offset: 0,
            }],
            visible: 1,
        }
    }

    /// Adds a table on the right; it becomes visible. Two tables may not share a name.
    fn push(&mut self, schema: &'a TableSchema, alias: Option<&String>) -> Result<()> {
        let name = alias.cloned().unwrap_or_else(|| schema.name.clone());
        if let Some(other) = self.tables.iter().find(|t| t.name == name) {
            return Err(Error::InvalidInput(
                if alias.is_none() && other.name == other.schema.name {
                    format!("table {name} appears twice in FROM: give each an alias")
                } else {
                    format!("two tables in FROM are called {name}: give each its own alias")
                },
            ));
        }
        let offset = self
            .tables
            .last()
            .map_or(0, |t| t.offset + t.schema.columns.len());
        self.tables.push(ScopeTable {
            name,
            schema,
            offset,
        });
        self.visible = self.tables.len();
        Ok(())
    }

    /// The table called `name` here, and its place from the left.
    fn find(&self, name: &str) -> Option<(usize, &ScopeTable<'a>)> {
        self.tables.iter().enumerate().find(|(_, t)| t.name == name)
    }

    /// A table named in `t.c` or `t.*`.
    fn table_named(&self, name: &str) -> Result<&ScopeTable<'a>> {
        match self.find(name) {
            Some((k, _)) if k >= self.visible => Err(Error::InvalidInput(format!(
                "table {name} is joined after this ON condition, so the condition cannot use it"
            ))),
            Some((_, table)) => Ok(table),
            None => Err(Error::InvalidInput(
                // A table with an alias is known only by its alias (decision D4).
                match self.tables.iter().find(|t| t.schema.name == name) {
                    Some(aliased) => format!(
                        "no table named {name} in FROM (it is called {} here)",
                        aliased.name
                    ),
                    None => format!("no table named {name} in FROM"),
                },
            )),
        }
    }

    /// Where a column is in the joined row, and its type (rules §4.2 and §4.3).
    fn resolve(&self, column: &ast::ColumnRef) -> Result<(usize, DataType)> {
        let name = &column.column;
        if let Some(t) = &column.table {
            let table = self.table_named(t)?;
            let i = table.schema.column_index(name).ok_or_else(|| {
                Error::InvalidInput(format!("table {t} has no column named {name}"))
            })?;
            return Ok((table.offset + i, table.schema.columns[i].data_type));
        }
        // Unqualified: exactly one visible table must have the column (decision D5).
        let has: Vec<(usize, &ScopeTable, usize)> = self
            .tables
            .iter()
            .enumerate()
            .filter_map(|(k, t)| t.schema.column_index(name).map(|i| (k, t, i)))
            .collect();
        let visible: Vec<_> = has.iter().filter(|(k, _, _)| *k < self.visible).collect();
        match visible.as_slice() {
            [(_, table, i)] => Ok((table.offset + i, table.schema.columns[*i].data_type)),
            [] => Err(Error::InvalidInput(match has.first() {
                Some((_, later, _)) => format!(
                    "column {name} belongs to table {}, which is joined after this ON \
                     condition",
                    later.name
                ),
                None if self.tables.len() == 1 => {
                    format!("table {} has no column named {name}", self.tables[0].name)
                }
                None => format!("no table in FROM has a column named {name}"),
            })),
            several => Err(Error::InvalidInput(format!(
                "column {name} is ambiguous: {}",
                several
                    .iter()
                    .map(|(_, t, _)| format!("{}.{name}", t.name))
                    .collect::<Vec<_>>()
                    .join(" or ")
            ))),
        }
    }

    /// Every column of `table`, as output columns named after themselves.
    fn columns_of(table: &ScopeTable, out: &mut Vec<OutputColumn>) {
        for (i, c) in table.schema.columns.iter().enumerate() {
            out.push(OutputColumn {
                name: c.name.clone(),
                expr: BoundExpr::Column(table.offset + i),
                data_type: Some(c.data_type),
            });
        }
    }
}

/// The FROM clause: its scope, and the bound tables and ON conditions.
fn bind_from<'a>(
    schemas: &'a dyn Schemas,
    from: &ast::FromClause,
    sub: Sub,
) -> Result<(Scope<'a>, BoundFrom)> {
    let mut scope = Scope {
        tables: Vec::new(),
        visible: 0,
    };
    // Every table first, so that an ON naming a later table is told so (rule §4.4),
    // rather than that no such table exists.
    let first = table(schemas, &from.table.name)?;
    scope.push(first, from.table.alias.as_ref())?;
    for join in &from.joins {
        scope.push(table(schemas, &join.table.name)?, join.table.alias.as_ref())?;
    }
    let mut joins = Vec::with_capacity(from.joins.len());
    for (k, join) in from.joins.iter().enumerate() {
        let (schema, offset) = (scope.tables[k + 1].schema, scope.tables[k + 1].offset);
        // ON sees the tables so far and this one, not those joined later.
        scope.visible = k + 2;
        let (kind, on) = match &join.kind {
            ast::JoinKind::Inner(on) => (JoinKind::Inner, Some(on)),
            ast::JoinKind::Left(on) => (JoinKind::Left, Some(on)),
            ast::JoinKind::Cross => (JoinKind::Cross, None),
        };
        let on = match on {
            None => None,
            Some(on) => {
                let mut ctx = Ctx::Row {
                    scope: &scope,
                    clause: "ON",
                    // ON may use outer columns, but holds no subquery (decision D6).
                    sub: sub.refuse("ON"),
                };
                let (expr, ty) = bind_in(on, &mut ctx)?;
                if let Some(t) = ty.filter(|t| *t != DataType::Boolean) {
                    return Err(Error::InvalidInput(format!(
                        "type error: ON needs a BOOLEAN, but {on} is {t}"
                    )));
                }
                Some(expr)
            }
        };
        joins.push(BoundJoin {
            kind,
            table: schema.name.clone(),
            facts: facts(schemas, schema),
            on,
            offset,
        });
    }
    scope.visible = scope.tables.len();
    Ok((
        scope,
        BoundFrom {
            table: first.name.clone(),
            joins,
            facts: facts(schemas, first),
        },
    ))
}

/// Whether `expr` contains a function call. Every function is an aggregate for now,
/// so this decides whether a SELECT is grouped.
fn has_call(expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::Call { .. } => true,
        ast::Expr::Literal(_) | ast::Expr::Column(_) => false,
        ast::Expr::Unary { expr, .. } | ast::Expr::IsNull { expr, .. } => has_call(expr),
        ast::Expr::Binary { left, right, .. } => has_call(left) || has_call(right),
        // Aggregates inside a subquery are the subquery's own (Phase 4b part 3 §4.8).
        ast::Expr::Subquery(_) | ast::Expr::Exists(_) => false,
        ast::Expr::In { expr, set, .. } => {
            has_call(expr)
                || match set {
                    InSet::Subquery(_) => false,
                    InSet::List(values) => values.iter().any(has_call),
                }
        }
    }
}

fn bind_select(select: &ast::Select, sub: Sub) -> Result<BoundSelect> {
    let (scope, from) = bind_from(sub.stmt.schemas, &select.from, sub)?;
    // Grouped: GROUP BY, or an aggregate in the select list or HAVING (rule §4.2).
    let grouped = !select.group_by.is_empty()
        || select.items.iter().any(|item| match item {
            SelectItem::Wildcard | SelectItem::TableWildcard(_) => false,
            SelectItem::Expr { expr, .. } => has_call(expr),
        })
        || select.having.as_ref().is_some_and(has_call);
    if select.having.is_some() && !grouped {
        return Err(Error::InvalidInput(
            "HAVING needs GROUP BY or an aggregate (use WHERE to filter rows)".into(),
        ));
    }
    let filter = bind_filter(&scope, select.filter.as_ref(), sub)?;

    let mut keys = Vec::new();
    for column in &select.group_by {
        let (i, _) = scope.resolve(column)?;
        if keys.contains(&i) {
            return Err(Error::InvalidInput(format!(
                "column {column} is listed twice in GROUP BY"
            )));
        }
        keys.push(i);
    }
    let mut aggregates = Vec::new();
    let mut ctx = if grouped {
        Ctx::Group {
            scope: &scope,
            keys: &keys,
            aggregates: &mut aggregates,
            sub,
        }
    } else {
        Ctx::Row {
            scope: &scope,
            clause: "the select list",
            sub,
        }
    };

    let mut columns = Vec::new();
    for item in &select.items {
        match item {
            SelectItem::Wildcard => {
                if grouped {
                    return Err(Error::InvalidInput(
                        "SELECT * cannot be used with GROUP BY or aggregates: name the \
                         columns"
                            .into(),
                    ));
                }
                // Every column of every table, in FROM order (decision D7).
                for table in &scope.tables {
                    Scope::columns_of(table, &mut columns);
                }
            }
            SelectItem::TableWildcard(name) => {
                if grouped {
                    return Err(Error::InvalidInput(format!(
                        "SELECT {name}.* cannot be used with GROUP BY or aggregates: name the \
                         columns"
                    )));
                }
                Scope::columns_of(scope.table_named(name)?, &mut columns);
            }
            SelectItem::Expr { expr, alias } => {
                let (bound, data_type) = bind_in(expr, &mut ctx)?;
                let name = match (alias, expr) {
                    (Some(alias), _) => alias.clone(),
                    (None, ast::Expr::Column(column)) => column.column.clone(),
                    (None, other) => other.to_string(),
                };
                columns.push(OutputColumn {
                    name,
                    expr: bound,
                    data_type,
                });
            }
        }
    }

    let having = match &select.having {
        None => None,
        Some(having) => {
            let (expr, ty) = bind_in(having, &mut ctx)?;
            if let Some(t) = ty.filter(|t| *t != DataType::Boolean) {
                return Err(Error::InvalidInput(format!(
                    "type error: HAVING needs a BOOLEAN, but {having} is {t}"
                )));
            }
            Some(expr)
        }
    };

    let mut order_by = Vec::with_capacity(select.order_by.len());
    for o in &select.order_by {
        order_by.push(SortKey {
            expr: sort_key(
                &scope,
                select,
                &columns,
                grouped.then_some(&keys),
                &o.column,
            )?,
            descending: o.descending,
        });
    }

    Ok(BoundSelect {
        from,
        columns,
        filter,
        grouping: grouped.then_some(Grouping {
            keys,
            aggregates,
            having,
        }),
        order_by,
        limit: select.limit,
    })
}

/// What `ORDER BY name` sorts on (decision D4): a select-list alias first, as in
/// standard SQL (only for an unqualified name); else a column of a FROM table, which
/// in a grouped SELECT (`keys` given) must be a GROUP BY column.
fn sort_key(
    scope: &Scope,
    select: &ast::Select,
    columns: &[OutputColumn],
    keys: Option<&Vec<usize>>,
    column: &ast::ColumnRef,
) -> Result<BoundExpr> {
    if column.table.is_none() {
        let name = &column.column;
        // Only `AS` aliases count. Items and output columns line up one to one only
        // when no item is `*` or `t.*`, so the alias's output column is counted.
        let mut aliased = Vec::new();
        let mut at = 0;
        for item in &select.items {
            match item {
                SelectItem::Expr { alias, .. } => {
                    if alias.as_ref() == Some(name) {
                        aliased.push(at);
                    }
                    at += 1;
                }
                SelectItem::Wildcard => {
                    at += scope
                        .tables
                        .iter()
                        .map(|t| t.schema.columns.len())
                        .sum::<usize>()
                }
                SelectItem::TableWildcard(t) => {
                    at += scope.table_named(t).map_or(0, |t| t.schema.columns.len())
                }
            }
        }
        match aliased.as_slice() {
            [i] => return Ok(columns[*i].expr.clone()),
            [_, _, ..] => {
                return Err(Error::InvalidInput(format!(
                    "ORDER BY {name} is ambiguous: more than one select-list column is \
                     named {name}"
                )))
            }
            [] => {}
        }
    }
    let (i, _) = scope.resolve(column)?;
    match keys {
        None => Ok(BoundExpr::Column(i)),
        Some(keys) => match keys.iter().position(|&k| k == i) {
            Some(p) => Ok(BoundExpr::Column(p)),
            None => Err(Error::InvalidInput(format!(
                "ORDER BY {column}: in a grouped SELECT, ORDER BY names a GROUP BY column \
                 or a select-list alias"
            ))),
        },
    }
}

/// Where an expression is being bound: what it may name, and whether aggregates are
/// allowed (Phase 4b design note §4).
enum Ctx<'a> {
    /// No row to read: INSERT VALUES.
    Values,
    /// One (joined) row. `clause` names the place, for the error about aggregates.
    Row {
        scope: &'a Scope<'a>,
        clause: &'static str,
        sub: Sub<'a>,
    },
    /// A group row of a grouped SELECT: the select list and HAVING. A column must be a
    /// GROUP BY column; each new aggregate call is added to `aggregates`.
    Group {
        scope: &'a Scope<'a>,
        keys: &'a [usize],
        aggregates: &'a mut Vec<Aggregate>,
        sub: Sub<'a>,
    },
}

/// The statement being bound: what all its subqueries share.
struct Stmt<'s> {
    schemas: &'s dyn Schemas,
    /// The number the next subquery gets (`$1`, `$2`, ...).
    next_id: Cell<usize>,
    /// For each nesting depth (0: the statement itself), whether the query being
    /// bound there uses a column of a query around it.
    correlated: RefCell<Vec<bool>>,
}

impl<'s> Stmt<'s> {
    fn new(schemas: &'s dyn Schemas) -> Stmt<'s> {
        Stmt {
            schemas,
            next_id: Cell::new(1),
            correlated: RefCell::new(Vec::new()),
        }
    }

    /// A query at `depth` uses a column `level` queries out: it and the queries
    /// between are correlated.
    fn uses_outer(&self, depth: usize, level: usize) {
        let mut flags = self.correlated.borrow_mut();
        if flags.len() <= depth {
            flags.resize(depth + 1, false);
        }
        for d in depth + 1 - level..=depth {
            flags[d] = true;
        }
    }

    /// Whether the query at `depth` was correlated, clearing the mark for the next
    /// query bound at that depth.
    fn take_correlated(&self, depth: usize) -> bool {
        self.correlated
            .borrow_mut()
            .get_mut(depth)
            .is_some_and(std::mem::take)
    }
}

/// A query around the one being bound: an outer scope (design note §4.1).
struct Frame<'a> {
    scope: &'a Scope<'a>,
    /// When the subquery is in the select list or HAVING of a grouped query: that
    /// query's GROUP BY columns, the only ones a group row has (rule §4.7).
    keys: Option<&'a [usize]>,
    parent: Option<&'a Frame<'a>>,
}

/// What binding a subquery needs from where it is written.
#[derive(Clone, Copy)]
struct Sub<'a> {
    stmt: &'a Stmt<'a>,
    /// The queries around the one being bound, innermost first.
    outer: Option<&'a Frame<'a>>,
    /// Where subqueries may not appear (decision D6): the place, for the error.
    refused: Option<&'static str>,
}

impl<'a> Sub<'a> {
    fn refuse(self, place: &'static str) -> Sub<'a> {
        Sub {
            refused: Some(place),
            ..self
        }
    }

    /// How deeply the query being bound is nested: 0 for the statement itself.
    fn depth(&self) -> usize {
        let mut depth = 0;
        let mut frame = self.outer;
        while let Some(f) = frame {
            depth += 1;
            frame = f.parent;
        }
        depth
    }

    /// `t.c` where no table of the query being bound is called `t`: the innermost
    /// query around it that has a table `t` (rule §4.3). `None` if there is none.
    fn outer_column(
        &self,
        scope: &Scope,
        column: &ast::ColumnRef,
    ) -> Result<Option<(BoundExpr, Option<DataType>)>> {
        let Some(t) = &column.table else {
            return Ok(None); // Unqualified names never reach outside (rule §4.2).
        };
        if scope.find(t).is_some() {
            return Ok(None); // The inner table wins (rule §4.1).
        }
        let mut level = 0;
        let mut frame = self.outer;
        while let Some(f) = frame {
            level += 1;
            if f.scope.find(t).is_some() {
                let (i, ty) = f.scope.resolve(column)?;
                let at = match f.keys {
                    None => i,
                    Some(keys) => keys.iter().position(|&k| k == i).ok_or_else(|| {
                        Error::InvalidInput(format!(
                            "column {column} is not a GROUP BY column of the grouped query \
                             around this subquery, so the subquery cannot use it"
                        ))
                    })?,
                };
                self.stmt.uses_outer(self.depth(), level);
                return Ok(Some((BoundExpr::Outer { level, column: at }, Some(ty))));
            }
            frame = f.parent;
        }
        Ok(None)
    }
}

/// Binds an expression. `scope` is the table whose columns it may name; `None` where
/// no row exists (INSERT values). Returns the bound expression and its type: `None`
/// for an expression that is always NULL (`NULL`, `-NULL`, `NULL + NULL`).
/// Aggregates are not allowed here; grouped SELECTs are bound by [`bind`].
pub fn bind_expression(
    expr: &ast::Expr,
    scope: Option<&TableSchema>,
) -> Result<(BoundExpr, Option<DataType>)> {
    let single = scope.map(Scope::single);
    let no_tables: Vec<TableSchema> = Vec::new();
    let stmt = Stmt::new(&no_tables);
    let mut ctx = match &single {
        None => Ctx::Values,
        Some(scope) => Ctx::Row {
            scope,
            clause: "this expression",
            sub: Sub {
                stmt: &stmt,
                outer: None,
                refused: Some("a single expression"),
            },
        },
    };
    bind_in(expr, &mut ctx)
}

/// The aggregate a call names. Every function is an aggregate for now.
fn aggregate_function(name: &str) -> Result<AggregateFunction> {
    match name {
        "count" => Ok(AggregateFunction::Count),
        "sum" => Ok(AggregateFunction::Sum),
        "min" => Ok(AggregateFunction::Min),
        "max" => Ok(AggregateFunction::Max),
        // Decision D1: an average of INTEGERs is often not a whole number.
        "avg" => Err(Error::InvalidInput(
            "AVG is not supported yet: RustDB has no decimal type for a fractional \
             average (use SUM(x) and COUNT(x))"
                .into(),
        )),
        _ => Err(Error::InvalidInput(format!(
            "unknown function {}",
            name.to_ascii_uppercase()
        ))),
    }
}

fn bind_call(
    expr: &ast::Expr,
    name: &str,
    args: &ast::CallArgs,
    ctx: &mut Ctx,
) -> Result<(BoundExpr, Option<DataType>)> {
    let function = aggregate_function(name)?;
    let (scope, keys, aggregates, sub) = match ctx {
        Ctx::Group {
            scope,
            keys,
            aggregates,
            sub,
        } => (*scope, *keys, &mut **aggregates, *sub),
        Ctx::Values => {
            return Err(Error::InvalidInput(format!(
                "aggregates are not allowed in VALUES: {expr}"
            )))
        }
        Ctx::Row { clause, .. } => {
            return Err(Error::InvalidInput(format!(
                "aggregates are not allowed in {clause}: {expr}"
            )))
        }
    };
    let f = function.as_str();
    let (arg, arg_type) = match args {
        ast::CallArgs::Star if function == AggregateFunction::Count => (None, None),
        ast::CallArgs::Star => {
            return Err(Error::InvalidInput(format!(
                "{f}(*) is not allowed: only COUNT takes *"
            )))
        }
        ast::CallArgs::List(list) if list.len() != 1 => {
            return Err(Error::InvalidInput(format!(
                "{f} takes one argument, but {expr} gives {}",
                list.len()
            )))
        }
        ast::CallArgs::List(list) => {
            // The argument reads table rows, and holds no aggregate of its own.
            let mut inner = Ctx::Row {
                scope,
                clause: "an aggregate's argument",
                sub: sub.refuse("an aggregate's argument"),
            };
            let (arg, ty) = bind_in(&list[0], &mut inner)?;
            (Some(arg), ty)
        }
    };
    let result_type = match function {
        AggregateFunction::Count => Some(DataType::Integer),
        AggregateFunction::Sum => {
            if let Some(t) = arg_type.filter(|t| *t != DataType::Integer) {
                return Err(Error::InvalidInput(format!(
                    "type error: SUM needs INTEGER, but its argument is {t}, in {expr}"
                )));
            }
            Some(DataType::Integer)
        }
        AggregateFunction::Min | AggregateFunction::Max => arg_type,
    };
    // The same call written twice is computed once.
    let index = match aggregates
        .iter()
        .position(|a| a.function == function && a.arg == arg)
    {
        Some(i) => i,
        None => {
            aggregates.push(Aggregate {
                function,
                arg,
                text: expr.to_string(),
            });
            aggregates.len() - 1
        }
    };
    Ok((BoundExpr::Column(keys.len() + index), result_type))
}

/// Binds the SELECT of a subquery written where `ctx` is, with the query `ctx` belongs
/// to as its innermost outer scope. Returns its number, the bound SELECT, and whether
/// it is correlated.
fn bind_subquery(select: &ast::Select, ctx: &mut Ctx) -> Result<(usize, BoundSelect, bool)> {
    let (scope, keys, sub) = match ctx {
        Ctx::Values => {
            return Err(Error::InvalidInput(
                "subqueries are not allowed in VALUES (INSERT ... SELECT copies rows from a \
                 query)"
                    .into(),
            ))
        }
        Ctx::Row { scope, sub, .. } => (*scope, None, *sub),
        Ctx::Group {
            scope, keys, sub, ..
        } => (*scope, Some(*keys), *sub),
    };
    if let Some(place) = sub.refused {
        return Err(Error::InvalidInput(format!(
            "subqueries are not allowed in {place}"
        )));
    }
    let frame = Frame {
        scope,
        keys,
        parent: sub.outer,
    };
    let inner = Sub {
        stmt: sub.stmt,
        outer: Some(&frame),
        refused: None,
    };
    let depth = inner.depth();
    let id = sub.stmt.next_id.get();
    sub.stmt.next_id.set(id + 1);
    sub.stmt.take_correlated(depth); // A fresh mark for this subquery.
    let bound = bind_select(select, inner)?;
    Ok((id, bound, sub.stmt.take_correlated(depth)))
}

/// The type of a subquery's one column; an error unless it selects exactly one
/// (rule §4.4).
fn one_column(select: &BoundSelect, used: &str) -> Result<Option<DataType>> {
    match select.columns.as_slice() {
        [column] => Ok(column.data_type),
        columns => Err(Error::InvalidInput(format!(
            "a subquery {used} must select one column, this one selects {}",
            columns.len()
        ))),
    }
}

/// Subqueries and IN, bound apart from [`bind_in`] so that its stack frame, used once
/// per level of a deep expression, stays small.
#[inline(never)]
fn bind_set_expr(expr: &ast::Expr, ctx: &mut Ctx) -> Result<(BoundExpr, Option<DataType>)> {
    let type_error = |what: String| {
        Err(Error::InvalidInput(format!(
            "type error: {what}, in {expr}"
        )))
    };
    match expr {
        ast::Expr::Subquery(select) => {
            let (id, select, correlated) = bind_subquery(select, ctx)?;
            let data_type = one_column(&select, "used as a value")?;
            Ok((
                BoundExpr::Subquery(Box::new(BoundSubquery {
                    id,
                    kind: SubqueryKind::Scalar,
                    select,
                    correlated,
                })),
                data_type,
            ))
        }
        ast::Expr::Exists(select) => {
            let (id, select, correlated) = bind_subquery(select, ctx)?;
            Ok((
                BoundExpr::Subquery(Box::new(BoundSubquery {
                    id,
                    kind: SubqueryKind::Exists,
                    select,
                    correlated,
                })),
                Some(DataType::Boolean),
            ))
        }
        ast::Expr::In {
            expr: operand,
            set,
            negated,
        } => {
            let (x, xt) = bind_in(operand, ctx)?;
            let bound = match set {
                InSet::List(values) => {
                    // Every value has x's type; NULL fits any (rule §4.5).
                    let mut ty = xt;
                    let mut list = Vec::with_capacity(values.len());
                    for value in values {
                        let (v, vt) = bind_in(value, ctx)?;
                        match (ty, vt) {
                            (Some(a), Some(b)) if a != b => {
                                return type_error(format!(
                                    "IN compares {operand} with values of one type, but \
                                     {value} is {b}, not {a}"
                                ))
                            }
                            (None, Some(b)) => ty = Some(b),
                            _ => {}
                        }
                        list.push(v);
                    }
                    BoundExpr::InList {
                        expr: Box::new(x),
                        list,
                        negated: *negated,
                    }
                }
                InSet::Subquery(select) => {
                    let (id, select, correlated) = bind_subquery(select, ctx)?;
                    let ct = one_column(&select, "after IN")?;
                    if let (Some(a), Some(b)) = (xt, ct) {
                        if a != b {
                            return type_error(format!(
                                "cannot compare {a} with {b}: {operand} is {a}, and the \
                                 subquery selects {b}"
                            ));
                        }
                    }
                    BoundExpr::Subquery(Box::new(BoundSubquery {
                        id,
                        kind: SubqueryKind::In {
                            expr: Box::new(x),
                            negated: *negated,
                        },
                        select,
                        correlated,
                    }))
                }
            };
            Ok((bound, Some(DataType::Boolean)))
        }
        _ => Err(Error::InvalidInput(format!(
            "internal error: {expr} is not a subquery or IN"
        ))),
    }
}

fn bind_in(expr: &ast::Expr, ctx: &mut Ctx) -> Result<(BoundExpr, Option<DataType>)> {
    let type_error = |what: String| {
        Err(Error::InvalidInput(format!(
            "type error: {what}, in {expr}"
        )))
    };
    match expr {
        ast::Expr::Literal(l) => Ok(match l {
            Literal::Integer(n) => (
                BoundExpr::Literal(Value::Integer(*n)),
                Some(DataType::Integer),
            ),
            Literal::Text(s) => (
                BoundExpr::Literal(Value::Text(s.clone())),
                Some(DataType::Text),
            ),
            Literal::Boolean(b) => (
                BoundExpr::Literal(Value::Boolean(*b)),
                Some(DataType::Boolean),
            ),
            Literal::Null => (BoundExpr::Literal(Value::Null), None),
        }),
        ast::Expr::Column(column) => match ctx {
            Ctx::Values => Err(Error::InvalidInput(format!(
                "column {column} cannot be used here: VALUES has no row to read it from"
            ))),
            Ctx::Row { scope, sub, .. } => {
                if let Some(outer) = sub.outer_column(scope, column)? {
                    return Ok(outer);
                }
                let (i, ty) = scope.resolve(column)?;
                Ok((BoundExpr::Column(i), Some(ty)))
            }
            Ctx::Group {
                scope, keys, sub, ..
            } => {
                if let Some(outer) = sub.outer_column(scope, column)? {
                    return Ok(outer);
                }
                let (i, ty) = scope.resolve(column)?;
                match keys.iter().position(|&k| k == i) {
                    Some(p) => Ok((BoundExpr::Column(p), Some(ty))),
                    None => Err(Error::InvalidInput(format!(
                        "column {column} must be in GROUP BY or inside an aggregate"
                    ))),
                }
            }
        },
        ast::Expr::Unary { op, expr: operand } => {
            let (inner, ty) = bind_in(operand, ctx)?;
            let (want, bound) = match op {
                UnaryOp::Not => (DataType::Boolean, BoundExpr::Not(Box::new(inner))),
                UnaryOp::Neg => (DataType::Integer, BoundExpr::Neg(Box::new(inner))),
            };
            if let Some(t) = ty.filter(|t| *t != want) {
                let name = if *op == UnaryOp::Not { "NOT" } else { "minus" };
                return type_error(format!("{name} needs {want}, but {operand} is {t}"));
            }
            // `NOT NULL` and `-NULL` are still typed: they are a BOOLEAN / INTEGER NULL.
            Ok((bound, Some(want)))
        }
        ast::Expr::Call { name, args } => bind_call(expr, name, args, ctx),
        ast::Expr::Subquery(_) | ast::Expr::Exists(_) | ast::Expr::In { .. } => {
            bind_set_expr(expr, ctx)
        }
        ast::Expr::IsNull {
            expr: operand,
            negated,
        } => {
            let (inner, _) = bind_in(operand, ctx)?;
            Ok((
                BoundExpr::IsNull {
                    expr: Box::new(inner),
                    negated: *negated,
                },
                Some(DataType::Boolean),
            ))
        }
        ast::Expr::Binary { op, left, right } => {
            let (l, lt) = bind_in(left, ctx)?;
            let (r, rt) = bind_in(right, ctx)?;
            let result = match op {
                BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div => {
                    for (side, t) in [(left, lt), (right, rt)] {
                        if let Some(t) = t.filter(|t| *t != DataType::Integer) {
                            return type_error(format!(
                                "{} needs INTEGER, but {side} is {t}",
                                op.as_str()
                            ));
                        }
                    }
                    DataType::Integer
                }
                BinaryOp::And | BinaryOp::Or => {
                    for (side, t) in [(left, lt), (right, rt)] {
                        if let Some(t) = t.filter(|t| *t != DataType::Boolean) {
                            return type_error(format!(
                                "{} needs BOOLEAN, but {side} is {t}",
                                op.as_str()
                            ));
                        }
                    }
                    DataType::Boolean
                }
                _ => {
                    if let (Some(a), Some(b)) = (lt, rt) {
                        if a != b {
                            return type_error(format!(
                                "cannot compare {a} with {b} ({left} {} {right})",
                                op.as_str()
                            ));
                        }
                    }
                    DataType::Boolean
                }
            };
            Ok((
                BoundExpr::Binary {
                    op: *op,
                    left: Box::new(l),
                    right: Box::new(r),
                },
                Some(result),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustdb_sql::parse;

    fn users() -> TableSchema {
        TableSchema {
            id: 1,
            name: "users".into(),
            columns: vec![
                Column::new("id", DataType::Integer).primary_key(),
                Column::new("name", DataType::Text).not_null(),
                Column::new("active", DataType::Boolean),
                Column::new("age", DataType::Integer),
            ],
        }
    }

    fn schemas() -> Vec<TableSchema> {
        vec![users()]
    }

    fn bind_sql(sql: &str) -> Result<BoundStatement> {
        let statements = parse(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(statements.len(), 1);
        bind(&statements[0], &schemas())
    }

    fn ok(sql: &str) -> BoundStatement {
        bind_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
    }

    fn err(sql: &str) -> Error {
        match bind_sql(sql) {
            Ok(b) => panic!("{sql} bound, but should fail: {b:?}"),
            Err(e) => e,
        }
    }

    /// The error text, which must be `InvalidInput`.
    fn invalid(sql: &str) -> String {
        let e = err(sql);
        assert!(matches!(e, Error::InvalidInput(_)), "{sql}: {e}");
        e.to_string()
    }

    fn select(sql: &str) -> BoundSelect {
        match ok(sql) {
            BoundStatement::Select(s) => s,
            other => panic!("{other:?}"),
        }
    }

    fn grouping(s: &BoundSelect) -> &Grouping {
        s.grouping.as_ref().expect("a grouped SELECT")
    }

    fn texts<T: std::fmt::Display>(items: impl IntoIterator<Item = T>) -> Vec<String> {
        items.into_iter().map(|i| i.to_string()).collect()
    }

    #[test]
    fn grouped_select_binds_against_the_group_row() {
        // users: id #0, name #1, active #2, age #3.
        let s = select(
            "SELECT active, COUNT(*), SUM(age) * 2, MAX(name) AS top FROM users \
             WHERE age > 1 GROUP BY active HAVING COUNT(*) > 1 ORDER BY top DESC, active",
        );
        let g = grouping(&s);
        assert_eq!(g.keys, [2]);
        // COUNT(*) is used twice (select list and HAVING) but computed once.
        assert_eq!(texts(&g.aggregates), ["COUNT(*)", "SUM(#3)", "MAX(#1)"]);
        // Group row: [active, COUNT(*), SUM(age), MAX(name)].
        assert_eq!(
            texts(s.columns.iter().map(|c| &c.expr)),
            ["#0", "#1", "(#2 * 2)", "#3"]
        );
        assert_eq!(
            texts(s.columns.iter().map(|c| &c.name)),
            ["active", "COUNT(*)", "SUM(age) * 2", "top"]
        );
        assert_eq!(
            s.columns.iter().map(|c| c.data_type).collect::<Vec<_>>(),
            [
                Some(DataType::Boolean),
                Some(DataType::Integer),
                Some(DataType::Integer),
                Some(DataType::Text)
            ]
        );
        assert_eq!(g.having.as_ref().unwrap().to_string(), "(#1 > 1)");
        // WHERE still reads table rows.
        assert_eq!(s.filter.as_ref().unwrap().to_string(), "(#3 > 1)");
        // ORDER BY an alias of an aggregate, then a GROUP BY column, both in the group row.
        assert_eq!(
            s.order_by,
            [
                SortKey {
                    expr: BoundExpr::Column(3),
                    descending: true
                },
                SortKey {
                    expr: BoundExpr::Column(0),
                    descending: false
                }
            ]
        );
    }

    #[test]
    fn aggregates_without_group_by_make_one_group() {
        let s = select("SELECT COUNT(*), MIN(age), MAX(name), MAX(NULL), COUNT(active) FROM users");
        let g = grouping(&s);
        assert!(g.keys.is_empty() && g.having.is_none());
        assert_eq!(
            texts(&g.aggregates),
            ["COUNT(*)", "MIN(#3)", "MAX(#1)", "MAX(NULL)", "COUNT(#2)"]
        );
        assert_eq!(
            s.columns.iter().map(|c| c.data_type).collect::<Vec<_>>(),
            [
                Some(DataType::Integer),
                Some(DataType::Integer),
                Some(DataType::Text),
                None,
                Some(DataType::Integer)
            ]
        );
        // GROUP BY without aggregates groups too (one row per distinct value).
        let s = select("SELECT age FROM users GROUP BY age");
        assert_eq!(grouping(&s).keys, [3]);
        assert!(grouping(&s).aggregates.is_empty());
        // HAVING with an aggregate makes a SELECT grouped even without one in the list.
        assert!(select("SELECT 1 FROM users HAVING COUNT(*) > 1")
            .grouping
            .is_some());
        // A plain SELECT is not grouped.
        assert!(select("SELECT age FROM users").grouping.is_none());
    }

    #[test]
    fn grouping_rules_are_checked_before_running() {
        for (sql, want) in [
            // Rule 2: columns outside GROUP BY (decision D7).
            ("SELECT name, COUNT(*) FROM users GROUP BY age", "column name must be in GROUP BY or inside an aggregate"),
            ("SELECT name, COUNT(*) FROM users", "column name must be in GROUP BY"),
            ("SELECT COUNT(*) + age FROM users", "column age must be in GROUP BY"),
            ("SELECT age FROM users GROUP BY age HAVING name = 'x'", "column name must be in GROUP BY"),
            // Rule 1: where aggregates may appear.
            ("SELECT age FROM users WHERE COUNT(*) > 1", "aggregates are not allowed in WHERE (use HAVING to filter groups): COUNT(*)"),
            ("DELETE FROM users WHERE MIN(age) > 1", "aggregates are not allowed in WHERE"),
            ("UPDATE users SET age = MAX(age)", "aggregates are not allowed in UPDATE SET: MAX(age)"),
            ("INSERT INTO users VALUES (COUNT(*), 'a', NULL, NULL)", "aggregates are not allowed in VALUES: COUNT(*)"),
            ("SELECT SUM(COUNT(*)) FROM users", "aggregates are not allowed in an aggregate's argument: COUNT(*)"),
            // Rules 3 to 5.
            ("SELECT * FROM users GROUP BY age", "SELECT * cannot be used with GROUP BY or aggregates"),
            ("SELECT age FROM users HAVING age > 1", "HAVING needs GROUP BY or an aggregate (use WHERE"),
            ("SELECT age FROM users GROUP BY age HAVING COUNT(*)", "type error: HAVING needs a BOOLEAN, but COUNT(*) is INTEGER"),
            ("SELECT age FROM users GROUP BY age, age", "column age is listed twice in GROUP BY"),
            ("SELECT age FROM users GROUP BY nope", "table users has no column named nope"),
            // Rule 6: functions, arguments and types.
            ("SELECT SUM(name) FROM users", "type error: SUM needs INTEGER, but its argument is TEXT, in SUM(name)"),
            ("SELECT SUM(*) FROM users", "SUM(*) is not allowed: only COUNT takes *"),
            ("SELECT COUNT(age, id) FROM users", "COUNT takes one argument, but COUNT(age, id) gives 2"),
            ("SELECT MIN() FROM users", "MIN takes one argument, but MIN() gives 0"),
            ("SELECT AVG(age) FROM users", "AVG is not supported yet"),
            ("SELECT LOWER(name) FROM users", "unknown function LOWER"),
            ("SELECT age FROM users WHERE f(age)", "unknown function F"),
            ("SELECT MAX(age) > 'a' FROM users", "cannot compare INTEGER with TEXT"),
            ("SELECT COUNT(nope) FROM users", "table users has no column named nope"),
            // ORDER BY in a grouped SELECT (decision D4).
            ("SELECT age FROM users GROUP BY age ORDER BY name", "ORDER BY name: in a grouped SELECT, ORDER BY names a GROUP BY column or a select-list alias"),
            ("SELECT age AS x, id AS x FROM users ORDER BY x", "ORDER BY x is ambiguous"),
        ] {
            let e = invalid(sql);
            assert!(e.contains(want), "{sql}\n  got:  {e}\n  want: {want}");
        }
    }

    #[test]
    fn order_by_aliases() {
        // An alias wins over a table column of the same name (standard SQL).
        let s = select("SELECT -age AS age FROM users ORDER BY age");
        assert_eq!(s.order_by[0].expr.to_string(), "(- #3)");
        // Without the alias, the column.
        let s = select("SELECT -age FROM users ORDER BY age");
        assert_eq!(s.order_by[0].expr, BoundExpr::Column(3));
        // An alias of a GROUP BY column.
        let s = select("SELECT age AS a, COUNT(*) AS n FROM users GROUP BY age ORDER BY a, n DESC");
        assert_eq!(texts(s.order_by.iter().map(|k| &k.expr)), ["#0", "#1"]);
    }

    #[test]
    fn unknown_tables_and_columns() {
        for sql in [
            "SELECT * FROM nope",
            "INSERT INTO nope VALUES (1)",
            "UPDATE nope SET a = 1",
            "DELETE FROM nope",
            "DROP TABLE nope",
        ] {
            assert_eq!(invalid(sql), "invalid input: no table named nope", "{sql}");
        }
        for sql in [
            "SELECT nope FROM users",
            "SELECT id FROM users WHERE nope = 1",
            "SELECT id FROM users ORDER BY nope",
            "SELECT id + nope FROM users",
            "INSERT INTO users (id, name, nope) VALUES (1, 'a', 1)",
            "UPDATE users SET nope = 1",
            "UPDATE users SET age = nope",
            "DELETE FROM users WHERE nope IS NULL",
        ] {
            assert!(
                invalid(sql).contains("table users has no column named nope"),
                "{sql}"
            );
        }
        // Names are case-insensitive (the lexer lowercases them).
        assert!(bind_sql("SELECT ID, Name FROM USERS").is_ok());
    }

    #[test]
    fn select_columns_names_and_order() {
        let s = select("SELECT * FROM users");
        let names: Vec<_> = s.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["id", "name", "active", "age"]);
        assert_eq!(s.columns[3].expr, BoundExpr::Column(3));
        assert_eq!(s.columns[1].data_type, Some(DataType::Text));

        let s = select("SELECT name, id * 2, age AS years, NULL, id = 1 AS one FROM users ORDER BY age DESC, id LIMIT 3");
        let names: Vec<_> = s.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["name", "id * 2", "years", "NULL", "one"]);
        let types: Vec<_> = s.columns.iter().map(|c| c.data_type).collect();
        assert_eq!(
            types,
            [
                Some(DataType::Text),
                Some(DataType::Integer),
                Some(DataType::Integer),
                None,
                Some(DataType::Boolean)
            ]
        );
        // ORDER BY may use a column that is not selected.
        assert_eq!(
            s.order_by,
            [
                SortKey {
                    expr: BoundExpr::Column(3),
                    descending: true
                },
                SortKey {
                    expr: BoundExpr::Column(0),
                    descending: false
                }
            ]
        );
        assert_eq!(s.limit, Some(3));
        assert_eq!((s.from.table.as_str(), s.from.joins.len()), ("users", 0));
        // ORDER BY may name an alias (Phase 4b decision D4; Phase 4 refused it).
        let s = select("SELECT age + 1 AS years FROM users ORDER BY years DESC");
        assert_eq!(
            s.order_by,
            [SortKey {
                expr: s.columns[0].expr.clone(),
                descending: true
            }]
        );
    }

    #[test]
    fn where_must_be_boolean() {
        for sql in [
            "SELECT * FROM users WHERE active",
            "SELECT * FROM users WHERE age > 18 AND NOT active",
            "SELECT * FROM users WHERE NULL",
            "SELECT * FROM users WHERE name IS NULL OR age = NULL",
            "DELETE FROM users WHERE id = 1",
            "UPDATE users SET age = 1 WHERE active = TRUE",
        ] {
            assert!(bind_sql(sql).is_ok(), "{sql}");
        }
        assert_eq!(
            invalid("SELECT * FROM users WHERE age"),
            "invalid input: type error: WHERE needs a BOOLEAN, but age is INTEGER"
        );
        assert!(invalid("DELETE FROM users WHERE name")
            .contains("WHERE needs a BOOLEAN, but name is TEXT"));
        assert!(invalid("UPDATE users SET age = 1 WHERE 1 + 1").contains("but 1 + 1 is INTEGER"));
    }

    #[test]
    fn expression_type_rules() {
        let ty = |sql: &str| {
            let e = rustdb_sql::parse_expression(sql).unwrap();
            bind_expression(&e, Some(&users())).map(|(_, t)| t)
        };
        let type_err = |sql: &str| {
            let e = ty(sql).unwrap_err();
            assert!(matches!(e, Error::InvalidInput(_)));
            let text = e.to_string();
            assert!(text.contains("type error"), "{sql}: {text}");
            text
        };
        // Results.
        assert_eq!(ty("id + age * 2").unwrap(), Some(DataType::Integer));
        assert_eq!(ty("-age").unwrap(), Some(DataType::Integer));
        assert_eq!(ty("name = 'x'").unwrap(), Some(DataType::Boolean));
        assert_eq!(
            ty("active AND NOT active OR FALSE").unwrap(),
            Some(DataType::Boolean)
        );
        assert_eq!(ty("name IS NULL").unwrap(), Some(DataType::Boolean));
        assert_eq!(ty("active < TRUE").unwrap(), Some(DataType::Boolean));
        // NULL fits anywhere, and takes the type the operator gives.
        assert_eq!(ty("NULL").unwrap(), None);
        assert_eq!(ty("NULL + 1").unwrap(), Some(DataType::Integer));
        assert_eq!(ty("-NULL").unwrap(), Some(DataType::Integer));
        assert_eq!(ty("NOT NULL").unwrap(), Some(DataType::Boolean));
        assert_eq!(ty("NULL AND active").unwrap(), Some(DataType::Boolean));
        assert_eq!(ty("name = NULL").unwrap(), Some(DataType::Boolean));
        assert_eq!(ty("NULL = NULL").unwrap(), Some(DataType::Boolean));
        // Errors, and what they say.
        assert_eq!(
            type_err("name + 1"),
            "invalid input: type error: + needs INTEGER, but name is TEXT, in name + 1"
        );
        type_err("1 - TRUE");
        type_err("age * 'x'");
        type_err("age / active");
        assert!(type_err("-name").contains("minus needs INTEGER, but name is TEXT"));
        assert!(type_err("NOT age").contains("NOT needs BOOLEAN, but age is INTEGER"));
        assert!(type_err("age AND active").contains("AND needs BOOLEAN, but age is INTEGER"));
        type_err("active OR 'x'");
        assert!(type_err("id = '5'").contains("cannot compare INTEGER with TEXT (id = '5')"));
        type_err("name < 5");
        type_err("active = 1");
        type_err("(age > 1) = 1");
        // Inside a larger expression, the error names the smallest part that is
        // wrong, not the whole condition.
        assert!(type_err("age > 1 AND (name + 1 = 2 OR TRUE)")
            .ends_with("but name is TEXT, in name + 1"));
        assert!(type_err("NOT (age = 'x')").ends_with("(age = 'x'), in age = 'x'"));
        for sql in ["name + 1", "1 - TRUE", "id = '5'", "NOT age"] {
            assert!(type_err(sql).ends_with(&format!("in {sql}")), "{sql}");
        }
        // IS NULL accepts any type.
        for sql in [
            "age IS NULL",
            "name IS NOT NULL",
            "active IS NULL",
            "NULL IS NULL",
        ] {
            assert_eq!(ty(sql).unwrap(), Some(DataType::Boolean), "{sql}");
        }
    }

    #[test]
    fn insert_fills_every_column_in_table_order() {
        let BoundStatement::Insert { table, rows } =
            ok("INSERT INTO users (name, id) VALUES ('a', 1), ('b', 2 + 3)")
        else {
            panic!()
        };
        assert_eq!(table, "users");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].len(), 4);
        assert_eq!(rows[0][0], BoundExpr::Literal(1.into()));
        assert_eq!(rows[0][1], BoundExpr::Literal("a".into()));
        assert_eq!(rows[0][2], BoundExpr::Literal(Value::Null));
        assert_eq!(rows[0][3], BoundExpr::Literal(Value::Null));
        assert_eq!(
            rows[1][0]
                .eval(&[], &mut crate::expr::Env::detached())
                .unwrap(),
            5.into()
        );
        // Without a list: every column, in order. NULL is accepted for any type here;
        // NOT NULL is checked when the row is stored.
        assert!(bind_sql("INSERT INTO users VALUES (1, 'a', TRUE, 30)").is_ok());
        assert!(bind_sql("INSERT INTO users VALUES (1, 'a', NULL, NULL)").is_ok());
        assert!(bind_sql("INSERT INTO users VALUES (NULL, NULL, NULL, NULL)").is_ok());
    }

    #[test]
    fn insert_errors() {
        assert!(invalid("INSERT INTO users VALUES (1, 'a', TRUE)")
            .contains("row 1 of VALUES has 3 values, but 4 columns are being filled"));
        assert!(invalid("INSERT INTO users (id, name) VALUES (1, 'a'), (2)")
            .contains("row 2 of VALUES has 1 values, but 2 columns"));
        assert!(
            invalid("INSERT INTO users (id, name, id) VALUES (1, 'a', 2)")
                .contains("column id is listed twice")
        );
        assert!(invalid("INSERT INTO users (id, name) VALUES ('1', 'a')")
            .contains("type error: column users.id is INTEGER, but '1' is TEXT"));
        assert!(invalid("INSERT INTO users VALUES (1, 'a', 1, 30)")
            .contains("column users.active is BOOLEAN, but 1 is INTEGER"));
        assert!(
            invalid("INSERT INTO users (id, name) VALUES (1 + 'x', 'a')")
                .contains("+ needs INTEGER")
        );
        assert!(invalid("INSERT INTO users (id, name) VALUES (age, 'a')")
            .contains("column age cannot be used here: VALUES has no row"));
        // Leaving out a NOT NULL column (the primary key is NOT NULL too).
        for sql in [
            "INSERT INTO users (id) VALUES (1)",
            "INSERT INTO users (name) VALUES ('a')",
            "INSERT INTO users (active, age) VALUES (TRUE, 1)",
        ] {
            let e = err(sql);
            assert!(matches!(e, Error::Constraint(_)), "{sql}: {e}");
            assert!(
                e.to_string()
                    .contains("cannot be NULL, and the INSERT gives no value for it"),
                "{e}"
            );
        }
    }

    #[test]
    fn update_and_delete() {
        let BoundStatement::Update {
            table,
            assignments,
            filter,
            ..
        } = ok("UPDATE users SET age = age + 1, active = NOT active WHERE id = 1")
        else {
            panic!()
        };
        assert_eq!(table, "users");
        assert_eq!(assignments.iter().map(|a| a.0).collect::<Vec<_>>(), [3, 2]);
        assert!(filter.is_some());
        // The new value is computed from the old row.
        let row: Vec<Value> = vec![1.into(), "a".into(), true.into(), 41.into()];
        assert_eq!(
            assignments[0]
                .1
                .eval(&row, &mut crate::expr::Env::detached())
                .unwrap(),
            42.into()
        );
        assert_eq!(
            assignments[1]
                .1
                .eval(&row, &mut crate::expr::Env::detached())
                .unwrap(),
            false.into()
        );

        assert!(invalid("UPDATE users SET age = 1, age = 2").contains("column age is set twice"));
        assert!(invalid("UPDATE users SET age = 'x'")
            .contains("column users.age is INTEGER, but 'x' is TEXT"));
        assert!(invalid("UPDATE users SET name = id")
            .contains("column users.name is TEXT, but id is INTEGER"));
        // SET col = NULL binds; a NOT NULL column refuses it when the row is stored.
        assert!(bind_sql("UPDATE users SET name = NULL").is_ok());

        assert_eq!(
            ok("DELETE FROM users"),
            BoundStatement::Delete {
                table: "users".into(),
                filter: None,
                facts: TableFacts {
                    width: users().columns.len(),
                    ..TableFacts::default()
                },
            }
        );
    }

    #[test]
    fn create_drop_and_create_database() {
        let BoundStatement::CreateTable { name, columns } =
            ok("CREATE TABLE t (a INTEGER PRIMARY KEY, b TEXT NOT NULL, c BOOLEAN)")
        else {
            panic!()
        };
        assert_eq!(name, "t");
        assert_eq!(
            columns,
            [
                Column::new("a", DataType::Integer).primary_key(),
                Column::new("b", DataType::Text).not_null(),
                Column::new("c", DataType::Boolean),
            ]
        );
        assert!(columns[0].not_null, "PRIMARY KEY implies NOT NULL");
        // CREATE TABLE does not look the name up; the catalog refuses duplicates.
        assert!(bind_sql("CREATE TABLE users (a INTEGER)").is_ok());
        assert_eq!(
            ok("DROP TABLE users"),
            BoundStatement::DropTable {
                name: "users".into()
            }
        );
        assert_eq!(
            ok("CREATE DATABASE shop"),
            BoundStatement::CreateDatabase {
                name: "shop".into()
            }
        );
    }
}
