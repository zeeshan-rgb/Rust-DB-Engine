//! The syntax tree: what a statement says, before any name is checked.
//!
//! Every node implements `Display`, printing valid SQL that parses back to the same
//! tree. Expressions are printed with only the parentheses that precedence needs, so
//! `id * 2` prints as `id * 2` (this text also names unnamed SELECT columns).

use std::fmt;

/// One SQL statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Statement {
    CreateDatabase {
        name: String,
    },
    CreateTable {
        name: String,
        columns: Vec<ColumnDef>,
    },
    DropTable {
        name: String,
    },
    Insert {
        table: String,
        /// `None` when the statement lists no columns (all columns, in order).
        columns: Option<Vec<String>>,
        source: InsertSource,
    },
    Select(Select),
    Update {
        table: String,
        assignments: Vec<(String, Expr)>,
        filter: Option<Expr>,
    },
    Delete {
        table: String,
        filter: Option<Expr>,
    },
    /// `CREATE [UNIQUE] INDEX name ON table (col, ...)` (Phase 5).
    CreateIndex {
        name: String,
        table: String,
        columns: Vec<String>,
        unique: bool,
    },
    /// `CREATE FULLTEXT INDEX name ON table (col)` (this and the next six: Phase 13).
    CreateFulltextIndex {
        name: String,
        table: String,
        column: String,
    },
    /// `CREATE VIEW name AS SELECT ...`.
    CreateView {
        name: String,
        select: Box<Select>,
    },
    /// `CREATE TRIGGER name AFTER event ON table [WHEN expr] DO action`.
    CreateTrigger(Trigger),
    /// `CREATE FUNCTION name(a type, ...) RETURNS type AS expr`.
    CreateFunction(Function),
    /// `DROP VIEW name`, `DROP TRIGGER name` or `DROP FUNCTION name`.
    DropDefinition {
        what: Defined,
        name: String,
    },
    /// `SHOW VIEWS`, `SHOW TRIGGERS` or `SHOW FUNCTIONS`.
    ShowDefinitions {
        what: Defined,
    },
    /// `DROP INDEX name` (Phase 5).
    DropIndex {
        name: String,
    },
    /// `REINDEX table`: build every index of the table again (Phase 5, D11).
    Reindex {
        table: String,
    },
    /// `ANALYZE` or `ANALYZE table`: count every table's rows, or one table's, for the
    /// planner (Phase 8).
    Analyze {
        table: Option<String>,
    },
    /// `EXPLAIN statement`: show the plan instead of running it (Phase 5, D9). Never
    /// holds another EXPLAIN.
    Explain(Box<Statement>),
    /// `EXPLAIN ANALYZE SELECT ...`: run the query and show what each step of its plan
    /// did (Phase 8).
    ExplainAnalyze(Select),
    /// `BEGIN [TRANSACTION]` or `START TRANSACTION` (Phase 7, D1).
    Begin,
    /// `COMMIT [TRANSACTION]` or `END` (Phase 7, D1).
    Commit,
    /// `ROLLBACK [TRANSACTION]` (Phase 7, D1).
    Rollback,
    /// `CREATE USER name PASSWORD 'text' [ADMIN]` (this and the following: Phase 10).
    CreateUser {
        name: String,
        password: Password,
        admin: bool,
    },
    /// `ALTER USER name PASSWORD 'text'`.
    SetPassword {
        name: String,
        password: Password,
    },
    /// `DROP USER name`.
    DropUser {
        name: String,
    },
    /// `GRANT right, ... ON table TO user`.
    Grant {
        rights: Vec<Right>,
        table: String,
        user: String,
    },
    /// `REVOKE right, ... ON table FROM user`.
    Revoke {
        rights: Vec<Right>,
        table: String,
        user: String,
    },
    /// `SHOW USERS`.
    ShowUsers,
    /// `SHOW GRANTS`.
    ShowGrants,
    ShowTables,
    ShowColumns {
        table: String,
    },
    ShowIndexes {
        table: String,
    },
    /// `BACKUP [TO 'name']` (this and the following: Phase 11).
    Backup {
        name: Option<String>,
    },
    /// `SHOW STATUS`.
    ShowStatus,
    /// `SHOW SESSIONS`.
    ShowSessions,
    /// `STOP SESSION number`.
    StopSession {
        id: u64,
    },
    /// `PROMOTE`: a copy becomes a database of its own (Phase 14).
    Promote,
}

