//! Binder: syntax tree → bound statement (design note §6).
//!
//! The parser only knows that text is well-formed SQL. The binder checks it against
//! the database:
//! - every table and column named exists; column names become row positions;
//! - every expression is well-typed: arithmetic on INTEGER, `AND OR NOT` on BOOLEAN,
//!   comparisons between values of the same type, WHERE is BOOLEAN, INSERT and SET
//!   values match their column. NULL fits anywhere. There are no implicit conversions;
//! - INSERT column lists have no duplicates, every VALUES row has the right number of
//!   values, and a NOT NULL column cannot be left out.
//!
//! All of this happens before any row is read or written, so these mistakes never
//! leave a statement half done. What the binder cannot know (a value that turns out
//! NULL, a key another row has, an overflow) is checked when the statement runs.
//!
//! Errors: a wrong name, type or count is `InvalidInput`; leaving out a NOT NULL
//! column is `Constraint`.

use std::collections::HashSet;

use rustdb_catalog::{Column, DataType, Database, TableSchema, Value};
use rustdb_common::{Error, Result};
use rustdb_sql::{ast, BinaryOp, Literal, SelectItem, Statement, TypeName, UnaryOp};

use crate::expr::BoundExpr;

/// Where the binder finds table definitions. [`Database`] is one; tests use a list.
pub trait Schemas {
    /// The table called `name` (already lowercase), if there is one.
    fn table(&self, name: &str) -> Option<&TableSchema>;
}

