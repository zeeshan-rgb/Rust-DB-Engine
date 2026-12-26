//! Bound expressions and how they are evaluated (design note §7).
//!
//! A [`BoundExpr`] is what the binder makes of a parsed expression: column names are
//! now positions in the row, and the types have been checked. Evaluating it against
//! one row, in an [`Env`], gives a [`Value`].
//!
//! Rules:
//! - **NULL:** arithmetic, comparisons, `NOT` and unary minus with a NULL operand give
//!   NULL. `AND` and `OR` follow SQL's three-valued truth tables. `IS [NOT] NULL` never
//!   gives NULL.
//! - **AND / OR stop early, left to right:** `FALSE AND x` is FALSE and `TRUE OR x` is
//!   TRUE without evaluating `x`. So `b <> 0 AND a / b > 1` never divides by zero.
//! - **REAL** (Phase 13): 64-bit floating point. A result that is infinite or not a number
//!   is an error. An INTEGER next to a REAL was converted by the binder.
//! - **INTEGER:** 64-bit; overflow is an error, never a silent wrap. `/` truncates
//!   toward zero; division by zero is an error.
//! - **TEXT** compares byte by byte (case-sensitive); **BOOLEAN**: FALSE < TRUE.
//! - **`x IN (set)`** (Phase 4b part 3 decision D5): TRUE if a value in the set equals
//!   `x`; otherwise NULL if `x` is NULL or the set holds a NULL; otherwise FALSE. An
//!   empty set gives FALSE, even for a NULL `x`. `NOT IN` is `NOT (x IN (set))`. List
//!   values are evaluated left to right until one matches.
//!
//! The binder guarantees operand types. If one is wrong anyway (a bug), evaluation
//! returns an "internal error" instead of panicking.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use rustdb_catalog::{DataType, Database, Row, Value};
use rustdb_common::{Error, Result};
use rustdb_sql::BinaryOp;

use crate::binder::BoundSelect;
use crate::executor::{SubqueryState, Triggers};
use crate::functions::{self, Builtin};
use crate::planner::{Actuals, Optimizer};

/// An expression whose names are resolved and whose types are checked.
#[derive(Debug, Clone, PartialEq)]
pub enum BoundExpr {
    Literal(Value),
    /// The value of the row's column at this position.
    Column(usize),
    Not(Box<BoundExpr>),
    /// Arithmetic minus.
    Neg(Box<BoundExpr>),
    Binary {
        op: BinaryOp,
        left: Box<BoundExpr>,
        right: Box<BoundExpr>,
    },
    /// `IS NULL`, or `IS NOT NULL` when `negated`.
    IsNull {
        expr: Box<BoundExpr>,
        negated: bool,
    },
    /// `x [NOT] IN (v, ...)`.
    InList {
        expr: Box<BoundExpr>,
        list: Vec<BoundExpr>,
        negated: bool,
    },
    /// Column `column` of the row of a query around this one (Phase 4b part 3 §6):
    /// `level` 1 is the query directly around, 2 the one around that, and so on.
    Outer {
        level: usize,
        column: usize,
    },
    /// A subquery, used as a value, with EXISTS or with IN.
    Subquery(Box<BoundSubquery>),
    /// A conversion: written as CAST, or put in by the binder.
    Cast {
        expr: Box<BoundExpr>,
        to: DataType,
    },
    /// A function that comes with RustDB.
    Call {
        function: Builtin,
        args: Vec<BoundExpr>,
    },
    /// A function made with CREATE FUNCTION.
    Apply(Box<Apply>),
}

/// A call of a function made with CREATE FUNCTION: each argument is worked out once, and
/// the body reads them as its row.
#[derive(Debug, Clone, PartialEq)]
pub struct Apply {
    pub name: String,
    pub args: Vec<BoundExpr>,
    /// Shared by all calls in a statement.
    pub body: Arc<BoundExpr>,
}

/// A subquery and how its result is used (Phase 4b part 3 design note §5, §6).
#[derive(Debug, Clone, PartialEq)]
pub struct BoundSubquery {
    /// `$1`, `$2`, ... in plans: numbered in the order they are written, outermost
    /// first, across the whole statement.
    pub id: usize,
    pub kind: SubqueryKind,
    pub select: BoundSelect,
    /// Whether it uses a column of a query around it (also through a subquery inside
    /// it). A correlated subquery runs again for each row; any other runs once.
    pub correlated: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SubqueryKind {
    /// `(SELECT ...)`: the value of its one column, NULL for no rows.
    Scalar,
    /// `EXISTS (SELECT ...)`.
    Exists,
    /// `expr [NOT] IN (SELECT ...)`: `expr` reads the row around the subquery.
    In { expr: Box<BoundExpr>, negated: bool },
}

impl BoundExpr {
    /// The subqueries in this expression, in the order written; not those inside
    /// them.
    pub fn subqueries(&self) -> Vec<&BoundSubquery> {
        let mut out = Vec::new();
        self.collect_subqueries(&mut out);
        out
    }