/// What is kept as a definition: `CREATE`, `DROP` and `SHOW` say which.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Defined {
    View,
    Trigger,
    Function,
}

impl fmt::Display for Defined {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Defined::View => "VIEW",
            Defined::Trigger => "TRIGGER",
            Defined::Function => "FUNCTION",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trigger {
    pub name: String,
    pub event: TriggerEvent,
    pub table: String,
    pub when: Option<Expr>,
    pub action: TriggerAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TriggerEvent {
    Insert,
    Update,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriggerAction {
    /// One INSERT, UPDATE or DELETE.
    Statement(Box<Statement>),
    /// `RAISE 'text'`: the statement fails with this message.
    Raise(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Function {
    pub name: String,
    pub parameters: Vec<(String, TypeName)>,
    pub returns: TypeName,
    pub body: Expr,
}

/// A password in a statement. It never prints itself, so that no message or log shows it.
#[derive(Clone, PartialEq, Eq)]
pub struct Password(pub String);

impl fmt::Debug for Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("'********'")
    }
}

/// What `GRANT` gives and `REVOKE` takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Right {
    Select,
    Insert,
    Update,
    Delete,
    All,
}

impl Right {
    fn as_str(self) -> &'static str {
        match self {
            Right::Select => "SELECT",
            Right::Insert => "INSERT",
            Right::Update => "UPDATE",
            Right::Delete => "DELETE",
            Right::All => "ALL",
        }
    }
}

impl fmt::Display for Right {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Statement {
    /// Whether this is `BEGIN`, `COMMIT` or `ROLLBACK`.
    pub fn is_transaction_control(&self) -> bool {
        matches!(
            self,
            Statement::Begin | Statement::Commit | Statement::Rollback
        )
    }

    /// Whether this statement only reads (SELECT, EXPLAIN).
    pub fn is_read_only(&self) -> bool {
        matches!(
            self,
            Statement::Select(_) | Statement::Explain(_) | Statement::ExplainAnalyze(_)
        )
    }
}

/// Where INSERT's rows come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InsertSource {
    /// `VALUES (...), (...)`.
    Values(Vec<Vec<Expr>>),
    /// `SELECT ...` (Phase 4b part 3, decision D7).
    Select(Box<Select>),
}

/// A column in CREATE TABLE.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnDef {
    pub name: String,
    pub data_type: TypeName,
    /// As written: `NOT NULL` present. (PRIMARY KEY implies NOT NULL later, in the
    /// catalog; the tree keeps what the text said.)
    pub not_null: bool,
    pub primary_key: bool,
}

/// A column type as written in SQL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeName {
    Integer,
    Text,
    Boolean,
    Real,
    Json,
    /// `VECTOR(n)`.
    Vector(u16),
}

/// `SELECT items FROM from [WHERE filter] [GROUP BY ...] [HAVING having]
/// [ORDER BY ...] [LIMIT n]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Select {
    pub items: Vec<SelectItem>,
    pub from: FromClause,
    pub filter: Option<Expr>,
    /// Columns (Phase 4b part 1 decision D6: columns only, not expressions).
    pub group_by: Vec<ColumnRef>,
    pub having: Option<Expr>,
    pub order_by: Vec<OrderBy>,
    pub limit: Option<u64>,
}

/// `FROM table [join ...]`: the first table, then the tables joined to it, left to
/// right (Phase 4b part 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FromClause {
    pub table: TableRef,
    pub joins: Vec<Join>,
}

impl FromClause {
    /// `FROM name`: one table, no alias.
    pub fn table(name: &str) -> FromClause {
        FromClause {
            table: TableRef {
                name: name.into(),
                alias: None,
            },
            joins: Vec::new(),
        }
    }
}

/// A table in FROM: `name`, `name alias` or `name AS alias`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRef {
    pub name: String,
    pub alias: Option<String>,
}

/// One join: `[INNER] JOIN table ON expr`, `LEFT [OUTER] JOIN table ON expr` or
/// `CROSS JOIN table`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Join {
    pub kind: JoinKind,
    pub table: TableRef,
}

/// The kind of a join, with its ON condition (CROSS JOIN has none).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JoinKind {
    Inner(Expr),
    Left(Expr),
    Cross,
}

/// A column, as written: `name`, or `table.name` where `table` is a table's name or
/// alias in FROM. Which table an unqualified name means is the binder's business.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnRef {
    pub table: Option<String>,
    pub column: String,
}

