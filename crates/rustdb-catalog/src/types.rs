//! Data types, values, columns and table schemas.

use std::collections::HashSet;
use std::fmt;

use rustdb_common::json::Json;
use rustdb_common::{Error, Result};

/// Most columns a table can have.
pub const MAX_COLUMNS: usize = 255;
/// Longest table or column name, in bytes.
pub const MAX_NAME_LEN: usize = 63;
/// Most numbers in a VECTOR: a row must fit on one page.
pub const MAX_DIMENSION: u16 = 1000;

/// Identifies a table. Ids start at 1 and are never reused.
pub type TableId = u32;

/// A column type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DataType {
    Integer,
    Text,
    Boolean,
    /// A 64-bit floating point number; never infinite and never NaN.
    Real,
    /// A JSON text in its shortest form.
    Json,
    /// This many 32-bit floating point numbers.
    Vector(u16),
}

impl DataType {
    /// The number stored in the catalog. Part of the file format; never change.
    pub fn code(self) -> u8 {
        match self {
            DataType::Integer => 1,
            DataType::Text => 2,
            DataType::Boolean => 3,
            DataType::Real => 4,
            DataType::Json => 5,
            DataType::Vector(_) => 6,
        }
    }

    /// The type of a code without further facts; a VECTOR also needs its dimension.
    pub fn from_code(code: u8) -> Option<DataType> {
        match code {
            1 => Some(DataType::Integer),
            2 => Some(DataType::Text),
            3 => Some(DataType::Boolean),
            4 => Some(DataType::Real),
            5 => Some(DataType::Json),
            _ => None,
        }
    }

    pub fn sql_name(self) -> &'static str {
        match self {
            DataType::Integer => "INTEGER",
            DataType::Text => "TEXT",
            DataType::Boolean => "BOOLEAN",
            DataType::Real => "REAL",
            DataType::Json => "JSON",
            DataType::Vector(_) => "VECTOR",
        }
    }

    /// Whether values of this type have an order and can be compared. Only those can be
    /// keys of an index.
    pub fn is_comparable(self) -> bool {
        !matches!(self, DataType::Json | DataType::Vector(_))
    }
}

impl fmt::Display for DataType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DataType::Vector(n) => write!(f, "VECTOR({n})"),
            _ => f.write_str(self.sql_name()),
        }
    }
}

/// One value in a row.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Integer(i64),
    Text(String),
    Boolean(bool),
    /// Make it with [`Value::real`], which refuses infinity and NaN.
    Real(f64),
    /// Make it with [`Value::json`], which checks it.
    Json(String),
    /// Make it with [`Value::vector`], which checks it.
    Vector(Vec<f32>),
}

impl Value {
    /// The type of this value; `None` for NULL, which fits any column type.
    pub fn data_type(&self) -> Option<DataType> {
        match self {
            Value::Null => None,
            Value::Integer(_) => Some(DataType::Integer),
            Value::Text(_) => Some(DataType::Text),
            Value::Boolean(_) => Some(DataType::Boolean),
            Value::Real(_) => Some(DataType::Real),
            Value::Json(_) => Some(DataType::Json),
            Value::Vector(v) => Some(DataType::Vector(v.len() as u16)),
        }
    }

    /// A REAL. There is one zero: `-0.0` becomes `0.0`.
    pub fn real(r: f64) -> Result<Value> {
        if !r.is_finite() {
            return Err(Error::InvalidInput(
                "the result is too large for REAL, or not a number".into(),
            ));
        }
        Ok(Value::Real(r + 0.0))
    }

    /// A JSON value from its text.
    pub fn json(text: &str) -> Result<Value> {
        match Json::parse(text) {
            Ok(json) => Ok(Value::Json(json.to_string())),
            Err(why) => Err(Error::InvalidInput(format!("not JSON: {why}"))),
        }
    }

    pub fn vector(numbers: Vec<f32>) -> Result<Value> {
        if numbers.is_empty() || numbers.len() > MAX_DIMENSION as usize {
            return Err(Error::InvalidInput(format!(
                "a VECTOR has 1 to {MAX_DIMENSION} numbers, not {}",
                numbers.len()
            )));
        }
        if numbers.iter().any(|n| !n.is_finite()) {
            return Err(Error::InvalidInput(
                "a number is too large for a VECTOR, whose numbers have 32 bits".into(),
            ));
        }
        Ok(Value::Vector(numbers.iter().map(|n| n + 0.0).collect()))
    }