    fn collect_subqueries<'e>(&'e self, out: &mut Vec<&'e BoundSubquery>) {
        match self {
            BoundExpr::Literal(_) | BoundExpr::Column(_) | BoundExpr::Outer { .. } => {}
            BoundExpr::Not(e)
            | BoundExpr::Neg(e)
            | BoundExpr::IsNull { expr: e, .. }
            | BoundExpr::Cast { expr: e, .. } => e.collect_subqueries(out),
            // A function's body holds none.
            BoundExpr::Call { args, .. } => {
                args.iter().for_each(|e| e.collect_subqueries(out));
            }
            BoundExpr::Apply(apply) => {
                apply.args.iter().for_each(|e| e.collect_subqueries(out));
            }
            BoundExpr::Binary { left, right, .. } => {
                left.collect_subqueries(out);
                right.collect_subqueries(out);
            }
            BoundExpr::InList { expr, list, .. } => {
                expr.collect_subqueries(out);
                for e in list {
                    e.collect_subqueries(out);
                }
            }
            BoundExpr::Subquery(sub) => {
                if let SubqueryKind::In { expr, .. } = &sub.kind {
                    expr.collect_subqueries(out);
                }
                out.push(sub);
            }
        }
    }
}

/// What evaluation needs besides the row (Phase 4b part 3 design note §6): the
/// database a statement runs against, the rows of the queries around a running
/// subquery, and what the statement's subqueries have found so far. Operators get it
/// in `next`, and pass it to the expressions they evaluate. One `Env` lives for one
/// statement.
///
/// An environment without a database ([`Env::detached`]) is enough for an expression
/// that reads no table, such as `1 + 2`, and for tests.
pub struct Env<'a> {
    db: Option<&'a mut Database>,
    /// The rows of the queries around the subquery running now, innermost last:
    /// `Outer { level: 1, .. }` reads the last one.
    pub(crate) outer: Vec<Row>,
    /// Per subquery number: its plan, and, once known, the answer of one that is not
    /// correlated.
    pub(crate) subqueries: HashMap<usize, SubqueryState>,
    /// Per subquery number: how many times it has run.
    pub(crate) runs: HashMap<usize, u64>,
    /// How SELECTs, subqueries among them, are planned.
    pub optimizer: Optimizer,
    /// For EXPLAIN ANALYZE: what each step did.
    pub(crate) meter: Option<Rc<RefCell<Actuals>>>,
    /// How many bytes of rows the statement may still keep in memory.
    pub memory: Option<usize>,
    /// How many triggers are running, each because of the one before.
    pub(crate) trigger_depth: usize,
    /// The triggers looked up so far.
    pub(crate) triggers: Triggers,
}

impl<'a> Env<'a> {
    /// The environment of a statement running against `db`.
    pub fn new(db: &'a mut Database) -> Env<'a> {
        Env {
            db: Some(db),
            ..Env::detached()
        }
    }

    /// An environment with no database.
    pub fn detached() -> Env<'static> {
        Env {
            db: None,
            outer: Vec::new(),
            subqueries: HashMap::new(),
            runs: HashMap::new(),
            optimizer: Optimizer::Auto,
            meter: None,
            memory: None,
            trigger_depth: 0,
            triggers: Triggers::new(),
        }
    }

    /// Counts a row that is kept in memory (a sort, a join's table, a result) towards the
    /// statement's limit. Returns the bytes counted, for [`Env::give_back`].
    pub(crate) fn keep(&mut self, row: &[Value]) -> Result<usize> {
        let Some(left) = self.memory.as_mut() else {
            return Ok(0);
        };
        let texts = row.iter().map(|v| match v {
            Value::Text(t) | Value::Json(t) => t.len(),
            Value::Vector(v) => std::mem::size_of_val(v.as_slice()),
            _ => 0,
        });
        let size = std::mem::size_of::<Row>() + std::mem::size_of_val(row) + texts.sum::<usize>();
        *left = left.checked_sub(size).ok_or_else(|| {
            Error::InvalidInput(
                "the statement needs more memory than the server allows: \
                 select fewer rows (WHERE, LIMIT)"
                    .into(),
            )
        })?;
        Ok(size)
    }