impl From<&str> for ColumnRef {
    /// An unqualified column name.
    fn from(column: &str) -> ColumnRef {
        ColumnRef {
            table: None,
            column: column.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectItem {
    /// `*`: every column. Only allowed as the whole select list.
    Wildcard,
    /// `t.*`: every column of table `t` (by name or alias). May stand next to other
    /// items.
    TableWildcard(String),
    Expr {
        expr: Expr,
        alias: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderBy {
    pub column: ColumnRef,
    pub descending: bool,
}

/// An expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    Literal(Literal),
    Column(ColumnRef),
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    /// `expr IS NULL`, or `expr IS NOT NULL` when `negated`.
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    /// A function call, `name(args)`, such as `COUNT(*)` or `SUM(age)`. Function
    /// names are not reserved words (Phase 4b decision D3); `name` is lower case.
    /// Which functions exist, and where they may be used, is the binder's business.
    Call {
        name: String,
        args: CallArgs,
    },
    /// `CAST(expr AS type)` (Phase 13).
    Cast {
        expr: Box<Expr>,
        to: TypeName,
    },
    /// `(SELECT ...)` used as a value (Phase 4b part 3).
    Subquery(Box<Select>),
    /// `EXISTS (SELECT ...)`.
    Exists(Box<Select>),
    /// `expr IN (...)`, or `expr NOT IN (...)` when `negated`.
    In {
        expr: Box<Expr>,
        set: InSet,
        negated: bool,
    },
}

/// What `IN` looks in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InSet {
    /// `IN (SELECT ...)`.
    Subquery(Box<Select>),
    /// `IN (a, b, ...)`: at least one value.
    List(Vec<Expr>),
}

/// The arguments of a function call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallArgs {
    /// `(*)`, as in `COUNT(*)`.
    Star,
    /// `(a, b, ...)`, possibly empty.
    List(Vec<Expr>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Literal {
    Integer(i64),
    Text(String),
    Boolean(bool),
    Real(Real),
    Null,
}

/// A finite 64-bit floating point number.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Real(f64);

/// Holds, because it is never NaN.
impl Eq for Real {}

impl Real {
    /// `None` for infinity and NaN. There is one zero: `-0.0` becomes `0.0`.
    pub fn new(r: f64) -> Option<Real> {
        r.is_finite().then_some(Real(r + 0.0))
    }

    pub fn get(self) -> f64 {
        self.0
    }
}

impl fmt::Display for Real {
    /// The shortest text that reads back as the same REAL: `1.5`, `2.0`, `1e300`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.0)
    }
}

impl Literal {
    fn is_negative_number(&self) -> bool {
        match self {
            Literal::Integer(n) => *n < 0,
            Literal::Real(r) => r.0 < 0.0,
            _ => false,
        }
    }

    fn is_number(&self) -> bool {
        matches!(self, Literal::Integer(_) | Literal::Real(_))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Not,
    /// Arithmetic minus.
    Neg,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Or,
    And,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    Add,
    Sub,
    Mul,
    Div,
}

impl BinaryOp {
    pub fn as_str(self) -> &'static str {
        match self {
            BinaryOp::Or => "OR",
            BinaryOp::And => "AND",
            BinaryOp::Eq => "=",
            BinaryOp::NotEq => "<>",
            BinaryOp::Lt => "<",
            BinaryOp::LtEq => "<=",
            BinaryOp::Gt => ">",
            BinaryOp::GtEq => ">=",
            BinaryOp::Add => "+",
            BinaryOp::Sub => "-",
            BinaryOp::Mul => "*",
            BinaryOp::Div => "/",
        }
    }

    /// Binding strength, as in the design note §5 (higher binds tighter).
    pub fn precedence(self) -> u8 {
        match self {
            BinaryOp::Or => 1,
            BinaryOp::And => 2,
            BinaryOp::Eq
            | BinaryOp::NotEq
            | BinaryOp::Lt
            | BinaryOp::LtEq
            | BinaryOp::Gt
            | BinaryOp::GtEq => COMPARISON,
            BinaryOp::Add | BinaryOp::Sub => 5,
            BinaryOp::Mul | BinaryOp::Div => 6,
        }
    }

    pub fn is_comparison(self) -> bool {
        self.precedence() == COMPARISON
    }
}

const NOT: u8 = 3;
const COMPARISON: u8 = 4;
const NEG: u8 = 7;
const ATOM: u8 = 8;

impl Expr {
    /// Binding strength of the expression's outermost operator.
    pub fn precedence(&self) -> u8 {
        match self {
            Expr::Literal(_)
            | Expr::Column(_)
            | Expr::Call { .. }
            | Expr::Cast { .. }
            | Expr::Subquery(_)
            | Expr::Exists(_) => ATOM,
            Expr::Unary {
                op: UnaryOp::Not, ..
            } => NOT,
            Expr::Unary {
                op: UnaryOp::Neg, ..
            } => NEG,
            Expr::Binary { op, .. } => op.precedence(),
            Expr::IsNull { .. } | Expr::In { .. } => COMPARISON,
        }
    }
}

/// Writes `e`, in parentheses if `parens`.
fn sub(f: &mut fmt::Formatter<'_>, e: &Expr, parens: bool) -> fmt::Result {
    if parens {
        write!(f, "({e})")
    } else {
        write!(f, "{e}")
    }
}

impl fmt::Display for Expr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Expr::Literal(l) => write!(f, "{l}"),
            Expr::Column(column) => write!(f, "{column}"),
            Expr::Unary {
                op: UnaryOp::Not,
                expr,
            } => {
                f.write_str("NOT ")?;
                sub(f, expr, expr.precedence() < NOT)
            }
            Expr::Unary {
                op: UnaryOp::Neg,
                expr,
            } => {
                // Brackets only where the text needs them, so printing never writes
                // more brackets than the parsed text had (the parser limits them):
                // - around a number that is not negative: `-(5)` is minus applied
                //   to 5, while `-5` would be read back as the literal -5;
                // - around anything weaker than minus: `-(a + 1)`.
                // A space before an operand that starts with `-` itself (`- -a`,
                // `- -5`), because `--` starts a comment.
                let parens = matches!(&**expr, Expr::Literal(l) if l.is_number()
                    && !l.is_negative_number())
                    || expr.precedence() < NEG;
                let starts_with_minus = matches!(
                    &**expr,
                    Expr::Literal(l) if l.is_negative_number()
                ) || matches!(
                    **expr,
                    Expr::Unary {
                        op: UnaryOp::Neg,
                        ..
                    }
                );
                f.write_str(if starts_with_minus { "- " } else { "-" })?;
                sub(f, expr, parens)
            }
            Expr::Binary { op, left, right } => {
                let p = op.precedence();
                // Left-associative: a left operand of equal strength needs no
                // parentheses, a right one does. Comparisons do not chain at all.
                let left_parens =
                    left.precedence() < p || (op.is_comparison() && left.precedence() == p);
                sub(f, left, left_parens)?;
                write!(f, " {} ", op.as_str())?;
                sub(f, right, right.precedence() <= p)
            }
            Expr::IsNull { expr, negated } => {
                sub(f, expr, expr.precedence() <= COMPARISON)?;
                f.write_str(if *negated { " IS NOT NULL" } else { " IS NULL" })
            }
            // Upper case, as SQL is usually written: `COUNT(*)`, `SUM(age)`. This
            // text also names an unnamed SELECT column.
            Expr::Call { name, args } => {
                write!(f, "{}(", name.to_ascii_uppercase())?;
                match args {
                    CallArgs::Star => f.write_str("*")?,
                    CallArgs::List(args) => list(f, args)?,
                }
                f.write_str(")")
            }
            Expr::Cast { expr, to } => write!(f, "CAST({expr} AS {to})"),
            Expr::Subquery(select) => write!(f, "({select})"),
            Expr::Exists(select) => write!(f, "EXISTS ({select})"),
            Expr::In { expr, set, negated } => {
                // Like IS NULL: the operand is bracketed when it is a comparison or
                // weaker, since comparisons do not chain.
                sub(f, expr, expr.precedence() <= COMPARISON)?;
                f.write_str(if *negated { " NOT IN (" } else { " IN (" })?;
                match set {
                    InSet::Subquery(select) => write!(f, "{select}")?,
                    InSet::List(values) => list(f, values)?,
                }
                f.write_str(")")
            }
        }
    }
}