    /// A VECTOR from a text like `[1, 2.5, -3]`.
    pub fn vector_from_text(text: &str) -> Result<Value> {
        let wrong =
            |why: &str| Error::InvalidInput(format!("not a VECTOR, such as '[1, 2.5]': {why}"));
        let json = Json::parse(text).map_err(|why| wrong(&why))?;
        let Json::Array(items) = json else {
            return Err(wrong("it is not a list"));
        };
        let number = |item: &Json| match item {
            Json::Integer(i) => Ok(*i as f32),
            Json::Real(r) => Ok(*r as f32),
            _ => Err(wrong("the list holds something that is not a number")),
        };
        Value::vector(items.iter().map(number).collect::<Result<_>>()?)
    }

    /// The value as a column of type `to` stores it: an INTEGER becomes a REAL, a TEXT
    /// becomes JSON or a VECTOR. Any other value must have the type already.
    pub fn stored_as(self, to: DataType) -> Result<Value> {
        let value = match (self, to) {
            (Value::Integer(i), DataType::Real) => Value::Real(i as f64),
            (Value::Text(text), DataType::Json) => Value::json(&text)?,
            (Value::Text(text), DataType::Vector(_)) => Value::vector_from_text(&text)?,
            (value, _) => value,
        };
        match value.data_type() {
            Some(t) if t != to => Err(Error::InvalidInput(format!(
                "{} was expected, not {}",
                to,
                match t {
                    DataType::Vector(_) => t.to_string(),
                    _ => format!("{t} {value}"),
                }
            ))),
            _ => Ok(value),
        }
    }

    /// Whether the value is one its type allows. Values from the constructors always are.
    fn is_sound(&self) -> bool {
        match self {
            Value::Real(r) => r.is_finite(),
            Value::Json(text) => Json::parse(text).is_ok_and(|j| j.to_string() == *text),
            Value::Vector(v) => v.iter().all(|n| n.is_finite()),
            _ => true,
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }
}

impl From<i64> for Value {
    fn from(v: i64) -> Value {
        Value::Integer(v)
    }
}

/// For tests and constants: panics on infinity and NaN.
impl From<f64> for Value {
    fn from(v: f64) -> Value {
        Value::real(v).expect("a finite number")
    }
}

impl From<&str> for Value {
    fn from(v: &str) -> Value {
        Value::Text(v.to_string())
    }
}

impl From<String> for Value {
    fn from(v: String) -> Value {
        Value::Text(v)
    }
}

impl From<bool> for Value {
    fn from(v: bool) -> Value {
        Value::Boolean(v)
    }
}

impl fmt::Display for Value {
    /// SQL literal form: `NULL`, `42`, `'it''s'`, `TRUE`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => f.write_str("NULL"),
            Value::Integer(v) => write!(f, "{v}"),
            Value::Text(v) => write!(f, "'{}'", v.replace('\'', "''")),
            Value::Boolean(true) => f.write_str("TRUE"),
            Value::Boolean(false) => f.write_str("FALSE"),
            Value::Real(r) => write!(f, "{r:?}"),
            Value::Json(text) => write!(f, "'{}'", text.replace('\'', "''")),
            Value::Vector(v) => write!(f, "'{}'", vector_text(v)),
        }
    }
}

/// `[1,2.5,-3]`: reads back as the same numbers.
pub fn vector_text(numbers: &[f32]) -> String {
    let mut out = String::from("[");
    for (i, n) in numbers.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let text = format!("{n:?}");
        out.push_str(text.strip_suffix(".0").unwrap_or(&text));
    }
    out.push(']');
    out
}

/// A row: one value per column, in column order.
pub type Row = Vec<Value>;

/// A column definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub data_type: DataType,
    pub not_null: bool,
    /// A primary key column is NOT NULL and its values are unique in the table.
    /// Phase 3 checks uniqueness by scanning the table (decision D1, revised
    /// 2026-12-06); Phase 5 replaces the scan with an index lookup.
    pub primary_key: bool,
}

