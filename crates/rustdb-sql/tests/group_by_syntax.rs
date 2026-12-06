//! Phase 4b part 1, step 1: the syntax of GROUP BY, HAVING and function calls.
//! What the calls mean is the binder's business (step 2); here only the tree.

use rustdb_common::Error;
use rustdb_sql::{
    parse, parse_expression, BinaryOp, CallArgs, ColumnRef, Expr, Literal, OrderBy, Select,
    SelectItem, Statement, MAX_BRACKET_DEPTH,
};

fn select(sql: &str) -> Select {
    match parse(sql).unwrap_or_else(|e| panic!("{sql}: {e}")).pop() {
        Some(Statement::Select(s)) => s,
        other => panic!("{sql}: {other:?}"),
    }
}

fn error(sql: &str) -> String {
    match parse(sql) {
        Err(e @ Error::Syntax(_)) => e.to_string(),
        other => panic!("{sql} should be a syntax error, got {other:?}"),
    }
}

fn call(name: &str, args: CallArgs) -> Expr {
    Expr::Call {
        name: name.into(),
        args,
    }
}

fn col(name: &str) -> Expr {
    Expr::Column(name.into())
}

#[test]
fn a_full_grouped_select() {
    let s = select(
        "SELECT city, COUNT(*) AS n, SUM(age) FROM people WHERE active \
         GROUP BY city, zone HAVING COUNT(*) > 1 ORDER BY n DESC LIMIT 3",
    );
    assert_eq!(
        s.items,
        [
            SelectItem::Expr {
                expr: col("city"),
                alias: None
            },
            SelectItem::Expr {
                expr: call("count", CallArgs::Star),
                alias: Some("n".into())
            },
            SelectItem::Expr {
                expr: call("sum", CallArgs::List(vec![col("age")])),
                alias: None
            },
        ]
    );
    assert_eq!(s.filter, Some(col("active")));
    assert_eq!(
        s.group_by,
        [ColumnRef::from("city"), ColumnRef::from("zone")]
    );
    assert_eq!(
        s.having,
        Some(Expr::Binary {
            op: BinaryOp::Gt,
            left: Box::new(call("count", CallArgs::Star)),
            right: Box::new(Expr::Literal(Literal::Integer(1))),
        })
    );
    assert_eq!(
        s.order_by,
        [OrderBy {
            column: "n".into(),
            descending: true
        }]
    );
    assert_eq!(s.limit, Some(3));
}

#[test]
fn printing_round_trips_with_upper_case_function_names() {
    for (sql, printed) in [
        (
            "select count(*), Sum(a + 1) from t group by a having max(b) <> 'x'",
            "SELECT COUNT(*), SUM(a + 1) FROM t GROUP BY a HAVING MAX(b) <> 'x'",
        ),
        (
            "SELECT f(), g(a, -b, (c)) FROM t",
            "SELECT F(), G(a, -b, c) FROM t",
        ),
        (
            "SELECT -COUNT(*), NOT f(x) FROM t HAVING COUNT(*) * 2 > 3",
            "SELECT -COUNT(*), NOT F(x) FROM t HAVING COUNT(*) * 2 > 3",
        ),
        (
            "SELECT a FROM t GROUP BY a ORDER BY a LIMIT 1",
            "SELECT a FROM t GROUP BY a ORDER BY a LIMIT 1",
        ),
    ] {
        let tree = parse(sql).unwrap();
        assert_eq!(tree[0].to_string(), printed, "{sql}");
        assert_eq!(parse(printed).unwrap(), tree, "{printed}");
    }
}

#[test]
fn function_names_are_not_reserved() {
    // Decision D3: a column called count still works; only `count(` is a call.
    assert_eq!(parse_expression("count").unwrap(), col("count"));
    assert_eq!(
        parse_expression("count + sum").unwrap(),
        Expr::Binary {
            op: BinaryOp::Add,
            left: Box::new(col("count")),
            right: Box::new(col("sum")),
        }
    );
    assert!(parse("CREATE TABLE count (sum INTEGER, max TEXT)").is_ok());
    assert_eq!(
        parse_expression("COUNT (*)").unwrap(),
        call("count", CallArgs::Star),
        "a space before the bracket is fine"
    );
}

