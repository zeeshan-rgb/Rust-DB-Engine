//! Phase 4b part 2, step 1: the syntax of joins, table aliases, qualified column
//! names and `t.*`. What the names mean is the binder's business (step 2); here
//! only the tree.

use rustdb_common::Error;
use rustdb_sql::{
    parse, parse_expression, tokenize, BinaryOp, ColumnRef, Expr, FromClause, Join, JoinKind,
    OrderBy, Select, SelectItem, Statement, TableRef, TokenKind, MAX_JOIN_TABLES,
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

/// Parses, prints, parses again: the tree must not change. Returns the printed text.
fn round_trip(sql: &str) -> String {
    let first = select(sql);
    let printed = first.to_string();
    assert_eq!(select(&printed), first, "{sql} printed as {printed}");
    assert_eq!(select(&printed).to_string(), printed, "printing is stable");
    printed
}

fn qcol(table: &str, column: &str) -> Expr {
    Expr::Column(ColumnRef {
        table: Some(table.into()),
        column: column.into(),
    })
}

fn eq(left: Expr, right: Expr) -> Expr {
    Expr::Binary {
        op: BinaryOp::Eq,
        left: Box::new(left),
        right: Box::new(right),
    }
}

fn table(name: &str, alias: Option<&str>) -> TableRef {
    TableRef {
        name: name.into(),
        alias: alias.map(Into::into),
    }
}

#[test]
fn every_kind_of_join() {
    let s = select(
        "SELECT o.id, c.name FROM orders o \
         JOIN customers AS c ON c.id = o.customer \
         LEFT JOIN notes n ON n.order_id = o.id \
         CROSS JOIN sizes",
    );
    assert_eq!(
        s.items,
        [
            SelectItem::Expr {
                expr: qcol("o", "id"),
                alias: None
            },
            SelectItem::Expr {
                expr: qcol("c", "name"),
                alias: None
            },
        ]
    );
    assert_eq!(
        s.from,
        FromClause {
            table: table("orders", Some("o")),
            joins: vec![
                Join {
                    kind: JoinKind::Inner(eq(qcol("c", "id"), qcol("o", "customer"))),
                    table: table("customers", Some("c")),
                },
                Join {
                    kind: JoinKind::Left(eq(qcol("n", "order_id"), qcol("o", "id"))),
                    table: table("notes", Some("n")),
                },
                Join {
                    kind: JoinKind::Cross,
                    table: table("sizes", None),
                },
            ],
        }
    );
}

#[test]
fn spellings_of_the_same_join() {
    // INNER JOIN and JOIN are one kind; LEFT OUTER JOIN and LEFT JOIN are one kind;
    // keywords in any case; `AS` before an alias is optional.
    let inner = select("SELECT * FROM a JOIN b ON a.x = b.x");
    assert_eq!(select("select * from a inner join b on a.x = b.x"), inner);
    assert_eq!(select("SELECT * FROM a INNER JOIN b ON a.x = b.x"), inner);
    let left = select("SELECT * FROM a LEFT JOIN b ON a.x = b.x");
    assert_eq!(
        select("SELECT * FROM a LEFT OUTER JOIN b ON a.x = b.x"),
        left
    );
    assert_eq!(
        select("SELECT * FROM people AS p"),
        select("SELECT * FROM people p")
    );
    // Names are lower case, as everywhere.
    assert_eq!(
        select("SELECT P.Name FROM People P").items,
        [SelectItem::Expr {
            expr: qcol("p", "name"),
            alias: None
        }]
    );
}

#[test]
fn qualified_names_in_every_clause() {
    let s = select(
        "SELECT c.name, COUNT(o.id) AS n FROM customers c LEFT JOIN orders o \
         ON o.customer = c.id WHERE c.city <> 'oslo' GROUP BY c.name, city \
         HAVING COUNT(o.id) > 1 ORDER BY n DESC, c.name LIMIT 5",
    );
    assert_eq!(
        s.group_by,
        [
            ColumnRef {
                table: Some("c".into()),
                column: "name".into()
            },
            ColumnRef::from("city"),
        ]
    );
    assert_eq!(
        s.order_by,
        [
            OrderBy {
                column: "n".into(),
                descending: true
            },
            OrderBy {
                column: ColumnRef {
                    table: Some("c".into()),
                    column: "name".into()
                },
                descending: false
            },
        ]
    );
    assert_eq!(
        parse_expression("t.a + 1 = u.b").unwrap(),
        eq(
            Expr::Binary {
                op: BinaryOp::Add,
                left: Box::new(qcol("t", "a")),
                right: Box::new(Expr::Literal(rustdb_sql::Literal::Integer(1))),
            },
            qcol("u", "b")
        )
    );
}

#[test]
fn table_star_in_the_select_list() {
    let s = select("SELECT o.*, c.name, c.* FROM orders o JOIN customers c ON c.id = o.c");
    assert_eq!(s.items[0], SelectItem::TableWildcard("o".into()));
    assert_eq!(s.items[2], SelectItem::TableWildcard("c".into()));
    // `*` on its own still has to be the whole list.
    assert!(error("SELECT *, o.* FROM o").contains("'*' must be the whole select list"));
}

#[test]
fn printing_round_trips() {
    for (sql, printed) in [
        (
            "select o.id from orders o inner join customers as c on c.id = o.customer",
            "SELECT o.id FROM orders AS o JOIN customers AS c ON c.id = o.customer",
        ),
        (
            "SELECT * FROM a LEFT OUTER JOIN b ON a.x = b.x AND b.y IS NULL CROSS JOIN c",
            "SELECT * FROM a LEFT JOIN b ON a.x = b.x AND b.y IS NULL CROSS JOIN c",
        ),
        (
            "SELECT a.*, x FROM a GROUP BY a.k ORDER BY a.k DESC",
            "SELECT a.*, x FROM a GROUP BY a.k ORDER BY a.k DESC",
        ),
        (
            "SELECT s.n FROM staff s JOIN staff m ON (m.id = s.boss) OR (m.id IS NULL)",
            "SELECT s.n FROM staff AS s JOIN staff AS m ON m.id = s.boss OR m.id IS NULL",
        ),
    ] {
        assert_eq!(round_trip(sql), printed, "{sql}");
    }
}

#[test]
fn the_dot_token() {
    let kinds: Vec<TokenKind> = tokenize("c.name")
        .unwrap()
        .into_iter()
        .map(|t| t.kind)
        .collect();
    assert_eq!(
        kinds,
        [
            TokenKind::Ident("c".into()),
            TokenKind::Dot,
            TokenKind::Ident("name".into()),
            TokenKind::Eof
        ]
    );
    // Spaces around the dot are allowed, as in standard SQL.
    assert_eq!(
        parse_expression("c . name").unwrap(),
        parse_expression("c.name").unwrap()
    );
    // There is no fractional number type.
    assert!(error("SELECT 1.5 FROM t").contains("1:8: numbers with a fraction are not supported"));
}

#[test]
fn join_errors_with_positions() {
    for (sql, message) in [
        (
            "SELECT * FROM a, b",
            "1:16: tables in FROM cannot be separated by ','; write CROSS JOIN, or JOIN ... ON",
        ),
        (
            "SELECT * FROM a JOIN b",
            "1:23: expected ON, found end of input",
        ),
        (
            "SELECT * FROM a LEFT JOIN b WHERE x",
            "1:29: expected ON, found WHERE",
        ),
        (
            "SELECT * FROM a CROSS JOIN b ON a.x = b.x",
            "1:30: CROSS JOIN takes no ON condition; use JOIN ... ON",
        ),
        (
            "SELECT * FROM a CROSS b",
            "1:23: expected JOIN, found name b",
        ),
        (
            "SELECT * FROM a LEFT b",
            "1:22: expected JOIN, found name b",
        ),
        (
            "SELECT * FROM a INNER b",
            "1:23: expected JOIN, found name b",
        ),
        // Join kinds RustDB lacks are refused by name, never read as an alias
        // followed by an INNER JOIN.
        (
            "SELECT * FROM a RIGHT JOIN b ON x",
            "1:17: RIGHT JOIN is not supported: put the two tables the other way round \
             and use LEFT JOIN",
        ),
        (
            "SELECT * FROM a right outer join b ON x",
            "1:17: RIGHT JOIN is not supported",
        ),
        (
            "SELECT * FROM a FULL JOIN b ON x",
            "1:17: FULL JOIN is not supported yet",
        ),
        (
            "SELECT * FROM a NATURAL JOIN b",
            "1:17: NATURAL JOIN is not supported: use JOIN ... ON with the columns",
        ),
        (
            "SELECT * FROM a JOIN b USING (x)",
            "1:24: USING (...) is not supported yet: use ON a.x = b.x",
        ),
        // The same after an alias, with or without AS (found by the step 5 script).
        (
            "SELECT * FROM a x RIGHT JOIN b ON x",
            "1:19: RIGHT JOIN is not supported",
        ),
        (
            "SELECT * FROM a AS x full outer JOIN b ON x",
            "1:22: FULL JOIN is not supported yet",
        ),
        (
            "SELECT * FROM a JOIN b AS y USING (x)",
            "1:29: USING (...) is not supported yet",
        ),
        (
            "SELECT * FROM a x NATURAL JOIN b",
            "1:19: NATURAL JOIN is not supported",
        ),
        (
            "SELECT * FROM a JOIN ON x",
            "1:22: expected table name, found ON (ON is a reserved word)",
        ),
        (
            "SELECT * FROM a AS JOIN",
            "1:20: expected a table alias after AS, found JOIN (JOIN is a reserved word)",
        ),
        (
            "SELECT * FROM p WHER id = 1",
            "1:17: unexpected name wher after table p (a misspelled keyword?)",
        ),
        (
            "SELECT t. FROM t",
            "1:11: expected column name after '.', found FROM",
        ),
        ("SELECT t.* + 1 FROM t", "1:12: expected FROM, found '+'"),
        (
            "SELECT a FROM t WHERE t.* IS NULL",
            "1:23: table.* is only allowed as an item of the select list",
        ),
        (
            "SELECT a FROM t ORDER BY t.",
            "1:28: expected column name after '.', found end of input",
        ),
        (
            "SELECT left FROM t",
            "1:8: expected an expression, found LEFT",
        ),
        ("SELECT a.b.c FROM t", "1:11: expected FROM, found '.'"),
    ] {
        let got = error(sql);
        assert!(
            got.contains(message),
            "{sql}\n  got:  {got}\n  want: {message}"
        );
    }
}

#[test]
fn at_most_sixteen_tables() {
    let joins = |n: usize| {
        let mut sql = String::from("SELECT * FROM t0");
        for i in 1..n {
            sql.push_str(&format!(" CROSS JOIN t{i}"));
        }
        sql
    };
    assert_eq!(
        select(&joins(MAX_JOIN_TABLES)).from.joins.len(),
        MAX_JOIN_TABLES - 1
    );
    let err = error(&joins(MAX_JOIN_TABLES + 1));
    assert!(
        err.contains("too many tables in FROM (at most 16)"),
        "{err}"
    );
}

#[test]
fn the_six_join_keywords_are_reserved() {
    for word in ["join", "inner", "left", "outer", "cross", "on"] {
        let err = error(&format!("CREATE TABLE {word} (a INTEGER)"));
        assert!(err.contains("is a reserved word"), "{word}: {err}");
    }
    // `right`, `full`, `using` and `natural` are not keywords (yet), so they remain
    // ordinary names.
    for word in ["right", "full", "using", "natural"] {
        assert!(
            parse(&format!("CREATE TABLE {word} (a INTEGER)")).is_ok(),
            "{word}"
        );
        // ... also as aliases, when no JOIN (or bracket, for USING) follows.
        let s = select(&format!("SELECT * FROM t {word} WHERE {word}.a = 1"));
        assert_eq!(s.from.table.alias.as_deref(), Some(word));
    }
}