    /// Rows kept before were dropped again.
    pub(crate) fn give_back(&mut self, bytes: usize) {
        if let Some(left) = self.memory.as_mut() {
            *left += bytes;
        }
    }

    /// How many times subquery `$id` has run in this environment.
    pub fn runs(&self, id: usize) -> u64 {
        self.runs.get(&id).copied().unwrap_or(0)
    }

    /// Column `column` of the row `level` queries out.
    fn outer_value(&self, level: usize, column: usize) -> Result<Value> {
        self.outer
            .len()
            .checked_sub(level)
            .and_then(|i| self.outer[i].get(column))
            .cloned()
            .ok_or_else(|| {
                internal(format!(
                    "outer column {column} at level {level}, with {} rows around",
                    self.outer.len()
                ))
            })
    }

    /// The database; an internal error when there is none.
    pub fn db(&mut self) -> Result<&mut Database> {
        self.db
            .as_deref_mut()
            .ok_or_else(|| internal("a table was read without a database".into()))
    }
}

impl BoundExpr {
    /// Evaluates the expression for one row (`row[i]` is column `i`). Expressions
    /// without columns, such as INSERT values, are evaluated with an empty row.
    pub fn eval(&self, row: &[Value], env: &mut Env) -> Result<Value> {
        match self {
            BoundExpr::Literal(v) => Ok(v.clone()),
            BoundExpr::Column(i) => column(*i, row),
            BoundExpr::Not(e) => not(e, row, env),
            BoundExpr::Neg(e) => minus(e, row, env),
            BoundExpr::IsNull { expr, negated } => is_null(expr, *negated, row, env),
            BoundExpr::Binary { op, left, right } => match op {
                BinaryOp::And => and(left, right, row, env),
                BinaryOp::Or => or(left, right, row, env),
                _ => both(*op, left, right, row, env),
            },
            BoundExpr::InList {
                expr,
                list,
                negated,
            } => in_list(expr, list, *negated, row, env),
            BoundExpr::Outer { level, column } => env.outer_value(*level, *column),
            BoundExpr::Subquery(sub) => crate::executor::subquery(sub, row, env),
            BoundExpr::Cast { expr, to } => cast(expr, *to, row, env),
            BoundExpr::Call { function, args } => functions::call(*function, args, row, env),
            BoundExpr::Apply(apply) => apply.eval(row, env),
        }
    }
}

// The parts of [`BoundExpr::eval`], apart so that its stack frame, used once per level of
// a deep expression, stays small also in a build without optimization.

#[inline(always)]
fn column(i: usize, row: &[Value]) -> Result<Value> {
    match row.get(i) {
        Some(value) => Ok(value.clone()),
        None => Err(no_column(i, row)),
    }
}

#[cold]
#[inline(never)]
fn no_column(i: usize, row: &[Value]) -> Error {
    internal(format!("column {i} asked of a row of {} values", row.len()))
}

#[inline(never)]
fn not(e: &BoundExpr, row: &[Value], env: &mut Env) -> Result<Value> {
    Ok(match truth(e.eval(row, env)?, "NOT")? {
        None => Value::Null,
        Some(b) => Value::Boolean(!b),
    })
}

#[inline(never)]
fn minus(e: &BoundExpr, row: &[Value], env: &mut Env) -> Result<Value> {
    match e.eval(row, env)? {
        Value::Null => Ok(Value::Null),
        Value::Integer(n) => n
            .checked_neg()
            .map(Value::Integer)
            .ok_or_else(|| overflow(format!("-({n})"))),
        Value::Real(r) => Value::real(-r),
        other => Err(internal(format!("minus applied to {other}"))),
    }
}

#[inline(never)]
fn is_null(e: &BoundExpr, negated: bool, row: &[Value], env: &mut Env) -> Result<Value> {
    Ok(Value::Boolean(e.eval(row, env)?.is_null() != negated))
}

fn both(
    op: BinaryOp,
    left: &BoundExpr,
    right: &BoundExpr,
    row: &[Value],
    env: &mut Env,
) -> Result<Value> {
    apply(op, left.eval(row, env)?, right.eval(row, env)?)
}

#[inline(never)]
fn cast(e: &BoundExpr, to: DataType, row: &[Value], env: &mut Env) -> Result<Value> {
    functions::cast_value(e.eval(row, env)?, to)
}