#[test]
fn group_and_having_are_reserved() {
    assert!(error("CREATE TABLE group (a INTEGER)").contains("GROUP is a reserved word"));
    assert!(error("SELECT having FROM t").contains("expected an expression, found HAVING"));
}

#[test]
fn mistakes_are_syntax_errors_with_positions() {
    for (sql, want) in [
        ("SELECT a FROM t GROUP a", "1:23: expected BY, found name a"),
        (
            "SELECT a FROM t GROUP BY",
            "1:25: expected column name, found end of input",
        ),
        // GROUP BY takes column names only (decision D6).
        (
            "SELECT a FROM t GROUP BY a + 1",
            "1:28: expected ';' or end of input, found '+'",
        ),
        (
            "SELECT a FROM t HAVING a GROUP BY a",
            "1:26: expected ';' or end of input, found GROUP",
        ),
        (
            "SELECT a FROM t ORDER BY a GROUP BY a",
            "1:28: expected ';' or end of input, found GROUP",
        ),
        (
            "SELECT a FROM t HAVING",
            "1:23: expected an expression, found end of input",
        ),
        (
            "SELECT COUNT(* FROM t",
            "1:16: expected ')' (* stands alone, as in COUNT(*))",
        ),
        (
            "SELECT COUNT(*, a) FROM t",
            "1:15: expected ')' (* stands alone",
        ),
        (
            "SELECT f(a b) FROM t",
            "1:12: expected ',' or ')', found name b",
        ),
        (
            "SELECT f(a,) FROM t",
            "1:12: expected an expression, found ')'",
        ),
        (
            "SELECT COUNT(DISTINCT a) FROM t",
            "1:23: expected ',' or ')', found name a",
        ),
        (
            "SELECT f(*), * FROM t",
            "1:14: '*' must be the whole select list",
        ),
    ] {
        let e = error(sql);
        assert!(e.contains(want), "{sql}\n  got:  {e}\n  want: {want}");
    }
}

#[test]
fn call_brackets_count_toward_the_bracket_limit() {
    let nested = |n: usize| format!("{}a{}", "f(".repeat(n), ")".repeat(n));
    assert!(parse_expression(&nested(MAX_BRACKET_DEPTH)).is_ok());
    let e = parse_expression(&nested(MAX_BRACKET_DEPTH + 1)).unwrap_err();
    assert!(
        e.to_string().contains("brackets are nested too deeply"),
        "{e}"
    );
    // Mixed with plain brackets, the limit is the same.
    let mixed = format!(
        "{}a{}",
        "(f(".repeat(MAX_BRACKET_DEPTH / 2 + 1),
        "))".repeat(MAX_BRACKET_DEPTH / 2 + 1)
    );
    assert!(parse_expression(&mixed).is_err());
}

/// The deepest input the limits allow, made of calls instead of plain brackets, still
/// parses (and prints and drops) on a 1 MiB stack, the size of a small thread.
#[test]
fn deepest_calls_fit_a_small_stack() {
    let worst = format!(
        "{}{}a{}",
        "f(b, ".repeat(MAX_BRACKET_DEPTH),
        "- ".repeat(rustdb_sql::MAX_EXPRESSION_DEPTH - MAX_BRACKET_DEPTH - 2),
        ")".repeat(MAX_BRACKET_DEPTH)
    );
    std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(move || {
            let tree = parse_expression(&worst).unwrap_or_else(|e| panic!("{e}"));
            let printed = tree.to_string();
            assert_eq!(parse_expression(&printed).unwrap(), tree);
        })
        .unwrap()
        .join()
        .expect("parsing the deepest calls must not overflow a 1 MiB stack");
}