impl Column {
    pub fn new(name: impl Into<String>, data_type: DataType) -> Column {
        Column {
            name: name.into(),
            data_type,
            not_null: false,
            primary_key: false,
        }
    }

    pub fn not_null(mut self) -> Column {
        self.not_null = true;
        self
    }

    /// Marks the primary key column. A primary key is always NOT NULL.
    pub fn primary_key(mut self) -> Column {
        self.primary_key = true;
        self.not_null = true;
        self
    }
}

impl fmt::Display for Column {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.name, self.data_type)?;
        if self.primary_key {
            f.write_str(" PRIMARY KEY")
        } else if self.not_null {
            f.write_str(" NOT NULL")
        } else {
            Ok(())
        }
    }
}

/// A table definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableSchema {
    pub id: TableId,
    pub name: String,
    pub columns: Vec<Column>,
}

impl TableSchema {
    /// Position of a column, by name (case-insensitive).
    pub fn column_index(&self, name: &str) -> Option<usize> {
        let name = name.to_ascii_lowercase();
        self.columns.iter().position(|c| c.name == name)
    }

    pub fn column_types(&self) -> Vec<DataType> {
        self.columns.iter().map(|c| c.data_type).collect()
    }

    pub fn primary_key(&self) -> Option<usize> {
        self.columns.iter().position(|c| c.primary_key)
    }