impl fmt::Display for Literal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Literal::Integer(n) => write!(f, "{n}"),
            Literal::Real(r) => write!(f, "{r}"),
            Literal::Text(s) => write!(f, "'{}'", s.replace('\'', "''")),
            Literal::Boolean(true) => f.write_str("TRUE"),
            Literal::Boolean(false) => f.write_str("FALSE"),
            Literal::Null => f.write_str("NULL"),
        }
    }
}

impl fmt::Display for TypeName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TypeName::Integer => "INTEGER",
            TypeName::Text => "TEXT",
            TypeName::Boolean => "BOOLEAN",
            TypeName::Real => "REAL",
            TypeName::Json => "JSON",
            TypeName::Vector(n) => return write!(f, "VECTOR({n})"),
        })
    }
}

impl fmt::Display for ColumnDef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.name, self.data_type)?;
        if self.not_null {
            f.write_str(" NOT NULL")?;
        }
        if self.primary_key {
            f.write_str(" PRIMARY KEY")?;
        }
        Ok(())
    }
}

fn list<T: fmt::Display>(f: &mut fmt::Formatter<'_>, items: &[T]) -> fmt::Result {
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        write!(f, "{item}")?;
    }
    Ok(())
}

impl fmt::Display for SelectItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SelectItem::Wildcard => f.write_str("*"),
            SelectItem::TableWildcard(table) => write!(f, "{table}.*"),
            SelectItem::Expr { expr, alias: None } => write!(f, "{expr}"),
            SelectItem::Expr {
                expr,
                alias: Some(alias),
            } => write!(f, "{expr} AS {alias}"),
        }
    }
}