impl Schemas for Database {
    fn table(&self, name: &str) -> Option<&TableSchema> {
        // `Database::table` fails only for an unknown name.
        Database::table(self, name).ok()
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
    Select(BoundSelect),
    /// `(column position, new value)`; each column at most once.
    Update {
        table: String,
        assignments: Vec<(usize, BoundExpr)>,
        filter: Option<BoundExpr>,
    },
    Delete {
        table: String,
        filter: Option<BoundExpr>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct BoundSelect {
    pub table: String,
    pub columns: Vec<OutputColumn>,
    pub filter: Option<BoundExpr>,
    pub order_by: Vec<SortKey>,
    pub limit: Option<u64>,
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

/// ORDER BY one table column (which need not be selected).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SortKey {
    pub column: usize,
    pub descending: bool,
}

/// Binds one parsed statement against the tables in `schemas`.
pub fn bind(statement: &Statement, schemas: &dyn Schemas) -> Result<BoundStatement> {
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
            rows,
        } => bind_insert(table(schemas, name)?, columns.as_deref(), rows),
        Statement::Select(select) => {
            bind_select(table(schemas, &select.from)?, select).map(BoundStatement::Select)
        }
        Statement::Update {
            table: name,
            assignments,
            filter,
        } => {
            let schema = table(schemas, name)?;
            let mut seen = HashSet::new();
            let mut bound = Vec::with_capacity(assignments.len());
            for (name, value) in assignments {
                let i = column_index(schema, name)?;
                if !seen.insert(i) {
                    return Err(Error::InvalidInput(format!("column {name} is set twice")));
                }
                let expr = bind_value(&schema.columns[i], schema, value, Some(schema))?;
                bound.push((i, expr));
            }
            Ok(BoundStatement::Update {
                table: schema.name.clone(),
                assignments: bound,
                filter: bind_filter(schema, filter.as_ref())?,
            })
        }
        Statement::Delete {
            table: name,
            filter,
        } => {
            let schema = table(schemas, name)?;
            Ok(BoundStatement::Delete {
                table: schema.name.clone(),
                filter: bind_filter(schema, filter.as_ref())?,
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

fn bind_insert(
    schema: &TableSchema,
    columns: Option<&[String]>,
    rows: &[Vec<ast::Expr>],
) -> Result<BoundStatement> {
    // Which table column each VALUES position fills.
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
            full[i] = bind_value(&schema.columns[i], schema, value, None)?;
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
    scope: Option<&TableSchema>,
) -> Result<BoundExpr> {
    let (expr, ty) = bind_expression(value, scope)?;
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

fn bind_filter(schema: &TableSchema, filter: Option<&ast::Expr>) -> Result<Option<BoundExpr>> {
    let Some(filter) = filter else {
        return Ok(None);
    };
    let (expr, ty) = bind_expression(filter, Some(schema))?;
    match ty {
        None | Some(DataType::Boolean) => Ok(Some(expr)),
        Some(t) => Err(Error::InvalidInput(format!(
            "type error: WHERE needs a BOOLEAN, but {filter} is {t}"
        ))),
    }
}

fn bind_select(schema: &TableSchema, select: &ast::Select) -> Result<BoundSelect> {
    if !select.group_by.is_empty() || select.having.is_some() {
        return Err(Error::NotImplemented(
            "GROUP BY and HAVING (Phase 4b part 1, step 2)",
        ));
    }
    let mut columns = Vec::new();
    for item in &select.items {
        match item {
            SelectItem::Wildcard => {
                for (i, c) in schema.columns.iter().enumerate() {
                    columns.push(OutputColumn {
                        name: c.name.clone(),
                        expr: BoundExpr::Column(i),
                        data_type: Some(c.data_type),
                    });
                }
            }
            SelectItem::Expr { expr, alias } => {
                let (bound, data_type) = bind_expression(expr, Some(schema))?;
                let name = match (alias, expr) {
                    (Some(alias), _) => alias.clone(),
                    (None, ast::Expr::Column(name)) => name.clone(),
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
    let order_by = select
        .order_by
        .iter()
        .map(|o| {
            Ok(SortKey {
                column: column_index(schema, &o.column)?,
                descending: o.descending,
            })
        })
        .collect::<Result<_>>()?;
    Ok(BoundSelect {
        table: schema.name.clone(),
        columns,
        filter: bind_filter(schema, select.filter.as_ref())?,
        order_by,
        limit: select.limit,
    })
}

/// Binds an expression. `scope` is the table whose columns it may name; `None` where
/// no row exists (INSERT values). Returns the bound expression and its type: `None`
/// for an expression that is always NULL (`NULL`, `-NULL`, `NULL + NULL`).
pub fn bind_expression(
    expr: &ast::Expr,
    scope: Option<&TableSchema>,
) -> Result<(BoundExpr, Option<DataType>)> {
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
        ast::Expr::Column(name) => {
            let Some(schema) = scope else {
                return Err(Error::InvalidInput(format!(
                    "column {name} cannot be used here: VALUES has no row to read it from"
                )));
            };
            let i = column_index(schema, name)?;
            Ok((BoundExpr::Column(i), Some(schema.columns[i].data_type)))
        }
        ast::Expr::Unary { op, expr: operand } => {
            let (inner, ty) = bind_expression(operand, scope)?;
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
        // Aggregates are bound in Phase 4b part 1, step 2.
        ast::Expr::Call { .. } => Err(Error::NotImplemented(
            "function calls and aggregates (Phase 4b part 1, step 2)",
        )),
        ast::Expr::IsNull {
            expr: operand,
            negated,
        } => {
            let (inner, _) = bind_expression(operand, scope)?;
            Ok((
                BoundExpr::IsNull {
                    expr: Box::new(inner),
                    negated: *negated,
                },
                Some(DataType::Boolean),
            ))
        }
        ast::Expr::Binary { op, left, right } => {
            let (l, lt) = bind_expression(left, scope)?;
            let (r, rt) = bind_expression(right, scope)?;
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
                    column: 3,
                    descending: true
                },
                SortKey {
                    column: 0,
                    descending: false
                }
            ]
        );
        assert_eq!(s.limit, Some(3));
        assert_eq!(s.table, "users");
        // ORDER BY names table columns, not aliases.
        assert!(invalid("SELECT age AS years FROM users ORDER BY years")
            .contains("no column named years"));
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
        assert_eq!(rows[1][0].eval(&[]).unwrap(), 5.into());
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
        } = ok("UPDATE users SET age = age + 1, active = NOT active WHERE id = 1")
        else {
            panic!()
        };
        assert_eq!(table, "users");
        assert_eq!(assignments.iter().map(|a| a.0).collect::<Vec<_>>(), [3, 2]);
        assert!(filter.is_some());
        // The new value is computed from the old row.
        let row: Vec<Value> = vec![1.into(), "a".into(), true.into(), 41.into()];
        assert_eq!(assignments[0].1.eval(&row).unwrap(), 42.into());
        assert_eq!(assignments[1].1.eval(&row).unwrap(), false.into());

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
                filter: None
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