    /// Checks that `values` can be stored as a row of this table. A wrong number of
    /// values or a wrong type is `InvalidInput` (a mistake by the caller); a NULL in a
    /// NOT NULL column is `Constraint` (a rule of the table).
    pub fn check_row(&self, values: &[Value]) -> Result<()> {
        if values.len() != self.columns.len() {
            return Err(Error::InvalidInput(format!(
                "table {} has {} columns, but {} values were given",
                self.name,
                self.columns.len(),
                values.len()
            )));
        }
        for (column, value) in self.columns.iter().zip(values) {
            match value.data_type() {
                None if column.not_null => {
                    return Err(Error::Constraint(format!(
                        "column {}.{} cannot be NULL",
                        self.name, column.name
                    )));
                }
                Some(t) if t != column.data_type => {
                    return Err(Error::InvalidInput(format!(
                        "column {}.{} is {}, but the value {value} is {t}",
                        self.name, column.name, column.data_type
                    )));
                }
                _ if !value.is_sound() => {
                    return Err(Error::InvalidInput(format!(
                        "column {}.{}: {value} is not a proper {}",
                        self.name, column.name, column.data_type
                    )));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

impl fmt::Display for TableSchema {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (", self.name)?;
        for (i, column) in self.columns.iter().enumerate() {
            if i > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{column}")?;
        }
        f.write_str(")")
    }
}

/// Lowercases a table or column name and checks it: ASCII letters, digits and `_`,
/// not starting with a digit, 1 to 63 bytes.
pub fn normalize_name(name: &str, what: &str) -> Result<String> {
    let lower = name.to_ascii_lowercase();
    let valid_start = lower
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_');
    let valid_rest = lower
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !valid_start || !valid_rest || lower.len() > MAX_NAME_LEN {
        return Err(Error::InvalidInput(format!(
            "invalid {what} name '{name}': use 1 to {MAX_NAME_LEN} letters, digits or '_', \
             not starting with a digit"
        )));
    }
    Ok(lower)
}

fn check_type(column: &Column) -> Result<()> {
    if let DataType::Vector(n) = column.data_type {
        if n == 0 || n > MAX_DIMENSION {
            return Err(Error::InvalidInput(format!(
                "column {}: a VECTOR has 1 to {MAX_DIMENSION} numbers, not {n}",
                column.name
            )));
        }
    }
    if column.primary_key && !column.data_type.is_comparable() {
        return Err(Error::InvalidInput(format!(
            "column {}: a {} cannot be a PRIMARY KEY",
            column.name, column.data_type
        )));
    }
    Ok(())
}

/// Checks a new table definition and returns it with normalized names.
pub(crate) fn check_new_table(name: &str, columns: Vec<Column>) -> Result<(String, Vec<Column>)> {
    let name = normalize_name(name, "table")?;
    if columns.is_empty() || columns.len() > MAX_COLUMNS {
        return Err(Error::InvalidInput(format!(
            "table {name} must have 1 to {MAX_COLUMNS} columns, not {}",
            columns.len()
        )));
    }
    let mut seen = HashSet::new();
    let mut primary_keys = 0;
    let mut out = Vec::with_capacity(columns.len());
    for mut column in columns {
        column.name = normalize_name(&column.name, "column")?;
        if !seen.insert(column.name.clone()) {
            return Err(Error::InvalidInput(format!(
                "table {name} has two columns named {}",
                column.name
            )));
        }
        check_type(&column)?;
        if column.primary_key {
            primary_keys += 1;
            column.not_null = true;
        }
        out.push(column);
    }
    if primary_keys > 1 {
        return Err(Error::InvalidInput(format!(
            "table {name} has {primary_keys} PRIMARY KEY columns; only one is supported"
        )));
    }
    Ok((name, out))
}

/// Checks a column to be added to an existing table and returns it with its name
/// normalized.
///
/// Schema evolution rules (Phase 3):
/// - columns are only ever added at the end; existing columns keep their position,
///   name and type (no rename, retype or drop yet);
/// - rows stored before the column existed read it as NULL (the row format stores
///   its own column count), so no existing row is rewritten;
/// - therefore a new column must be nullable: NOT NULL and PRIMARY KEY are refused,
///   because existing rows would break them. Adding them needs a DEFAULT value stored
///   in the catalog (a later phase; see the Phase 3 hardening report).
pub(crate) fn check_new_column(schema: &TableSchema, column: Column) -> Result<Column> {
    let mut column = column;
    column.name = normalize_name(&column.name, "column")?;
    check_type(&column)?;
    if schema.columns.len() >= MAX_COLUMNS {
        return Err(Error::InvalidInput(format!(
            "table {} already has {MAX_COLUMNS} columns",
            schema.name
        )));
    }
    if schema.column_index(&column.name).is_some() {
        return Err(Error::InvalidInput(format!(
            "table {} already has a column named {}",
            schema.name, column.name
        )));
    }
    if column.primary_key || column.not_null {
        return Err(Error::InvalidInput(format!(
            "cannot add {column} to table {}: existing rows would read it as NULL; \
             only nullable columns can be added (DEFAULT values come in a later phase)",
            schema.name
        )));
    }
    Ok(column)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_columns_must_be_nullable_and_new() {
        let schema = users();
        let ok = check_new_column(&schema, Column::new("Email", DataType::Text)).unwrap();
        assert_eq!(ok.name, "email");
        for (column, expected) in [
            (Column::new("NAME", DataType::Text), "already has a column"),
            (
                Column::new("age", DataType::Integer).not_null(),
                "only nullable",
            ),
            (
                Column::new("k", DataType::Integer).primary_key(),
                "only nullable",
            ),
            (
                Column::new("1bad", DataType::Integer),
                "invalid column name",
            ),
        ] {
            let err = check_new_column(&schema, column).unwrap_err();
            assert!(err.to_string().contains(expected), "{err}");
        }
        let mut full = schema;
        full.columns = (0..MAX_COLUMNS)
            .map(|i| Column::new(format!("c{i}"), DataType::Integer))
            .collect();
        let err = check_new_column(&full, Column::new("x", DataType::Integer)).unwrap_err();
        assert!(err.to_string().contains("already has 255"), "{err}");
    }

    fn users() -> TableSchema {
        TableSchema {
            id: 1,
            name: "users".into(),
            columns: vec![
                Column::new("id", DataType::Integer).primary_key(),
                Column::new("name", DataType::Text).not_null(),
                Column::new("active", DataType::Boolean),
            ],
        }
    }

    #[test]
    fn type_codes_are_fixed() {
        assert_eq!(DataType::Integer.code(), 1);
        assert_eq!(DataType::Text.code(), 2);
        assert_eq!(DataType::Boolean.code(), 3);
        for code in 0..=255u8 {
            if let Some(t) = DataType::from_code(code) {
                assert_eq!(t.code(), code);
            }
        }
        assert_eq!(DataType::from_code(0), None);
    }

    #[test]
    fn values_print_as_sql_literals() {
        assert_eq!(Value::Null.to_string(), "NULL");
        assert_eq!(Value::from(-7).to_string(), "-7");
        assert_eq!(Value::from("it's").to_string(), "'it''s'");
        assert_eq!(Value::from(true).to_string(), "TRUE");
    }

    #[test]
    fn valid_rows_pass() {
        let t = users();
        t.check_row(&[1.into(), "Ada".into(), true.into()]).unwrap();
        t.check_row(&[2.into(), "Bob".into(), Value::Null]).unwrap();
    }

    #[test]
    fn wrong_count_type_and_null_are_refused() {
        let t = users();
        // Caller mistakes: InvalidInput.
        let count = t.check_row(&[1.into()]).unwrap_err();
        assert!(matches!(count, Error::InvalidInput(_)), "{count}");
        assert!(
            count.to_string().contains("3 columns, but 1 values"),
            "{count}"
        );
        let ty = t
            .check_row(&["1".into(), "Ada".into(), Value::Null])
            .unwrap_err();
        assert!(matches!(ty, Error::InvalidInput(_)), "{ty}");
        assert!(ty.to_string().contains("users.id is INTEGER"), "{ty}");
        // NULL in a NOT NULL column (and so in the primary key): Constraint.
        let null = t
            .check_row(&[1.into(), Value::Null, Value::Null])
            .unwrap_err();
        assert!(matches!(null, Error::Constraint(_)), "{null}");
        assert_eq!(
            null.to_string(),
            "constraint violated: column users.name cannot be NULL"
        );
        let pk = t
            .check_row(&[Value::Null, "Ada".into(), Value::Null])
            .unwrap_err();
        assert!(matches!(pk, Error::Constraint(_)), "{pk}");
        assert!(pk.to_string().contains("users.id cannot be NULL"), "{pk}");
    }

    #[test]
    fn names_are_lowercased_and_checked() {
        assert_eq!(normalize_name("Users_2", "table").unwrap(), "users_2");
        assert_eq!(normalize_name("_x", "table").unwrap(), "_x");
        for bad in ["", "2x", "a-b", "a b", "naïve", &"a".repeat(64)] {
            assert!(normalize_name(bad, "table").is_err(), "{bad:?} accepted");
        }
        assert!(normalize_name(&"a".repeat(63), "table").is_ok());
    }

    #[test]
    fn new_table_rules() {
        let (name, cols) = check_new_table(
            "Users",
            vec![Column::new("ID", DataType::Integer).primary_key()],
        )
        .unwrap();
        assert_eq!(name, "users");
        assert_eq!(cols[0].name, "id");
        assert!(cols[0].not_null);

        assert!(check_new_table("t", vec![]).is_err());
        let dup = check_new_table(
            "t",
            vec![
                Column::new("a", DataType::Integer),
                Column::new("A", DataType::Text),
            ],
        )
        .unwrap_err();
        assert!(dup.to_string().contains("two columns named a"), "{dup}");
        let two_pk = check_new_table(
            "t",
            vec![
                Column::new("a", DataType::Integer).primary_key(),
                Column::new("b", DataType::Integer).primary_key(),
            ],
        );
        assert!(two_pk.is_err());
        let many: Vec<_> = (0..=MAX_COLUMNS)
            .map(|i| Column::new(format!("c{i}"), DataType::Integer))
            .collect();
        assert!(check_new_table("t", many).is_err());
    }

    #[test]
    fn primary_key_flag_without_not_null_is_corrected() {
        let mut col = Column::new("id", DataType::Integer);
        col.primary_key = true; // set by hand, not via primary_key()
        let (_, cols) = check_new_table("t", vec![col]).unwrap();
        assert!(cols[0].not_null);
    }

    #[test]
    fn schema_display_and_lookup() {
        let t = users();
        assert_eq!(
            t.to_string(),
            "users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, active BOOLEAN)"
        );
        assert_eq!(t.column_index("NAME"), Some(1));
        assert_eq!(t.column_index("nope"), None);
        assert_eq!(t.primary_key(), Some(0));
    }
}