impl fmt::Display for OrderBy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.column)?;
        if self.descending {
            f.write_str(" DESC")?;
        }
        Ok(())
    }
}

impl fmt::Display for ColumnRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.table {
            Some(table) => write!(f, "{table}.{}", self.column),
            None => f.write_str(&self.column),
        }
    }
}

impl fmt::Display for TableRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)?;
        if let Some(alias) = &self.alias {
            write!(f, " AS {alias}")?;
        }
        Ok(())
    }
}

impl fmt::Display for Join {
    /// `JOIN t ON e` (INNER is not printed), `LEFT JOIN t ON e`, `CROSS JOIN t`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            JoinKind::Inner(on) => write!(f, "JOIN {} ON {on}", self.table),
            JoinKind::Left(on) => write!(f, "LEFT JOIN {} ON {on}", self.table),
            JoinKind::Cross => write!(f, "CROSS JOIN {}", self.table),
        }
    }
}

impl fmt::Display for FromClause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.table)?;
        for join in &self.joins {
            write!(f, " {join}")?;
        }
        Ok(())
    }
}

impl fmt::Display for Select {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SELECT ")?;
        list(f, &self.items)?;
        write!(f, " FROM {}", self.from)?;
        if let Some(filter) = &self.filter {
            write!(f, " WHERE {filter}")?;
        }
        if !self.group_by.is_empty() {
            f.write_str(" GROUP BY ")?;
            list(f, &self.group_by)?;
        }
        if let Some(having) = &self.having {
            write!(f, " HAVING {having}")?;
        }
        if !self.order_by.is_empty() {
            f.write_str(" ORDER BY ")?;
            list(f, &self.order_by)?;
        }
        if let Some(n) = self.limit {
            write!(f, " LIMIT {n}")?;
        }
        Ok(())
    }
}