impl Apply {
    #[inline(never)]
    fn eval(&self, row: &[Value], env: &mut Env) -> Result<Value> {
        // Functions that call functions can take long for a single row.
        if let Some(db) = &mut env.db {
            db.check_stop()?;
        }
        let args = self.args.iter().map(|e| e.eval(row, env));
        let args = args.collect::<Result<Row>>()?;
        self.body.eval(&args, env)
    }
}

/// `x [NOT] IN (v, ...)`, apart from [`BoundExpr::eval`] so that its stack frame, used
/// once per level of a deep expression, stays small.
#[inline(never)]
fn in_list(
    expr: &BoundExpr,
    list: &[BoundExpr],
    negated: bool,
    row: &[Value],
    env: &mut Env,
) -> Result<Value> {
    let x = expr.eval(row, env)?;
    let mut found = false;
    let mut has_null = false;
    if !x.is_null() {
        for e in list {
            let v = e.eval(row, env)?;
            if v.is_null() {
                has_null = true;
            } else if compare(&x, &v)? == Ordering::Equal {
                found = true;
                break;
            }
        }
    }
    Ok(in_result(
        found,
        x.is_null(),
        has_null,
        list.is_empty(),
        negated,
    ))
}

/// The value of `x [NOT] IN (set)` (decision D5), given whether a value equal to `x`
/// was found, whether `x` is NULL, whether the set holds a NULL, and whether it is
/// empty.
pub(crate) fn in_result(
    found: bool,
    x_null: bool,
    set_has_null: bool,
    set_empty: bool,
    negated: bool,
) -> Value {
    let result = if found {
        Some(true)
    } else if set_empty {
        Some(false)
    } else if x_null || set_has_null {
        None
    } else {
        Some(false)
    };
    match result {
        None => Value::Null,
        Some(b) => Value::Boolean(b != negated),
    }
}

impl std::fmt::Display for BoundExpr {
    /// For plans and debugging: column `i` prints as `#i`, and every operator is
    /// bracketed, so the grouping is always visible: `(#3 > 18)`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BoundExpr::Literal(v) => write!(f, "{v}"),
            BoundExpr::Column(i) => write!(f, "#{i}"),
            BoundExpr::Not(e) => write!(f, "(NOT {e})"),
            BoundExpr::Neg(e) => write!(f, "(- {e})"),
            BoundExpr::Binary { op, left, right } => {
                write!(f, "({left} {} {right})", op.as_str())
            }
            BoundExpr::IsNull { expr, negated } => {
                let not = if *negated { " NOT" } else { "" };
                write!(f, "({expr} IS{not} NULL)")
            }
            BoundExpr::InList {
                expr,
                list,
                negated,
            } => {
                let not = if *negated { " NOT" } else { "" };
                write!(f, "({expr}{not} IN (")?;
                for (i, e) in list.iter().enumerate() {
                    let sep = if i == 0 { "" } else { ", " };
                    write!(f, "{sep}{e}")?;
                }
                f.write_str("))")
            }
            // `outer #0`: column 0 of the row around; `outer(2) #0`: two levels out.
            BoundExpr::Outer { level: 1, column } => write!(f, "outer #{column}"),
            BoundExpr::Outer { level, column } => write!(f, "outer({level}) #{column}"),
            BoundExpr::Cast { expr, to } => write!(f, "CAST({expr} AS {to})"),
            BoundExpr::Call { function, args } => write_call(f, function.as_str(), args),
            BoundExpr::Apply(apply) => write_call(f, &apply.name, &apply.args),
            BoundExpr::Subquery(sub) => match &sub.kind {
                SubqueryKind::Scalar => write!(f, "${}", sub.id),
                SubqueryKind::Exists => write!(f, "(EXISTS ${})", sub.id),
                SubqueryKind::In { expr, negated } => {
                    let not = if *negated { " NOT" } else { "" };
                    write!(f, "({expr}{not} IN ${})", sub.id)
                }
            },
        }
    }
}

fn write_call(f: &mut std::fmt::Formatter<'_>, name: &str, args: &[BoundExpr]) -> std::fmt::Result {
    write!(f, "{name}(")?;
    for (i, e) in args.iter().enumerate() {
        let sep = if i == 0 { "" } else { ", " };
        write!(f, "{sep}{e}")?;
    }
    f.write_str(")")
}

/// A BOOLEAN or NULL value as `Some(bool)` / `None`.
fn truth(value: Value, op: &str) -> Result<Option<bool>> {
    match value {
        Value::Null => Ok(None),
        Value::Boolean(b) => Ok(Some(b)),
        other => Err(internal(format!("{op} applied to {other}"))),
    }
}

