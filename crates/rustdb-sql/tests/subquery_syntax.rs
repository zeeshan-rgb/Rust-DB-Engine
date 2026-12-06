//! Phase 4b part 3, step 1: the syntax of subqueries, EXISTS, IN and INSERT ...
//! SELECT. What the names mean is the binder's business (step 3); here only the tree.

use rustdb_common::Error;
use rustdb_sql::{
    parse, parse_expression, BinaryOp, Expr, InSet, InsertSource, Select, SelectItem, Statement,
    UnaryOp, MAX_BRACKET_DEPTH, MAX_EXPRESSION_DEPTH, MAX_SUBQUERY_DEPTH,
};

fn one(sql: &str) -> Statement {
    let mut all = parse(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!(all.len(), 1, "{sql}");
    all.remove(0)
}

fn select(sql: &str) -> Select {
    match one(sql) {
        Statement::Select(s) => s,
        other => panic!("{sql}: {other:?}"),
    }
}

fn expr(sql: &str) -> Expr {
    parse_expression(sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn error(sql: &str) -> String {
    match parse(sql) {
        Err(e @ Error::Syntax(_)) => e.to_string(),
        other => panic!("{sql} should be a syntax error, got {other:?}"),
    }
}

fn expr_error(sql: &str) -> String {
    match parse_expression(sql) {
        Err(e @ Error::Syntax(_)) => e.to_string(),
        other => panic!("{sql} should be a syntax error, got {other:?}"),
    }
}

/// Parses, prints, parses again: the statement must not change, and printing must
/// be stable. Returns the printed text.
fn round_trip(sql: &str) -> String {
    let first = one(sql);
    let printed = first.to_string();
    assert_eq!(one(&printed), first, "{sql} printed as {printed}");
    assert_eq!(one(&printed).to_string(), printed, "printing is stable");
    printed
}

fn col(name: &str) -> Expr {
    Expr::Column(name.into())
}

/// The one expression of `SELECT <expr> FROM t`.
fn item(s: &Select) -> &Expr {
    match &s.items[..] {
        [SelectItem::Expr { expr, .. }] => expr,
        other => panic!("{other:?}"),
    }
}

#[test]
fn every_form() {
    // A scalar subquery, with everything a SELECT can have inside it.
    let s = select(
        "SELECT (SELECT MAX(o.amount) FROM orders o JOIN customers c ON c.id = o.customer \
         WHERE o.amount > 0 GROUP BY c.city HAVING COUNT(*) > 1 ORDER BY c.city DESC LIMIT 1) \
         AS top FROM t",
    );
    let Expr::Subquery(inner) = item(&s) else {
        panic!("{s:?}")
    };
    assert_eq!(inner.from.joins.len(), 1);
    assert_eq!(inner.limit, Some(1));

    // EXISTS, and NOT EXISTS as NOT applied to it.
    let s = select("SELECT * FROM c WHERE NOT EXISTS (SELECT 1 FROM o WHERE o.c = c.id)");
    let Some(Expr::Unary {
        op: UnaryOp::Not,
        expr: operand,
    }) = &s.filter
    else {
        panic!("{s:?}")
    };
    assert!(matches!(**operand, Expr::Exists(_)));

    // IN and NOT IN, with a subquery or a list.
    for (sql, negated, list) in [
        ("a IN (SELECT b FROM t)", false, false),
        ("a NOT IN (SELECT b FROM t)", true, false),
        ("a IN (1, 2, NULL)", false, true),
        ("a NOT IN ('x')", true, true),
    ] {
        let Expr::In {
            expr: left,
            set,
            negated: n,
        } = expr(sql)
        else {
            panic!("{sql}")
        };
        assert_eq!(*left, col("a"), "{sql}");
        assert_eq!(n, negated, "{sql}");
        assert_eq!(matches!(set, InSet::List(_)), list, "{sql}");
    }

    // INSERT ... SELECT, with and without a column list.
    for (sql, columns) in [
        (
            "INSERT INTO archive SELECT * FROM orders WHERE amount < 10",
            None,
        ),
        (
            "INSERT INTO archive (id, amount) SELECT id, amount * 2 FROM orders",
            Some(vec!["id".to_string(), "amount".to_string()]),
        ),
    ] {
        let Statement::Insert {
            table,
            columns: c,
            source: InsertSource::Select(_),
        } = one(sql)
        else {
            panic!("{sql}")
        };
        assert_eq!((table.as_str(), c), ("archive", columns), "{sql}");
    }

    // A subquery inside a subquery, and in UPDATE and DELETE.
    let s = select("SELECT a FROM t WHERE a IN (SELECT b FROM u WHERE EXISTS (SELECT 1 FROM v))");
    assert!(matches!(s.filter, Some(Expr::In { .. })));
    assert!(matches!(
        one("UPDATE t SET a = (SELECT MAX(b) FROM u) WHERE a NOT IN (SELECT c FROM v)"),
        Statement::Update { .. }
    ));
    assert!(matches!(
        one("DELETE FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.x = t.x)"),
        Statement::Delete { .. }
    ));
}

#[test]
fn in_binds_like_a_comparison() {
    // The left side is a whole additive expression.
    let Expr::In { expr: left, .. } = expr("a + 1 IN (2, 3)") else {
        panic!()
    };
    assert!(matches!(
        *left,
        Expr::Binary {
            op: BinaryOp::Add,
            ..
        }
    ));
    // NOT before the operand is NOT of the whole IN.
    assert!(matches!(
        expr("NOT a IN (1)"),
        Expr::Unary {
            op: UnaryOp::Not,
            ..
        }
    ));
    // AND and OR take INs as operands.
    assert!(matches!(
        expr("a IN (1) AND b NOT IN (2)"),
        Expr::Binary {
            op: BinaryOp::And,
            ..
        }
    ));
    // List values are full expressions.
    let Expr::In {
        set: InSet::List(values),
        ..
    } = expr("a IN (1 + 1, b OR c, (SELECT d FROM t))")
    else {
        panic!()
    };
    assert_eq!(values.len(), 3);
    assert!(matches!(values[2], Expr::Subquery(_)));
    // Like comparisons, IN does not chain without brackets.
    for sql in [
        "a IN (1) = TRUE",
        "a = 1 IN (TRUE)",
        "a IN (1) IN (TRUE)",
        "a IN (1) IS NULL",
        "a IS NULL IN (TRUE)",
        "a < b NOT IN (TRUE)",
    ] {
        assert!(
            expr_error(sql).contains("comparisons cannot be chained"),
            "{sql}"
        );
    }
    assert!(matches!(expr("(a IN (1)) = TRUE"), Expr::Binary { .. }));
    assert!(matches!(expr("(a = 1) IN (TRUE)"), Expr::In { .. }));
    // A scalar subquery is a value like any other.
    assert!(matches!(
        expr("(SELECT a FROM t) * 2 + 1"),
        Expr::Binary {
            op: BinaryOp::Add,
            ..
        }
    ));
    assert!(matches!(expr("-(SELECT a FROM t)"), Expr::Unary { .. }));
    assert!(matches!(expr("((SELECT a FROM t))"), Expr::Subquery(_)));
}

#[test]
fn printing() {
    for (sql, printed) in [
        (
            "select (select max(b) from u) as m from t",
            "SELECT (SELECT MAX(b) FROM u) AS m FROM t",
        ),
        (
            "select * from t where not exists (select * from u where u.a = t.a)",
            "SELECT * FROM t WHERE NOT EXISTS (SELECT * FROM u WHERE u.a = t.a)",
        ),
        (
            "select * from t where a not in (select b from u) and c in (1,2)",
            "SELECT * FROM t WHERE a NOT IN (SELECT b FROM u) AND c IN (1, 2)",
        ),
        (
            "select * from t where not a in (1)",
            "SELECT * FROM t WHERE NOT a IN (1)",
        ),
        (
            "select * from t where (a = 1) in (true) or (not a) in (false)",
            "SELECT * FROM t WHERE (a = 1) IN (TRUE) OR (NOT a) IN (FALSE)",
        ),
        (
            "select * from t where (a + 1 in (2)) = (b in (3))",
            "SELECT * FROM t WHERE (a + 1 IN (2)) = (b IN (3))",
        ),
        (
            "insert into t (a) select b from u order by b limit 3",
            "INSERT INTO t (a) SELECT b FROM u ORDER BY b LIMIT 3",
        ),
        (
            "update t set a = -(select b from u)",
            "UPDATE t SET a = -(SELECT b FROM u)",
        ),
        (
            "delete from t where (select count(*) from u) > 2",
            "DELETE FROM t WHERE (SELECT COUNT(*) FROM u) > 2",
        ),
    ] {
        assert_eq!(round_trip(sql), printed, "{sql}");
    }
}

#[test]
fn errors() {
    for (sql, want) in [
        (
            "SELECT * FROM t WHERE a IN 1",
            "1:28: expected '(' after IN, found number 1",
        ),
        (
            "SELECT * FROM t WHERE a IN ()",
            "1:29: expected an expression, found ')'",
        ),
        (
            "SELECT * FROM t WHERE a NOT IN 1",
            "1:32: expected '(' after IN, found number 1",
        ),
        (
            "SELECT * FROM t WHERE a NOT 1",
            "1:25: expected ';' or end of input, found NOT",
        ),
        (
            "SELECT * FROM t WHERE EXISTS 1",
            "1:30: expected '(' after EXISTS, found number 1",
        ),
        (
            "SELECT * FROM t WHERE EXISTS (1)",
            "1:31: expected SELECT (EXISTS takes a subquery), found number 1",
        ),
        (
            "SELECT * FROM t WHERE a IN (SELECT b FROM u",
            "1:44: expected ')' after the subquery, found end of input",
        ),
        (
            "SELECT (SELECT a FROM t; ",
            "1:24: expected ')' after the subquery, found ';'",
        ),
        (
            "SELECT (SELECT) FROM t",
            "1:15: expected an expression, found ')'",
        ),
        ("SELECT (SELECT a) FROM t", "1:17: expected FROM, found ')'"),
        (
            "INSERT INTO t VALUES SELECT 1",
            "1:22: expected '(', found SELECT",
        ),
        (
            "INSERT INTO t (SELECT a FROM u)",
            "1:16: expected column name, found SELECT (SELECT is a reserved word)",
        ),
        // IN and EXISTS are reserved words now.
        (
            "CREATE TABLE in (a INTEGER)",
            "1:14: expected table name, found IN (IN is a reserved word)",
        ),
        (
            "SELECT exists FROM t",
            "1:15: expected '(' after EXISTS, found FROM",
        ),
    ] {
        assert_eq!(error(sql), format!("syntax error at {want}"), "{sql}");
    }
}

/// Runs `f` on a thread with a 1 MiB stack, the size of a Windows main thread.
fn on_small_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap();
}

/// `k` subqueries nested in WHERE, around `inner`.
fn nested(k: usize, inner: &str) -> String {
    format!(
        "SELECT a FROM t WHERE {}{inner}{}",
        "(SELECT a FROM t WHERE ".repeat(k),
        ")".repeat(k)
    )
}

#[test]
fn limits_hold_across_subqueries() {
    on_small_stack(|| {
        let s = MAX_SUBQUERY_DEPTH;
        let b = MAX_BRACKET_DEPTH;
        let d = MAX_EXPRESSION_DEPTH;
        // Exactly at the limits, all on one path: s subqueries (s brackets and s
        // levels), then the other b - s brackets each with a NOT, then minus signs
        // up to depth d. Parsed, printed, parsed again, compared and dropped.
        let worst = nested(
            s,
            &format!(
                "{}{}a{}",
                "NOT (".repeat(b - s),
                "- ".repeat(d - s - (b - s) - 1),
                ")".repeat(b - s)
            ),
        );
        round_trip(&worst);

        // One subquery too many.
        let sql = nested(s + 1, "a");
        let at = "SELECT a FROM t WHERE ".len() + s * "(SELECT a FROM t WHERE ".len() + 1;
        assert_eq!(
            error(&sql),
            format!("syntax error at 1:{at}: subqueries are nested too deeply (at most {s})")
        );
        // A subquery's bracket counts with the brackets around it.
        let sql = format!(
            "SELECT a FROM t WHERE {}(SELECT a FROM t){}",
            "(".repeat(b),
            ")".repeat(b)
        );
        assert!(
            error(&sql).contains(&format!("brackets are nested too deeply (at most {b})")),
            "{}",
            error(&sql)
        );
        // The depth limit counts levels inside subqueries too: one more minus sign
        // than in `worst` is one level too many.
        let sql = nested(
            s,
            &format!(
                "{}{}a{}",
                "NOT (".repeat(b - s),
                "- ".repeat(d - s - (b - s)),
                ")".repeat(b - s)
            ),
        );
        assert!(
            error(&sql).contains(&format!(
                "expression is nested too deeply (at most {d} levels)"
            )),
            "{}",
            error(&sql)
        );
        // A subquery deep inside an IN list counts the same way.
        let deep = format!("a{}", " + a".repeat(d - 2));
        assert!(parse(&format!("SELECT a FROM t WHERE (SELECT {deep} FROM t) > 0")).is_err());
        assert!(parse(&format!(
            "SELECT a FROM t WHERE x IN ((SELECT {deep} FROM t))"
        ))
        .is_err());
        let fits = format!("a{}", " + a".repeat(d - 4));
        round_trip(&format!(
            "SELECT a FROM t WHERE x IN ((SELECT {fits} FROM t))"
        ));
    });
}