impl fmt::Display for Statement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Statement::CreateDatabase { name } => write!(f, "CREATE DATABASE {name}"),
            Statement::CreateTable { name, columns } => {
                write!(f, "CREATE TABLE {name} (")?;
                list(f, columns)?;
                f.write_str(")")
            }
            Statement::DropTable { name } => write!(f, "DROP TABLE {name}"),
            Statement::Insert {
                table,
                columns,
                source,
            } => {
                write!(f, "INSERT INTO {table}")?;
                if let Some(columns) = columns {
                    f.write_str(" (")?;
                    list(f, columns)?;
                    f.write_str(")")?;
                }
                match source {
                    InsertSource::Values(rows) => {
                        f.write_str(" VALUES ")?;
                        for (i, row) in rows.iter().enumerate() {
                            if i > 0 {
                                f.write_str(", ")?;
                            }
                            f.write_str("(")?;
                            list(f, row)?;
                            f.write_str(")")?;
                        }
                        Ok(())
                    }
                    InsertSource::Select(select) => write!(f, " {select}"),
                }
            }
            Statement::Select(select) => write!(f, "{select}"),
            Statement::Update {
                table,
                assignments,
                filter,
            } => {
                write!(f, "UPDATE {table} SET ")?;
                for (i, (column, value)) in assignments.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{column} = {value}")?;
                }
                if let Some(filter) = filter {
                    write!(f, " WHERE {filter}")?;
                }
                Ok(())
            }
            Statement::Delete { table, filter } => {
                write!(f, "DELETE FROM {table}")?;
                if let Some(filter) = filter {
                    write!(f, " WHERE {filter}")?;
                }
                Ok(())
            }
            Statement::CreateIndex {
                name,
                table,
                columns,
                unique,
            } => {
                let unique = if *unique { "UNIQUE " } else { "" };
                write!(f, "CREATE {unique}INDEX {name} ON {table} (")?;
                list(f, columns)?;
                f.write_str(")")
            }
            Statement::CreateFulltextIndex {
                name,
                table,
                column,
            } => write!(f, "CREATE FULLTEXT INDEX {name} ON {table} ({column})"),
            Statement::CreateView { name, select } => write!(f, "CREATE VIEW {name} AS {select}"),
            Statement::CreateTrigger(t) => {
                let event = match t.event {
                    TriggerEvent::Insert => "INSERT",
                    TriggerEvent::Update => "UPDATE",
                    TriggerEvent::Delete => "DELETE",
                };
                write!(f, "CREATE TRIGGER {} AFTER {event} ON {}", t.name, t.table)?;
                if let Some(when) = &t.when {
                    write!(f, " WHEN {when}")?;
                }
                match &t.action {
                    TriggerAction::Statement(statement) => write!(f, " DO {statement}"),
                    TriggerAction::Raise(text) => {
                        write!(f, " DO RAISE {}", Literal::Text(text.clone()))
                    }
                }
            }
            Statement::CreateFunction(function) => {
                write!(f, "CREATE FUNCTION {} (", function.name)?;
                for (i, (name, data_type)) in function.parameters.iter().enumerate() {
                    let comma = if i > 0 { ", " } else { "" };
                    write!(f, "{comma}{name} {data_type}")?;
                }
                write!(f, ") RETURNS {} AS {}", function.returns, function.body)
            }
            Statement::DropDefinition { what, name } => write!(f, "DROP {what} {name}"),
            Statement::ShowDefinitions { what } => write!(f, "SHOW {what}S"),
            Statement::DropIndex { name } => write!(f, "DROP INDEX {name}"),
            Statement::Reindex { table } => write!(f, "REINDEX {table}"),
            Statement::Analyze { table: None } => write!(f, "ANALYZE"),
            Statement::Analyze { table: Some(table) } => write!(f, "ANALYZE {table}"),
            Statement::Explain(statement) => write!(f, "EXPLAIN {statement}"),
            Statement::ExplainAnalyze(select) => write!(f, "EXPLAIN ANALYZE {select}"),
            Statement::Begin => write!(f, "BEGIN"),
            Statement::Commit => write!(f, "COMMIT"),
            Statement::Rollback => write!(f, "ROLLBACK"),
            Statement::CreateUser {
                name,
                password,
                admin,
            } => {
                let admin = if *admin { " ADMIN" } else { "" };
                write!(f, "CREATE USER {name} PASSWORD {password:?}{admin}")
            }
            Statement::SetPassword { name, password } => {
                write!(f, "ALTER USER {name} PASSWORD {password:?}")
            }
            Statement::DropUser { name } => write!(f, "DROP USER {name}"),
            Statement::Grant {
                rights,
                table,
                user,
            } => {
                f.write_str("GRANT ")?;
                list(f, rights)?;
                write!(f, " ON {table} TO {user}")
            }
            Statement::Revoke {
                rights,
                table,
                user,
            } => {
                f.write_str("REVOKE ")?;
                list(f, rights)?;
                write!(f, " ON {table} FROM {user}")
            }
            Statement::ShowUsers => write!(f, "SHOW USERS"),
            Statement::ShowGrants => write!(f, "SHOW GRANTS"),
            Statement::ShowTables => write!(f, "SHOW TABLES"),
            Statement::ShowColumns { table } => write!(f, "SHOW COLUMNS FROM {table}"),
            Statement::ShowIndexes { table } => write!(f, "SHOW INDEXES FROM {table}"),
            Statement::Backup { name: None } => write!(f, "BACKUP"),
            Statement::Backup { name: Some(name) } => {
                write!(f, "BACKUP TO '{}'", name.replace('\'', "''"))
            }
            Statement::ShowStatus => write!(f, "SHOW STATUS"),
            Statement::ShowSessions => write!(f, "SHOW SESSIONS"),
            Statement::StopSession { id } => write!(f, "STOP SESSION {id}"),
            Statement::Promote => write!(f, "PROMOTE"),
        }
    }
}