/// `left AND right`: FALSE if either side is FALSE, else NULL if either is NULL,
/// else TRUE. The right side is not evaluated when the left is FALSE.
fn and(left: &BoundExpr, right: &BoundExpr, row: &[Value], env: &mut Env) -> Result<Value> {
    let l = truth(left.eval(row, env)?, "AND")?;
    if l == Some(false) {
        return Ok(Value::Boolean(false));
    }
    let r = truth(right.eval(row, env)?, "AND")?;
    Ok(match (l, r) {
        (_, Some(false)) => Value::Boolean(false),
        (Some(true), Some(true)) => Value::Boolean(true),
        _ => Value::Null,
    })
}

/// `left OR right`: TRUE if either side is TRUE, else NULL if either is NULL, else
/// FALSE. The right side is not evaluated when the left is TRUE.
fn or(left: &BoundExpr, right: &BoundExpr, row: &[Value], env: &mut Env) -> Result<Value> {
    let l = truth(left.eval(row, env)?, "OR")?;
    if l == Some(true) {
        return Ok(Value::Boolean(true));
    }
    let r = truth(right.eval(row, env)?, "OR")?;
    Ok(match (l, r) {
        (_, Some(true)) => Value::Boolean(true),
        (Some(false), Some(false)) => Value::Boolean(false),
        _ => Value::Null,
    })
}

/// An arithmetic or comparison operator applied to two values. NULL on either side
/// gives NULL (before any other check, so `NULL / 0` is NULL).
fn apply(op: BinaryOp, l: Value, r: Value) -> Result<Value> {
    if l.is_null() || r.is_null() {
        return Ok(Value::Null);
    }
    if let (Value::Real(a), Value::Real(b)) = (&l, &r) {
        let (a, b) = (*a, *b);
        let result = match op {
            BinaryOp::Add => Some(a + b),
            BinaryOp::Sub => Some(a - b),
            BinaryOp::Mul => Some(a * b),
            BinaryOp::Div if b == 0.0 => {
                return Err(Error::InvalidInput(format!("division by zero: {l} / 0.0")))
            }
            BinaryOp::Div => Some(a / b),
            _ => None,
        };
        if let Some(result) = result {
            return Value::real(result).map_err(|_| {
                Error::InvalidInput(format!("REAL overflow: {l} {} {r}", op.as_str()))
            });
        }
    }
    let ints = |l: &Value, r: &Value| match (l, r) {
        (Value::Integer(a), Value::Integer(b)) => Ok((*a, *b)),
        _ => Err(internal(format!("{l} {} {r}", op.as_str()))),
    };
    let checked = |result: Option<i64>, a: i64, b: i64| {
        result
            .map(Value::Integer)
            .ok_or_else(|| overflow(format!("{a} {} {b}", op.as_str())))
    };
    match op {
        BinaryOp::Add => {
            let (a, b) = ints(&l, &r)?;
            checked(a.checked_add(b), a, b)
        }
        BinaryOp::Sub => {
            let (a, b) = ints(&l, &r)?;
            checked(a.checked_sub(b), a, b)
        }
        BinaryOp::Mul => {
            let (a, b) = ints(&l, &r)?;
            checked(a.checked_mul(b), a, b)
        }
        BinaryOp::Div => {
            let (a, b) = ints(&l, &r)?;
            if b == 0 {
                return Err(Error::InvalidInput(format!("division by zero: {a} / 0")));
            }
            // Truncates toward zero. Only i64::MIN / -1 overflows.
            checked(a.checked_div(b), a, b)
        }
        BinaryOp::Eq
        | BinaryOp::NotEq
        | BinaryOp::Lt
        | BinaryOp::LtEq
        | BinaryOp::Gt
        | BinaryOp::GtEq => {
            let ord = compare(&l, &r)?;
            Ok(Value::Boolean(match op {
                BinaryOp::Eq => ord == Ordering::Equal,
                BinaryOp::NotEq => ord != Ordering::Equal,
                BinaryOp::Lt => ord == Ordering::Less,
                BinaryOp::LtEq => ord != Ordering::Greater,
                BinaryOp::Gt => ord == Ordering::Greater,
                _ => ord != Ordering::Less,
            }))
        }
        BinaryOp::And | BinaryOp::Or => Err(internal(format!(
            "{} reached the arithmetic code",
            op.as_str()
        ))),
    }
}

