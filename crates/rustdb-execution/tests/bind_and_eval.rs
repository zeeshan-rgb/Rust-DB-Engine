//! Step 3 end to end: SQL text → parser → binder → evaluation, and binding against a
//! real database file.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use rustdb_catalog::{Column, DataType, Database, Value};
use rustdb_common::Error;
use rustdb_execution::{bind, bind_expression, BoundStatement, Env};
use rustdb_sql::{parse, parse_expression};

/// Evaluates an expression that names no columns.
fn eval(sql: &str) -> Result<Value, Error> {
    let expr = parse_expression(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let (bound, _) = bind_expression(&expr, None)?;
    bound.eval(&[], &mut Env::detached())
}

fn value(sql: &str) -> Value {
    eval(sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

#[test]
fn sql_expressions_evaluate_as_specified() {
    for (sql, want) in [
        ("1 + 2 * 3", Value::from(7)),
        ("(1 + 2) * 3", 9.into()),
        ("7 / 2", 3.into()),
        ("-7 / 2", (-3).into()),
        ("- -5", 5.into()),
        ("-9223372036854775808 / 1", i64::MIN.into()),
        ("'abc' = 'abc'", true.into()),
        ("'abc' < 'abd'", true.into()),
        ("'Zebra' < 'apple'", true.into()),
        ("FALSE < TRUE", true.into()),
        ("NULL IS NULL", true.into()),
        ("1 IS NOT NULL", true.into()),
        ("NULL = NULL", Value::Null),
        ("NULL + 1", Value::Null),
        ("NOT NULL", Value::Null),
        ("NULL AND FALSE", false.into()),
        ("NULL OR TRUE", true.into()),
        ("NULL AND TRUE", Value::Null),
        ("1 < 2 AND 'a' <> 'b'", true.into()),
        // Stops early, so the division never runs.
        ("FALSE AND 1 / 0 = 1", false.into()),
        ("TRUE OR 1 / 0 = 1", true.into()),
        ("NULL / 0", Value::Null),
    ] {
        assert_eq!(value(sql), want, "{sql}");
    }
}

#[test]
fn runtime_errors_are_invalid_input() {
    for (sql, msg) in [
        (
            "9223372036854775807 + 1",
            "integer overflow: 9223372036854775807 + 1",
        ),
        ("-9223372036854775808 - 1", "integer overflow"),
        ("-9223372036854775808 * -1", "integer overflow"),
        ("-9223372036854775808 / -1", "integer overflow"),
        ("-(-9223372036854775808)", "integer overflow"),
        ("1 / 0", "division by zero: 1 / 0"),
        ("1 / (2 - 2)", "division by zero"),
        ("TRUE AND 1 / 0 = 1", "division by zero"),
    ] {
        let e = eval(sql).unwrap_err();
        assert!(matches!(e, Error::InvalidInput(_)), "{sql}: {e}");
        assert!(e.to_string().contains(msg), "{sql}: {e}");
    }
    // Type errors are found when binding, before evaluation.
    let e = eval("1 + 'a'").unwrap_err();
    assert!(e.to_string().contains("type error"), "{e}");
}

/// The deepest expressions the parser accepts also bind and evaluate on a 1 MiB
/// stack (a Windows main thread), in a debug build: both recurse once per level.
#[test]
fn deepest_expressions_bind_and_evaluate_on_a_small_stack() {
    std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(|| {
            let d = rustdb_sql::MAX_EXPRESSION_DEPTH;
            let b = rustdb_sql::MAX_BRACKET_DEPTH;
            for (sql, want) in [
                (format!("1{}", " + 1".repeat(d - 1)), Value::from(d as i64)),
                (
                    format!("{}TRUE", "NOT ".repeat(d - 1)),
                    Value::Boolean((d - 1).is_multiple_of(2)),
                ),
                (
                    format!("{}1", "- ".repeat(d - 1)), // The last "- 1" is the literal -1; the d - 2 signs before it negate it.
                    Value::from(if d.is_multiple_of(2) { -1 } else { 1 }),
                ),
                (
                    format!(
                        "{}{}TRUE{}",
                        "NOT (".repeat(b),
                        "NOT ".repeat(d - 1 - b),
                        ")".repeat(b)
                    ),
                    Value::Boolean((d - 1).is_multiple_of(2)),
                ),
                (
                    format!("1 = 1{}", " OR 1 = 1".repeat(d - 2)),
                    Value::Boolean(true),
                ),
            ] {
                assert_eq!(eval(&sql).unwrap(), want, "{}...", &sql[..20]);
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

struct TempFile(PathBuf);

impl TempFile {
    fn new() -> TempFile {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        TempFile(std::env::temp_dir().join(format!("rustdb-exec-{}-{n}.rdb", std::process::id())))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn binds_against_a_real_database() {
    let file = TempFile::new();
    let mut db = Database::create(&file.0).unwrap();
    db.create_table(
        "users",
        vec![
            Column::new("id", DataType::Integer).primary_key(),
            Column::new("name", DataType::Text).not_null(),
            Column::new("age", DataType::Integer),
        ],
    )
    .unwrap();
    let bind_one = |db: &Database, sql: &str| bind(&parse(sql).unwrap()[0], db);

    // The bound filter, run against stored rows, picks the right ones.
    db.insert("users", vec![1.into(), "ada".into(), 36.into()])
        .unwrap();
    db.insert("users", vec![2.into(), "bob".into(), Value::Null])
        .unwrap();
    db.insert("users", vec![3.into(), "cy".into(), 17.into()])
        .unwrap();
    let BoundStatement::Select(select) = bind_one(
        &db,
        "SELECT name, age + 1 AS next FROM users WHERE age >= 18 OR age IS NULL",
    )
    .unwrap() else {
        panic!()
    };
    let mut scan = db.scan("users").unwrap();
    let mut out = Vec::new();
    while let Some((_, row)) = scan.next(&mut db).unwrap() {
        if select
            .filter
            .as_ref()
            .unwrap()
            .eval(&row, &mut Env::detached())
            .unwrap()
            == Value::Boolean(true)
        {
            let projected: Vec<Value> = select
                .columns
                .iter()
                .map(|c| c.expr.eval(&row, &mut Env::detached()).unwrap())
                .collect();
            out.push(projected);
        }
    }
    out.sort_by_key(|r| r[0].to_string());
    assert_eq!(
        out,
        vec![
            vec![Value::from("ada"), 37.into()],
            vec![Value::from("bob"), Value::Null],
        ]
    );

    // Unknown names, and a table created after the first bind, are seen.
    let e = bind_one(&db, "SELECT * FROM orders").unwrap_err();
    assert_eq!(e.to_string(), "invalid input: no table named orders");
    db.create_table("orders", vec![Column::new("n", DataType::Integer)])
        .unwrap();
    assert!(bind_one(&db, "SELECT n FROM orders").is_ok());
    let e = bind_one(&db, "INSERT INTO users (id) VALUES (4)").unwrap_err();
    assert!(matches!(e, Error::Constraint(_)), "{e}");
    db.close().unwrap();
}
