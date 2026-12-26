//! The syntax of Phase 13: REAL numbers, CAST, the new types, full-text indexes, views,
//! triggers and functions.

use rustdb_sql::{parse, parse_expression, Expr, Literal, Real};

fn error(sql: &str) -> String {
    match parse(sql) {
        Ok(tree) => panic!("{sql} parsed: {tree:?}"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn real_numbers() {
    for (sql, r) in [
        ("1.5", 1.5),
        ("-1.5", -1.5),
        ("007.250", 7.25),
        ("1e3", 1000.0),
        ("2E-2", 0.02),
        ("1.5e+2", 150.0),
        ("9999999999999999999.0", 1e19),
        ("-0.0", 0.0),
    ] {
        let expected = Expr::Literal(Literal::Real(Real::new(r).unwrap()));
        assert_eq!(parse_expression(sql).unwrap(), expected, "{sql}");
    }
    assert_eq!(parse_expression("-0.0").unwrap().to_string(), "0.0");
    assert_eq!(parse_expression("-(1.5)").unwrap().to_string(), "-(1.5)");
    assert_eq!(parse_expression("- -1.5").unwrap().to_string(), "- -1.5");
    for (sql, why) in [
        ("1.", "1:3: a digit must follow"),
        ("1.e5", "a digit must follow"),
        ("1.5.2", "cannot be followed by letters"),
        ("1e", "cannot be followed by letters"),
        ("1e5x", "cannot be followed by letters"),
        ("1e+", "cannot be followed by letters"),
        ("1e999", "too large for REAL"),
        ("99999999999999999999", "write 1e20 for a REAL"),
    ] {
        let e = parse_expression(sql).unwrap_err().to_string();
        assert!(e.contains(why), "{sql}: {e}");
    }
    assert!(Real::new(f64::NAN).is_none() && Real::new(f64::INFINITY).is_none());
}

#[test]
fn statements_print_as_canonical_sql_and_parse_back() {
    for (sql, printed) in [
        (
            "create table t (a real not null, b json, v vector ( 3 ))",
            "CREATE TABLE t (a REAL NOT NULL, b JSON, v VECTOR(3))",
        ),
        (
            "create fulltext index i on t (body)",
            "CREATE FULLTEXT INDEX i ON t (body)",
        ),
        (
            "create view V as select a, cast(b as text) as x from t where a > 1 limit 3",
            "CREATE VIEW v AS SELECT a, CAST(b AS TEXT) AS x FROM t WHERE a > 1 LIMIT 3",
        ),
        (
            "create trigger g after update on t when new.a <> old.a do insert into log values (new.a)",
            "CREATE TRIGGER g AFTER UPDATE ON t WHEN new.a <> old.a DO INSERT INTO log VALUES (new.a)",
        ),
        (
            "create trigger g after delete on t do raise 'it''s kept'",
            "CREATE TRIGGER g AFTER DELETE ON t DO RAISE 'it''s kept'",
        ),
        (
            "create function f () returns integer as 1",
            "CREATE FUNCTION f () RETURNS INTEGER AS 1",
        ),
        (
            "create function f(a real, b vector(2)) returns real as a * 2.0",
            "CREATE FUNCTION f (a REAL, b VECTOR(2)) RETURNS REAL AS a * 2.0",
        ),
        ("drop view v", "DROP VIEW v"),
        ("drop trigger v", "DROP TRIGGER v"),
        ("drop function v", "DROP FUNCTION v"),
        ("show views", "SHOW VIEWS"),
        ("show triggers", "SHOW TRIGGERS"),
        ("show functions", "SHOW FUNCTIONS"),
        // None of the new words is reserved.
        (
            "select view, real, json, trigger, after, cast from vector",
            "SELECT view, real, json, trigger, after, cast FROM vector",
        ),
    ] {
        let first = parse(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(first[0].to_string(), printed, "{sql}");
        assert_eq!(parse(printed).unwrap(), first, "{printed}");
    }
}

#[test]
fn mistakes_are_named() {
    for (sql, why) in [
        (
            "create table t (a vector)",
            "expected '(' (as in VECTOR(3))",
        ),
        (
            "create table t (a vector(0))",
            "cannot have this many numbers",
        ),
        (
            "create table t (a vector(70000))",
            "cannot have this many numbers",
        ),
        ("create table t (a vector(x))", "how many numbers"),
        ("create table t (a float)", "JSON or VECTOR(n)"),
        ("create fulltext index i on t (a, b)", "has one column"),
        ("create fulltext table t", "expected INDEX"),
        ("create view v select 1 from t", "expected AS"),
        ("create view v as delete from t", "expected SELECT"),
        (
            "create trigger g before insert on t do delete from t",
            "expected AFTER",
        ),
        (
            "create trigger g after select on t do delete from t",
            "INSERT, UPDATE or DELETE",
        ),
        (
            "create trigger g after insert on t delete from t",
            "expected WHEN or DO",
        ),
        (
            "create trigger g after insert on t when a delete from t",
            "expected DO",
        ),
        (
            "create trigger g after insert on t do select 1 from t",
            "DELETE or RAISE",
        ),
        (
            "create trigger g after insert on t do raise 5",
            "a message in quotes",
        ),
        ("create function f(a) returns text as a", "a type"),
        ("create function f(a text) as a", "expected RETURNS"),
        ("create function f(a text) returns text a", "expected AS"),
        ("select cast(1 real) from t", "expected AS"),
        ("select cast(1 as) from t", "a type"),
        ("drop", "TABLE, INDEX, VIEW, TRIGGER, FUNCTION or USER"),
        ("show things", "VIEWS, TRIGGERS, FUNCTIONS"),
    ] {
        let e = error(sql);
        assert!(e.contains(why), "{sql}: {e}");
    }
}

/// CAST counts as a level and a bracket like any other call.
#[test]
fn casts_are_not_nested_too_deeply() {
    let nested = |n: usize| {
        let sql = format!("{}1{}", "cast(".repeat(n), " as real)".repeat(n));
        parse_expression(&sql)
    };
    nested(32).unwrap();
    let e = nested(33).unwrap_err().to_string();
    assert!(e.contains("nested too deeply"), "{e}");
    let long = format!("cast({} as real)", ["1"; 128].join("+"));
    let e = parse_expression(&long).unwrap_err().to_string();
    assert!(e.contains("too deep"), "{e}");
}