/// Orders two non-NULL values of the same type: numbers by value, TEXT byte by byte
/// (so `'B' < 'a'`, and `'z' < 'é'`), FALSE before TRUE. Used by comparisons, and by
/// ORDER BY in step 4. Values of different types, or NULL, are an internal error: the
/// binder never lets them meet.
pub fn compare(a: &Value, b: &Value) -> Result<Ordering> {
    match (a, b) {
        (Value::Integer(x), Value::Integer(y)) => Ok(x.cmp(y)),
        (Value::Text(x), Value::Text(y)) => Ok(x.as_bytes().cmp(y.as_bytes())),
        (Value::Boolean(x), Value::Boolean(y)) => Ok(x.cmp(y)),
        // Neither is ever NaN, nor -0.0.
        (Value::Real(x), Value::Real(y)) => Ok(x.total_cmp(y)),
        _ => Err(internal(format!("cannot compare {a} with {b}"))),
    }
}

fn overflow(what: String) -> Error {
    Error::InvalidInput(format!("integer overflow: {what}"))
}

/// Something the binder should have prevented.
fn internal(what: String) -> Error {
    Error::InvalidInput(format!("internal error: {what}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lit(v: impl Into<Value>) -> BoundExpr {
        BoundExpr::Literal(v.into())
    }

    const NULL: BoundExpr = BoundExpr::Literal(Value::Null);

    fn bin(op: BinaryOp, l: BoundExpr, r: BoundExpr) -> BoundExpr {
        BoundExpr::Binary {
            op,
            left: Box::new(l),
            right: Box::new(r),
        }
    }

    fn eval(e: &BoundExpr) -> Result<Value> {
        e.eval(&[], &mut Env::detached())
    }

    fn eval_row(e: &BoundExpr, row: &[Value]) -> Result<Value> {
        e.eval(row, &mut Env::detached())
    }

    /// TRUE, FALSE, NULL as expressions, and the same as Option<bool>.
    fn three() -> [(BoundExpr, Option<bool>); 3] {
        [
            (lit(true), Some(true)),
            (lit(false), Some(false)),
            (NULL, None),
        ]
    }

    fn value(b: Option<bool>) -> Value {
        b.map_or(Value::Null, Value::Boolean)
    }

    #[test]
    fn and_or_not_truth_tables() {
        for (l, lv) in three() {
            for (r, rv) in three() {
                // SQL's tables, written out from their definition.
                let and = match (lv, rv) {
                    (Some(false), _) | (_, Some(false)) => Some(false),
                    (Some(true), Some(true)) => Some(true),
                    _ => None,
                };
                let or = match (lv, rv) {
                    (Some(true), _) | (_, Some(true)) => Some(true),
                    (Some(false), Some(false)) => Some(false),
                    _ => None,
                };
                let got = eval(&bin(BinaryOp::And, l.clone(), r.clone())).unwrap();
                assert_eq!(got, value(and), "{lv:?} AND {rv:?}");
                let got = eval(&bin(BinaryOp::Or, l.clone(), r.clone())).unwrap();
                assert_eq!(got, value(or), "{lv:?} OR {rv:?}");
            }
            let not = eval(&BoundExpr::Not(Box::new(l.clone()))).unwrap();
            assert_eq!(not, value(lv.map(|b| !b)), "NOT {lv:?}");
        }
        // The rows that matter most, spelled out.
        assert_eq!(
            eval(&bin(BinaryOp::And, NULL, lit(false))).unwrap(),
            false.into()
        );
        assert_eq!(
            eval(&bin(BinaryOp::Or, NULL, lit(true))).unwrap(),
            true.into()
        );
        assert_eq!(
            eval(&bin(BinaryOp::And, NULL, lit(true))).unwrap(),
            Value::Null
        );
    }

    #[test]
    fn is_null_never_gives_null() {
        for (e, is_null) in [
            (NULL, true),
            (lit(0), false),
            (lit(""), false),
            (lit(false), false),
        ] {
            let is = BoundExpr::IsNull {
                expr: Box::new(e.clone()),
                negated: false,
            };
            let is_not = BoundExpr::IsNull {
                expr: Box::new(e),
                negated: true,
            };
            assert_eq!(eval(&is).unwrap(), Value::Boolean(is_null));
            assert_eq!(eval(&is_not).unwrap(), Value::Boolean(!is_null));
        }
    }

    #[test]
    fn null_in_arithmetic_and_comparisons_gives_null() {
        for op in [
            BinaryOp::Add,
            BinaryOp::Sub,
            BinaryOp::Mul,
            BinaryOp::Div,
            BinaryOp::Eq,
            BinaryOp::NotEq,
            BinaryOp::Lt,
            BinaryOp::LtEq,
            BinaryOp::Gt,
            BinaryOp::GtEq,
        ] {
            assert_eq!(eval(&bin(op, NULL, lit(1))).unwrap(), Value::Null, "{op:?}");
            assert_eq!(eval(&bin(op, lit(1), NULL)).unwrap(), Value::Null, "{op:?}");
            assert_eq!(eval(&bin(op, NULL, NULL)).unwrap(), Value::Null, "{op:?}");
        }
        // NULL = NULL is NULL, not TRUE; NULL / 0 is NULL, not an error.
        assert_eq!(eval(&bin(BinaryOp::Eq, NULL, NULL)).unwrap(), Value::Null);
        assert_eq!(
            eval(&bin(BinaryOp::Div, NULL, lit(0))).unwrap(),
            Value::Null
        );
        assert_eq!(eval(&BoundExpr::Neg(Box::new(NULL))).unwrap(), Value::Null);
    }

    #[test]
    fn integer_arithmetic_is_checked() {
        let ok = |op, a: i64, b: i64| eval(&bin(op, lit(a), lit(b))).unwrap();
        let err = |op, a: i64, b: i64| eval(&bin(op, lit(a), lit(b))).unwrap_err().to_string();
        assert_eq!(ok(BinaryOp::Add, 2, 3), 5.into());
        assert_eq!(ok(BinaryOp::Sub, 2, 3), (-1).into());
        assert_eq!(ok(BinaryOp::Mul, -4, 3), (-12).into());
        assert_eq!(ok(BinaryOp::Add, i64::MAX - 1, 1), i64::MAX.into());
        assert_eq!(ok(BinaryOp::Sub, i64::MIN + 1, 1), i64::MIN.into());
        assert_eq!(
            err(BinaryOp::Add, i64::MAX, 1),
            "invalid input: integer overflow: 9223372036854775807 + 1"
        );
        assert!(err(BinaryOp::Sub, i64::MIN, 1).contains("integer overflow"));
        assert!(err(BinaryOp::Mul, i64::MAX, 2).contains("integer overflow"));
        assert!(err(BinaryOp::Mul, i64::MIN, -1).contains("integer overflow"));
        assert!(err(BinaryOp::Div, i64::MIN, -1).contains("integer overflow"));
        let neg = |n: i64| eval(&BoundExpr::Neg(Box::new(lit(n))));
        assert_eq!(neg(5).unwrap(), (-5).into());
        assert_eq!(neg(i64::MAX).unwrap(), (-i64::MAX).into());
        assert!(neg(i64::MIN)
            .unwrap_err()
            .to_string()
            .contains("integer overflow"));
    }

    #[test]
    fn division_truncates_toward_zero_and_refuses_zero() {
        let div = |a: i64, b: i64| eval(&bin(BinaryOp::Div, lit(a), lit(b)));
        assert_eq!(div(7, 2).unwrap(), 3.into());
        assert_eq!(div(-7, 2).unwrap(), (-3).into());
        assert_eq!(div(7, -2).unwrap(), (-3).into());
        assert_eq!(div(-7, -2).unwrap(), 3.into());
        assert_eq!(div(0, 5).unwrap(), 0.into());
        assert_eq!(div(i64::MIN, 1).unwrap(), i64::MIN.into());
        for a in [0, 1, -1, i64::MIN] {
            let e = div(a, 0).unwrap_err();
            assert!(matches!(e, Error::InvalidInput(_)));
            assert_eq!(
                e.to_string(),
                format!("invalid input: division by zero: {a} / 0")
            );
        }
    }

    #[test]
    fn comparisons_and_orders() {
        let cmp = |op, l: BoundExpr, r: BoundExpr| eval(&bin(op, l, r)).unwrap();
        // Every operator on integers.
        for (op, lt, eq, gt) in [
            (BinaryOp::Eq, false, true, false),
            (BinaryOp::NotEq, true, false, true),
            (BinaryOp::Lt, true, false, false),
            (BinaryOp::LtEq, true, true, false),
            (BinaryOp::Gt, false, false, true),
            (BinaryOp::GtEq, false, true, true),
        ] {
            assert_eq!(cmp(op, lit(1), lit(2)), lt.into(), "{op:?} 1 2");
            assert_eq!(cmp(op, lit(2), lit(2)), eq.into(), "{op:?} 2 2");
            assert_eq!(cmp(op, lit(3), lit(2)), gt.into(), "{op:?} 3 2");
        }
        assert_eq!(cmp(BinaryOp::Lt, lit(i64::MIN), lit(i64::MAX)), true.into());
        // TEXT: byte order, case-sensitive.
        for (a, b) in [
            ("", "a"),
            ("B", "a"),
            ("a", "ab"),
            ("ab", "b"),
            ("z", "é"),
            ("Z", "z"),
        ] {
            assert_eq!(
                cmp(BinaryOp::Lt, lit(a), lit(b)),
                true.into(),
                "{a:?} < {b:?}"
            );
            assert_eq!(cmp(BinaryOp::Gt, lit(b), lit(a)), true.into());
        }
        assert_eq!(cmp(BinaryOp::Eq, lit("a"), lit("A")), false.into());
        assert_eq!(cmp(BinaryOp::Eq, lit("é"), lit("é")), true.into());
        // BOOLEAN: FALSE < TRUE.
        assert_eq!(cmp(BinaryOp::Lt, lit(false), lit(true)), true.into());
        assert_eq!(cmp(BinaryOp::Eq, lit(true), lit(true)), true.into());
        assert_eq!(
            compare(&false.into(), &true.into()).unwrap(),
            Ordering::Less
        );
    }

    #[test]
    fn and_or_stop_early_left_to_right() {
        let div_zero = bin(BinaryOp::Eq, bin(BinaryOp::Div, lit(1), lit(0)), lit(1));
        assert_eq!(
            eval(&bin(BinaryOp::And, lit(false), div_zero.clone())).unwrap(),
            false.into()
        );
        assert_eq!(
            eval(&bin(BinaryOp::Or, lit(true), div_zero.clone())).unwrap(),
            true.into()
        );
        // Otherwise the right side runs, and its error is reported.
        for left in [lit(true), NULL] {
            assert!(eval(&bin(BinaryOp::And, left, div_zero.clone())).is_err());
        }
        for left in [lit(false), NULL] {
            assert!(eval(&bin(BinaryOp::Or, left, div_zero.clone())).is_err());
        }
        // The left side always runs.
        assert!(eval(&bin(BinaryOp::And, div_zero.clone(), lit(false))).is_err());
    }

    #[test]
    fn in_follows_decision_d5() {
        // (found, x NULL, set has NULL, set empty) → x IN (set).
        for (found, x_null, has_null, empty, want) in [
            (true, false, false, false, Some(true)),
            (true, false, true, false, Some(true)),
            (false, false, false, false, Some(false)),
            (false, false, true, false, None),
            (false, true, false, false, None),
            (false, true, true, false, None),
            // An empty set: FALSE, even for a NULL x.
            (false, false, false, true, Some(false)),
            (false, true, false, true, Some(false)),
        ] {
            let args = (found, x_null, has_null, empty);
            assert_eq!(
                in_result(found, x_null, has_null, empty, false),
                value(want),
                "{args:?}"
            );
            assert_eq!(
                in_result(found, x_null, has_null, empty, true),
                value(want.map(|b| !b)),
                "NOT {args:?}"
            );
        }
        // A list, evaluated: 1 IN (2, NULL) is NULL; 2 IN (2, NULL) is TRUE.
        let list = |x: i64| BoundExpr::InList {
            expr: Box::new(lit(x)),
            list: vec![lit(2), NULL],
            negated: false,
        };
        assert_eq!(eval(&list(1)).unwrap(), Value::Null);
        assert_eq!(eval(&list(2)).unwrap(), true.into());
    }

    #[test]
    fn columns_come_from_the_row() {
        let row: Vec<Value> = vec![7.into(), "x".into(), Value::Null];
        let sum = bin(BinaryOp::Add, BoundExpr::Column(0), lit(1));
        assert_eq!(eval_row(&sum, &row).unwrap(), 8.into());
        assert_eq!(eval_row(&BoundExpr::Column(1), &row).unwrap(), "x".into());
        assert_eq!(eval_row(&BoundExpr::Column(2), &row).unwrap(), Value::Null);
    }

    #[test]
    fn wrong_types_are_internal_errors_not_panics() {
        // The binder prevents all of these; evaluation must still not panic.
        for e in [
            bin(BinaryOp::Add, lit("a"), lit(1)),
            bin(BinaryOp::Lt, lit(1), lit("a")),
            bin(BinaryOp::And, lit(1), lit(true)),
            bin(BinaryOp::Or, lit(false), lit("x")),
            BoundExpr::Not(Box::new(lit(1))),
            BoundExpr::Neg(Box::new(lit(true))),
            BoundExpr::Column(9),
        ] {
            let err = eval_row(&e, &[1.into()]).unwrap_err().to_string();
            assert!(err.contains("internal error"), "{e:?}: {err}");
        }
    }
}
