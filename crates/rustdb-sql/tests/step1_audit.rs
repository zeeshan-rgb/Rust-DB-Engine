//! Step 1 audit: the SQL front end tested through its public API only.
//!
//! One section per item of the audit brief (precedence, NOT, integer limits,
//! Unicode, strings and names, keywords, malformed SQL, printing, brackets,
//! several statements), then the no-panic and depth-limit tests.

use rustdb_common::Error;
use rustdb_sql::{
    parse, parse_expression, tokenize, BinaryOp, Expr, Literal, Statement, TokenKind, UnaryOp,
    MAX_BRACKET_DEPTH, MAX_EXPRESSION_DEPTH,
};

// ----- helpers -----

fn expr(sql: &str) -> Expr {
    parse_expression(sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

/// The full error text of `parse(sql)`, which must be a syntax error.
fn error(sql: &str) -> String {
    match parse(sql) {
        Ok(s) => panic!("{sql:?} parsed, but should fail: {s:?}"),
        Err(e @ Error::Syntax(_)) => e.to_string(),
        Err(e) => panic!("{sql:?}: not a syntax error: {e}"),
    }
}

fn expr_error(sql: &str) -> String {
    match parse_expression(sql) {
        Ok(e) => panic!("{sql:?} parsed, but should fail: {e:?}"),
        Err(e @ Error::Syntax(_)) => e.to_string(),
        Err(e) => panic!("{sql:?}: not a syntax error: {e}"),
    }
}

fn col(name: &str) -> Expr {
    Expr::Column(name.into())
}

fn int(n: i64) -> Expr {
    Expr::Literal(Literal::Integer(n))
}

fn bin(op: BinaryOp, left: Expr, right: Expr) -> Expr {
    Expr::Binary {
        op,
        left: Box::new(left),
        right: Box::new(right),
    }
}

fn not(e: Expr) -> Expr {
    Expr::Unary {
        op: UnaryOp::Not,
        expr: Box::new(e),
    }
}

fn neg(e: Expr) -> Expr {
    Expr::Unary {
        op: UnaryOp::Neg,
        expr: Box::new(e),
    }
}

/// Prints `e`, parses the text again, and checks the tree did not change.
fn assert_round_trip(e: &Expr) -> String {
    let printed = e.to_string();
    let back = parse_expression(&printed).unwrap_or_else(|err| panic!("{printed}: {err}"));
    assert_eq!(&back, e, "printed as {printed}");
    printed
}

/// Values for the test evaluator below.
#[derive(Debug, Clone, Copy, PartialEq)]
enum V {
    I(i64),
    B(bool),
}

/// A tiny evaluator, for tests only: integers and booleans, no NULL, no columns.
/// It checks that the parser groups operators the way SQL means them, by comparing
/// results with values worked out by hand. (A print-and-parse round trip alone
/// cannot catch a precedence mistake that the printer and parser share.)
fn eval(e: &Expr) -> V {
    match e {
        Expr::Literal(Literal::Integer(n)) => V::I(*n),
        Expr::Literal(Literal::Boolean(b)) => V::B(*b),
        Expr::Unary { op, expr } => match (op, eval(expr)) {
            (UnaryOp::Not, V::B(b)) => V::B(!b),
            (UnaryOp::Neg, V::I(n)) => V::I(-n),
            other => panic!("bad operand {other:?}"),
        },
        Expr::Binary { op, left, right } => {
            let (l, r) = (eval(left), eval(right));
            match (op, l, r) {
                (BinaryOp::Add, V::I(a), V::I(b)) => V::I(a + b),
                (BinaryOp::Sub, V::I(a), V::I(b)) => V::I(a - b),
                (BinaryOp::Mul, V::I(a), V::I(b)) => V::I(a * b),
                (BinaryOp::Div, V::I(a), V::I(b)) => V::I(a / b),
                (BinaryOp::Lt, V::I(a), V::I(b)) => V::B(a < b),
                (BinaryOp::LtEq, V::I(a), V::I(b)) => V::B(a <= b),
                (BinaryOp::Gt, V::I(a), V::I(b)) => V::B(a > b),
                (BinaryOp::GtEq, V::I(a), V::I(b)) => V::B(a >= b),
                (BinaryOp::Eq, a, b) => V::B(a == b),
                (BinaryOp::NotEq, a, b) => V::B(a != b),
                (BinaryOp::And, V::B(a), V::B(b)) => V::B(a && b),
                (BinaryOp::Or, V::B(a), V::B(b)) => V::B(a || b),
                other => panic!("bad operands {other:?}"),
            }
        }
        other => panic!("not supported by the test evaluator: {other:?}"),
    }
}

/// xorshift64: a fixed-seed random source, so failures can be repeated.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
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

// ----- 1. precedence and associativity -----

#[test]
fn arithmetic_groups_as_sql_means() {
    for (sql, want) in [
        ("2 + 3 * 4", 14),
        ("2 * 3 + 4", 10),
        ("7 - 2 * 3", 1),
        ("10 - 4 - 3", 3),
        ("100 / 10 / 5", 2),
        ("8 / 2 * 3", 12),
        ("2 * 3 * 4 - 5 - 6", 13),
        ("2 * (3 + 4)", 14),
        ("(10 - 4) - 3", 3),
        ("10 - (4 - 3)", 9),
        ("-2 * -3", 6),
        ("- 2 - 3", -5),
        ("1 - -1", 2),
        ("-2 * 3 + 1", -5),
        ("-(2 - 3)", 1),
        ("- -4", 4),
        ("2 - 3 - -4", 3),
    ] {
        assert_eq!(eval(&expr(sql)), V::I(want), "{sql}");
    }
}

#[test]
fn logic_and_comparisons_group_as_sql_means() {
    for (sql, want) in [
        // AND before OR: with OR first, these would give the opposite answer.
        ("TRUE OR FALSE AND FALSE", true),
        ("FALSE AND FALSE OR TRUE", true),
        ("FALSE AND TRUE OR TRUE AND TRUE", true),
        // Comparisons before AND / OR, arithmetic before comparisons.
        ("1 + 1 = 2 AND 2 * 2 = 4", true),
        ("1 < 2 OR 2 < 1 AND FALSE", true),
        ("3 > 2 + 2", false),
        ("2 * 3 >= 6", true),
        ("1 <> 2 - 1", false),
        ("TRUE = (1 < 2)", true),
    ] {
        assert_eq!(eval(&expr(sql)), V::B(want), "{sql}");
    }
}

#[test]
fn same_strength_operators_lean_left() {
    let (a, b, c) = (col("a"), col("b"), col("c"));
    for (sql, op1, op2) in [
        ("a + b - c", BinaryOp::Add, BinaryOp::Sub),
        ("a - b + c", BinaryOp::Sub, BinaryOp::Add),
        ("a * b / c", BinaryOp::Mul, BinaryOp::Div),
        ("a / b * c", BinaryOp::Div, BinaryOp::Mul),
        ("a AND b AND c", BinaryOp::And, BinaryOp::And),
        ("a OR b OR c", BinaryOp::Or, BinaryOp::Or),
    ] {
        assert_eq!(
            expr(sql),
            bin(op2, bin(op1, a.clone(), b.clone()), c.clone()),
            "{sql}"
        );
    }
}

#[test]
fn every_comparison_operator_and_no_chaining() {
    for (text, op) in [
        ("=", BinaryOp::Eq),
        ("<>", BinaryOp::NotEq),
        ("!=", BinaryOp::NotEq),
        ("<", BinaryOp::Lt),
        ("<=", BinaryOp::LtEq),
        (">", BinaryOp::Gt),
        (">=", BinaryOp::GtEq),
    ] {
        assert_eq!(expr(&format!("a {text} b")), bin(op, col("a"), col("b")));
        let chained = expr_error(&format!("a {text} b {text} c"));
        assert!(chained.contains("cannot be chained"), "{chained}");
    }
    assert!(expr_error("a = b IS NULL").contains("1:7: comparisons cannot be chained"));
    assert!(expr_error("a IS NULL IS NULL").contains("1:11: comparisons cannot be chained"));
    assert!(parse_expression("(a = b) = c").is_ok());
    assert!(parse_expression("a = (b = c)").is_ok());
}

// ----- 2. NOT with comparisons, AND and OR -----

#[test]
fn not_binds_between_comparison_and_and() {
    let (a, b) = (col("a"), col("b"));
    // NOT covers a whole comparison...
    assert_eq!(
        expr("NOT a = b"),
        not(bin(BinaryOp::Eq, a.clone(), b.clone()))
    );
    assert_eq!(
        expr("NOT a IS NULL"),
        not(Expr::IsNull {
            expr: Box::new(a.clone()),
            negated: false
        })
    );
    assert_eq!(
        expr("NOT a + 1 < b"),
        not(bin(
            BinaryOp::Lt,
            bin(BinaryOp::Add, a.clone(), int(1)),
            b.clone()
        ))
    );
    // ...but stops at AND and OR.
    assert_eq!(
        expr("NOT a AND b"),
        bin(BinaryOp::And, not(a.clone()), b.clone())
    );
    assert_eq!(
        expr("NOT a OR b"),
        bin(BinaryOp::Or, not(a.clone()), b.clone())
    );
    assert_eq!(
        expr("a AND NOT b"),
        bin(BinaryOp::And, a.clone(), not(b.clone()))
    );
    assert_eq!(
        expr("a OR NOT b"),
        bin(BinaryOp::Or, a.clone(), not(b.clone()))
    );
    assert_eq!(
        expr("NOT (a AND b)"),
        not(bin(BinaryOp::And, a.clone(), b.clone()))
    );
    assert_eq!(expr("NOT NOT a"), not(not(a.clone())));

    for (sql, want) in [
        ("NOT FALSE AND FALSE", false), // (NOT FALSE) AND FALSE
        ("NOT TRUE OR TRUE", true),     // (NOT TRUE) OR TRUE
        ("NOT 1 = 2", true),            // NOT (1 = 2)
        ("NOT 1 + 1 = 2", false),       // NOT ((1 + 1) = 2)
        ("TRUE AND NOT FALSE OR FALSE", true),
        ("NOT TRUE AND FALSE OR TRUE", true),
        ("NOT (TRUE AND FALSE)", true),
        ("NOT NOT TRUE", true),
        ("NOT 3 > 2 AND 1 = 1", false),
    ] {
        assert_eq!(eval(&expr(sql)), V::B(want), "{sql}");
    }
}

#[test]
fn not_as_an_operand_needs_brackets() {
    // NOT is weaker than `=`, `+` and minus, so `a = NOT b` is not valid SQL here.
    // The message says what to write instead.
    assert!(expr_error("a = NOT b").contains("1:5: NOT here needs brackets, as in a = (NOT b)"));
    assert!(expr_error("1 + NOT b").contains("1:5: NOT here needs brackets"));
    assert!(expr_error("-NOT b").contains("1:2: NOT here needs brackets"));
    assert_eq!(
        expr("a = (NOT b)"),
        bin(BinaryOp::Eq, col("a"), not(col("b")))
    );
    assert!(expr_error("NOT").contains("1:4: expected an expression, found end of input"));
    assert!(expr_error("a NOT b").contains("1:3: expected end of input, found NOT"));
}

// ----- 3. signed 64-bit integer limits -----

#[test]
fn integer_limits() {
    assert_eq!(expr("9223372036854775807"), int(i64::MAX));
    assert_eq!(expr("-9223372036854775808"), int(i64::MIN));
    assert_eq!(
        expr("- 9223372036854775808"),
        int(i64::MIN),
        "space after the sign"
    );
    assert_eq!(expr("-9223372036854775807"), int(i64::MIN + 1));
    assert_eq!(expr("0"), int(0));
    assert_eq!(expr("-0"), int(0));
    assert_eq!(expr("007"), int(7));

    assert!(expr_error("9223372036854775808").contains("1:1: integer is too large"));
    assert!(expr_error("-9223372036854775809").contains("1:1: integer is too small"));
    assert!(expr_error("18446744073709551615").contains("integer is too large"));
    assert!(expr_error("-18446744073709551615").contains("integer is too small"));
    // Past u64 the lexer itself refuses.
    assert!(expr_error("18446744073709551616").contains("1:1: integer is too large"));
    assert!(expr_error("99999999999999999999999999").contains("integer is too large"));
    // Brackets make it minus applied to a positive number, which must fit first.
    assert!(expr_error("-(9223372036854775808)").contains("1:3: integer is too large"));
    assert_eq!(expr("-(9223372036854775807)"), neg(int(i64::MAX)));
    // In context, and printed back unchanged.
    for n in [i64::MIN, i64::MIN + 1, -1, 0, 1, i64::MAX - 1, i64::MAX] {
        let e = bin(BinaryOp::Add, col("a"), int(n));
        assert_round_trip(&e);
        assert_round_trip(&neg(int(n)));
        assert_round_trip(&bin(BinaryOp::Sub, int(n), int(n)));
    }
    // LIMIT takes 0 up to u64::MAX.
    for limit in ["0", "18446744073709551615"] {
        assert!(parse(&format!("SELECT a FROM t LIMIT {limit}")).is_ok());
    }
    assert!(error("SELECT a FROM t LIMIT 18446744073709551616").contains("integer is too large"));
}

// ----- 4. Unicode positions and UTF-8 safety -----

fn positions(sql: &str) -> Vec<String> {
    tokenize(sql)
        .unwrap()
        .iter()
        .map(|t| t.pos.to_string())
        .collect()
}

#[test]
fn positions_count_characters_not_bytes() {
    // 'é' is 2 bytes, '😀' is 4, '中' is 3: each is one column.
    assert_eq!(positions("'é' x"), ["1:1", "1:5", "1:6"]);
    assert_eq!(positions("'😀😀' x"), ["1:1", "1:6", "1:7"]);
    assert_eq!(positions("'中文' = x"), ["1:1", "1:6", "1:8", "1:9"]);
    // New lines: \n and \r\n. A tab is one column.
    assert_eq!(positions("a\nb\r\n\tc"), ["1:1", "2:1", "3:2", "3:3"]);
    // A string over several lines: the next token's line is right.
    assert_eq!(positions("'one\ntwo\nthree' x"), ["1:1", "3:8", "3:9"]);
    // Errors after multi-byte text point at the right column.
    assert!(expr_error("'é😀' @").contains("1:6: unexpected character '@'"));
    // '😀' is not a letter, so it is simply an unexpected character.
    assert!(error("SELECT 'ü'\nFROM\n  😀").contains("3:3: unexpected character '😀'"));
}

#[test]
fn text_survives_unchanged() {
    for text in [
        "é",
        "😀 ok",
        "中文",
        "a\tb\nc",
        "it's",
        "''",
        "-- not a comment",
        "\u{0}",
    ] {
        let e = Expr::Literal(Literal::Text(text.into()));
        let printed = assert_round_trip(&e);
        assert!(
            printed.starts_with('\'') && printed.ends_with('\''),
            "{printed}"
        );
    }
}

#[test]
fn non_ascii_letters_in_names_are_refused_clearly() {
    assert!(expr_error("naïve").contains("1:3: 'ï' is not allowed in a name"));
    assert!(expr_error("été").contains("1:1: 'é' is not allowed in a name"));
    assert!(expr_error("a + 中").contains("1:5: '中' is not allowed in a name"));
    // Non-letters are just unexpected; control characters are shown escaped.
    assert!(expr_error("a ✓").contains("1:3: unexpected character '✓'"));
    assert!(expr_error("a \u{7}").contains("unexpected character '\\u{7}'"));
    // Non-ASCII spaces are spaces.
    assert_eq!(
        expr("a\u{a0}+\u{3000}b"),
        bin(BinaryOp::Add, col("a"), col("b"))
    );
}

// ----- 5. unterminated strings and invalid names -----

#[test]
fn unterminated_strings_point_at_the_opening_quote() {
    for (sql, at) in [
        ("'abc", "1:1"),
        ("SELECT 'abc", "1:8"),
        ("'it''s", "1:1"),
        ("'''", "1:1"),
        ("'a' 'b", "1:5"),
        ("SELECT\n  'line one\nline two", "2:3"),
        ("'", "1:1"),
    ] {
        let e = expr_error(sql);
        assert!(
            e.contains(&format!("{at}: string is not closed")),
            "{sql:?}: {e}"
        );
    }
    // Two strings in a row are not one string.
    assert!(error("SELECT 'a' 'b' FROM t").contains("1:12: expected FROM, found string 'b'"));
}

#[test]
fn invalid_names() {
    assert!(expr_error("1abc").contains("1:1: a number cannot be followed by letters"));
    assert!(expr_error("1_000").contains("a number cannot be followed by letters"));
    assert!(expr_error("a$b").contains("1:2: unexpected character '$'"));
    // `a.b` is a qualified column since Phase 4b part 2; a dot without names is not.
    assert!(expr_error(".b").contains("1:1: expected an expression, found '.'"));
    assert!(expr_error("a.").contains("1:3: expected column name after '.'"));
    assert!(expr_error("\"a\"").contains("1:1: quoted names"));
    assert!(expr_error("`a`").contains("unexpected character '`'"));
    let long = "n".repeat(64);
    assert!(expr_error(&long).contains("1:1: name is 64 bytes; names can be at most 63"));
    assert_eq!(expr(&"n".repeat(63)), col(&"n".repeat(63)));
    // Valid: underscores, digits after the first character, any case.
    assert_eq!(expr("_"), col("_"));
    assert_eq!(expr("_a1_B2"), col("_a1_b2"));
    assert_eq!(
        expr("a-b"),
        bin(BinaryOp::Sub, col("a"), col("b")),
        "minus, not part of a name"
    );
}

// ----- 6. reserved words -----

const KEYWORDS: [&str; 28] = [
    "AND", "AS", "ASC", "BY", "CREATE", "DATABASE", "DELETE", "DESC", "DROP", "FALSE", "FROM",
    "INSERT", "INTO", "IS", "KEY", "LIMIT", "NOT", "NULL", "OR", "ORDER", "PRIMARY", "SELECT",
    "SET", "TABLE", "TRUE", "UPDATE", "VALUES", "WHERE",
];

#[test]
fn every_keyword_is_reserved_in_every_case() {
    for k in KEYWORDS {
        for spelling in [k.to_string(), k.to_lowercase(), capitalise(k)] {
            let tokens = tokenize(&spelling).unwrap();
            assert!(
                matches!(tokens[0].kind, TokenKind::Keyword(_)),
                "{spelling}"
            );
            assert_eq!(tokens[0].kind.to_string(), k);
            let reserved = format!("{k} is a reserved word");
            for sql in [
                format!("CREATE TABLE {spelling} (a INTEGER)"),
                format!("CREATE TABLE t ({spelling} INTEGER)"),
                format!("SELECT a AS {spelling} FROM t"),
                format!("DROP TABLE {spelling}"),
                format!("INSERT INTO t ({spelling}) VALUES (1)"),
                format!("UPDATE t SET {spelling} = 1"),
            ] {
                let e = error(&sql);
                assert!(e.contains(&reserved), "{sql}: {e}");
            }
        }
    }
}

fn capitalise(k: &str) -> String {
    let lower = k.to_lowercase();
    format!("{}{}", &k[..1], &lower[1..])
}

#[test]
fn words_that_are_not_reserved_can_be_names() {
    for name in [
        "integer", "text", "boolean", "index", "right", "count", "user", "key1", "selected",
    ] {
        let sql = format!("CREATE TABLE {name} ({name} INTEGER)");
        assert!(parse(&sql).is_ok(), "{sql}");
        assert!(parse(&format!(
            "SELECT {name} AS {name} FROM {name} ORDER BY {name}"
        ))
        .is_ok());
    }
    // Type names in any case are still type names in a column definition.
    assert!(parse("CREATE TABLE t (a iNtEgEr, b TEXT, c Boolean)").is_ok());
}

// ----- 7. malformed SQL: message and position -----

#[test]
fn malformed_statements_report_where_and_what() {
    for (sql, want) in [
        ("SELECT", "1:7: expected an expression, found end of input"),
        ("SELECT a", "1:9: expected FROM, found end of input"),
        (
            "SELECT a FROM",
            "1:14: expected table name, found end of input",
        ),
        (
            "SELECT a FROM t WHERE",
            "1:22: expected an expression, found end of input",
        ),
        (
            "SELECT a FROM t ORDER BY",
            "1:25: expected column name, found end of input",
        ),
        (
            "SELECT a FROM t LIMIT",
            "1:22: expected a whole number after LIMIT, found end of input",
        ),
        (
            "SELECT a FROM t LIMIT 'x'",
            "1:23: expected a whole number after LIMIT, found string 'x'",
        ),
        (
            "SELECT a, FROM t",
            "1:11: expected an expression, found FROM",
        ),
        (
            "SELECT a FROM t WHERE a = ",
            "1:27: expected an expression, found end of input",
        ),
        ("SELECT (a FROM t", "1:11: expected ')', found FROM"),
        ("SELECT a) FROM t", "1:9: expected FROM, found ')'"),
        (
            "SELECT a FROM t t2 t3",
            "1:17: unexpected name t2 after table t (a misspelled keyword?)",
        ),
        (
            "INSERT INTO t VALUES (1,)",
            "1:25: expected an expression, found ')'",
        ),
        (
            "INSERT INTO t VALUES (1",
            "1:24: expected ',' or ')', found end of input",
        ),
        (
            "INSERT INTO t VALUES",
            "1:21: expected '(', found end of input",
        ),
        (
            "INSERT INTO t (a,) VALUES (1)",
            "1:18: expected column name, found ')'",
        ),
        (
            "INSERT INTO t () VALUES (1)",
            "1:16: expected column name, found ')'",
        ),
        (
            "UPDATE t SET",
            "1:13: expected column name, found end of input",
        ),
        ("UPDATE t SET a", "1:15: expected '=', found end of input"),
        (
            "UPDATE t SET a = 1,",
            "1:20: expected column name, found end of input",
        ),
        (
            "DELETE FROM",
            "1:12: expected table name, found end of input",
        ),
        (
            "DELETE FROM t WHERE",
            "1:20: expected an expression, found end of input",
        ),
        ("CREATE TABLE t", "1:15: expected '(', found end of input"),
        (
            "CREATE TABLE t (a)",
            "1:18: expected a type (INTEGER, REAL, TEXT, BOOLEAN, JSON or VECTOR(n)), found ')'",
        ),
        (
            "CREATE TABLE t (a INTEGER,)",
            "1:27: expected column name, found ')'",
        ),
        (
            "CREATE TABLE t (a INTEGER PRIMARY)",
            "1:34: expected KEY, found ')'",
        ),
        (
            "CREATE TABLE t (a INTEGER NULL)",
            "1:27: expected ',' or ')', found NULL",
        ),
        (
            "CREATE DATABASE",
            "1:16: expected database name, found end of input",
        ),
        (
            "CREATE",
            "1:7: expected TABLE, INDEX, UNIQUE INDEX, FULLTEXT INDEX, VIEW, TRIGGER, FUNCTION, USER or DATABASE, found end of input",
        ),
        (
            "DROP",
            "1:5: expected TABLE, INDEX, VIEW, TRIGGER, FUNCTION or USER, found end of input",
        ),
        (
            "DROP TABLE",
            "1:11: expected table name, found end of input",
        ),
        ("FROM t", "1:1: expected a statement"),
        ("42", "1:1: expected a statement"),
        (")", "1:1: expected a statement"),
        (
            "SELECT * FROM t WHERE a = 1 b = 2",
            "1:29: expected ';' or end of input, found name b",
        ),
        (
            "SELECT\n  a\nFROM\n  WHERE",
            "4:3: expected table name, found WHERE",
        ),
    ] {
        let e = error(sql);
        assert!(e.contains(want), "{sql:?}\n  got:  {e}\n  want: {want}");
        assert!(e.starts_with("syntax error at "), "{e}");
    }
}

// ----- 8. printing and parsing back -----

#[test]
fn statements_print_as_canonical_sql_and_parse_back() {
    for (sql, printed) in [
        ("create database Shop", "CREATE DATABASE shop"),
        (
            "create table T (Id integer primary key not null, n Text)",
            "CREATE TABLE t (id INTEGER NOT NULL PRIMARY KEY, n TEXT)",
        ),
        ("drop table T", "DROP TABLE t"),
        (
            "insert into t values (1, 'a''b', null, true, false)",
            "INSERT INTO t VALUES (1, 'a''b', NULL, TRUE, FALSE)",
        ),
        (
            "insert into t (a, b) values (1, 2), (3, 4)",
            "INSERT INTO t (a, b) VALUES (1, 2), (3, 4)",
        ),
        ("select * from t", "SELECT * FROM t"),
        (
            "select a, a + 1 as b from t where a > 0 order by a asc, b desc limit 5",
            "SELECT a, a + 1 AS b FROM t WHERE a > 0 ORDER BY a, b DESC LIMIT 5",
        ),
        (
            "update t set a = a * 2, b = null where not a is null",
            "UPDATE t SET a = a * 2, b = NULL WHERE NOT a IS NULL",
        ),
        ("delete from t", "DELETE FROM t"),
        (
            "delete from t where a <> 1 or b != 2",
            "DELETE FROM t WHERE a <> 1 OR b <> 2",
        ),
    ] {
        let first = parse(sql).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].to_string(), printed, "{sql}");
        assert_eq!(parse(printed).unwrap(), first, "{printed}");
    }
}

/// A random expression of at most `depth` levels.
/// A column, qualified (`t.a`) half of the time.
fn random_column(rng: &mut Rng) -> rustdb_sql::ColumnRef {
    rustdb_sql::ColumnRef {
        table: (rng.below(2) == 0).then(|| ["t", "p", "x_1"][rng.below(3)].to_string()),
        column: ["a", "b", "c"][rng.below(3)].into(),
    }
}

/// A table in FROM, with an alias a third of the time.
fn random_table(rng: &mut Rng, name: &str) -> rustdb_sql::TableRef {
    rustdb_sql::TableRef {
        name: name.into(),
        alias: (rng.below(3) == 0).then(|| ["p", "q"][rng.below(2)].to_string()),
    }
}

fn random_type(rng: &mut Rng) -> rustdb_sql::TypeName {
    use rustdb_sql::TypeName::*;
    [Integer, Text, Boolean, Real, Json, Vector(1), Vector(768)][rng.below(7)]
}

fn random_expr(rng: &mut Rng, depth: u32) -> Expr {
    let pick = rng.below(if depth <= 1 { 6 } else { 17 });
    match pick {
        // Phase 13: numbers with a fraction, and CAST.
        5 => {
            let r = [0.0, 1.5, -1.5, 5e-324, 1e300, -2.0, 1e16, 0.1][rng.below(8)];
            Expr::Literal(Literal::Real(rustdb_sql::Real::new(r).unwrap()))
        }
        14 => Expr::Cast {
            expr: Box::new(random_expr(rng, depth - 1)),
            to: random_type(rng),
        },
        0 => int(match rng.below(6) {
            0 => i64::MIN,
            1 => i64::MAX,
            2 => 0,
            _ => rng.below(2001) as i64 - 1000,
        }),
        1 => Expr::Literal(Literal::Text(
            ["", "x", "it's", "é😀", "--"][rng.below(5)].into(),
        )),
        2 => Expr::Literal(
            [
                Literal::Boolean(true),
                Literal::Boolean(false),
                Literal::Null,
            ][rng.below(3)]
            .clone(),
        ),
        3 => col(["a", "b", "c"][rng.below(3)]),
        4 => Expr::Column(random_column(rng)),
        15 => {
            let inner = random_expr(rng, depth - 1);
            if rng.below(2) == 0 {
                not(inner)
            } else {
                neg(inner)
            }
        }
        6 => Expr::IsNull {
            expr: Box::new(random_expr(rng, depth - 1)),
            negated: rng.below(2) == 0,
        },
        // Phase 4b: function calls (any name parses; the binder decides).
        7 => Expr::Call {
            name: ["count", "sum", "max", "f"][rng.below(4)].into(),
            args: if rng.below(4) == 0 {
                rustdb_sql::CallArgs::Star
            } else {
                rustdb_sql::CallArgs::List(
                    (0..rng.below(3))
                        .map(|_| random_expr(rng, depth - 1))
                        .collect(),
                )
            },
        },
        // Phase 4b part 3: subqueries, EXISTS and IN; a subquery's own expressions
        // are shallower, so the nesting ends.
        11 => Expr::Subquery(Box::new(random_select(rng, depth - 1))),
        12 => Expr::Exists(Box::new(random_select(rng, depth - 1))),
        13 => Expr::In {
            expr: Box::new(random_expr(rng, depth - 1)),
            set: if rng.below(2) == 0 {
                rustdb_sql::InSet::Subquery(Box::new(random_select(rng, depth - 1)))
            } else {
                rustdb_sql::InSet::List(
                    (0..1 + rng.below(3))
                        .map(|_| random_expr(rng, depth - 1))
                        .collect(),
                )
            },
            negated: rng.below(2) == 0,
        },
        _ => {
            const OPS: [BinaryOp; 12] = [
                BinaryOp::Or,
                BinaryOp::And,
                BinaryOp::Eq,
                BinaryOp::NotEq,
                BinaryOp::Lt,
                BinaryOp::LtEq,
                BinaryOp::Gt,
                BinaryOp::GtEq,
                BinaryOp::Add,
                BinaryOp::Sub,
                BinaryOp::Mul,
                BinaryOp::Div,
            ];
            bin(
                OPS[rng.below(12)],
                random_expr(rng, depth - 1),
                random_expr(rng, depth - 1),
            )
        }
    }
}

const NAMES: [&str; 5] = ["t", "a", "b", "integer", "x_1"];

/// A random expression of 1 to `max_depth` levels.
fn some_expr(rng: &mut Rng, max_depth: u32) -> Expr {
    let depth = 1 + rng.below(max_depth as usize) as u32;
    random_expr(rng, depth)
}

fn maybe_expr(rng: &mut Rng, max_depth: u32) -> Option<Expr> {
    if rng.below(2) == 0 {
        Some(some_expr(rng, max_depth))
    } else {
        None
    }
}

/// A random SELECT whose expressions have at most `max_depth` levels.
fn random_select(rng: &mut Rng, max_depth: u32) -> rustdb_sql::Select {
    let table = NAMES[rng.below(NAMES.len())];
    rustdb_sql::Select {
        items: if rng.below(4) == 0 {
            vec![rustdb_sql::SelectItem::Wildcard]
        } else {
            (0..1 + rng.below(3))
                .map(|i| match rng.below(5) {
                    0 => rustdb_sql::SelectItem::TableWildcard(NAMES[i].into()),
                    _ => rustdb_sql::SelectItem::Expr {
                        expr: some_expr(rng, max_depth),
                        alias: if rng.below(2) == 0 {
                            None
                        } else {
                            Some(format!("c{i}"))
                        },
                    },
                })
                .collect()
        },
        from: rustdb_sql::FromClause {
            table: random_table(rng, table),
            joins: (0..rng.below(4))
                .map(|_| {
                    let name = NAMES[rng.below(NAMES.len())];
                    let joined = random_table(rng, name);
                    let kind = match rng.below(3) {
                        0 => rustdb_sql::JoinKind::Inner(some_expr(rng, max_depth)),
                        1 => rustdb_sql::JoinKind::Left(some_expr(rng, max_depth)),
                        _ => rustdb_sql::JoinKind::Cross,
                    };
                    rustdb_sql::Join {
                        kind,
                        table: joined,
                    }
                })
                .collect(),
        },
        filter: maybe_expr(rng, max_depth),
        group_by: (0..rng.below(3)).map(|_| random_column(rng)).collect(),
        having: maybe_expr(rng, max_depth),
        order_by: (0..rng.below(3))
            .map(|_| rustdb_sql::OrderBy {
                column: random_column(rng),
                descending: rng.below(2) == 0,
            })
            .collect(),
        limit: if rng.below(2) == 0 {
            None
        } else {
            Some(rng.next())
        },
    }
}

/// Random whole statements: printing then parsing gives the same statement, and
/// printing again gives the same text.
#[test]
fn random_statements_round_trip() {
    let mut rng = Rng(0x0dd_ba11_cafe_f00d);
    for _ in 0..2000 {
        let table = NAMES[rng.below(NAMES.len())].to_string();
        let statement = match rng.below(4) {
            0 => Statement::Insert {
                table,
                columns: if rng.below(2) == 0 {
                    None
                } else {
                    Some(vec!["a".into(), "b".into()])
                },
                // Phase 4b part 3: INSERT ... SELECT a quarter of the time.
                source: if rng.below(4) == 0 {
                    rustdb_sql::InsertSource::Select(Box::new(random_select(&mut rng, 4)))
                } else {
                    rustdb_sql::InsertSource::Values(
                        (0..1 + rng.below(3))
                            .map(|_| vec![some_expr(&mut rng, 5), some_expr(&mut rng, 5)])
                            .collect(),
                    )
                },
            },
            1 => Statement::Select(random_select(&mut rng, 5)),
            2 => Statement::Update {
                table,
                assignments: (0..1 + rng.below(3))
                    .map(|i| (NAMES[i].into(), some_expr(&mut rng, 5)))
                    .collect(),
                filter: maybe_expr(&mut rng, 5),
            },
            _ => Statement::Delete {
                table,
                filter: maybe_expr(&mut rng, 5),
            },
        };
        // Phase 13: a statement in a trigger, a SELECT in a view, an expression in a
        // function.
        let statement = match (rng.below(3), statement) {
            (0, statement @ Statement::Select(_)) => statement,
            (_, Statement::Select(select)) => Statement::CreateView {
                name: "v".into(),
                select: Box::new(select),
            },
            (0, statement) => Statement::CreateTrigger(rustdb_sql::Trigger {
                name: "g".into(),
                event: [
                    rustdb_sql::TriggerEvent::Insert,
                    rustdb_sql::TriggerEvent::Update,
                    rustdb_sql::TriggerEvent::Delete,
                ][rng.below(3)],
                table: "t".into(),
                when: maybe_expr(&mut rng, 4),
                action: match rng.below(4) {
                    0 => rustdb_sql::TriggerAction::Raise("it's; wrong".into()),
                    _ => rustdb_sql::TriggerAction::Statement(Box::new(statement)),
                },
            }),
            (1, _) => Statement::CreateFunction(rustdb_sql::Function {
                name: "f".into(),
                parameters: (0..rng.below(3))
                    .map(|i| (NAMES[i].into(), random_type(&mut rng)))
                    .collect(),
                returns: random_type(&mut rng),
                body: some_expr(&mut rng, 5),
            }),
            (_, statement) => statement,
        };
        let printed = statement.to_string();
        let back = parse(&printed).unwrap_or_else(|err| panic!("{printed}: {err}"));
        assert_eq!(back, vec![statement], "{printed}");
        assert_eq!(back[0].to_string(), printed, "printing is stable");
    }
}

// ----- 9. nested expressions and brackets -----

#[test]
fn needed_brackets_are_kept_and_others_dropped() {
    for (sql, printed) in [
        ("(a + b) * c", "(a + b) * c"),
        ("a * (b + c)", "a * (b + c)"),
        ("a - (b - c)", "a - (b - c)"),
        ("(a - b) - c", "a - b - c"),
        ("a / (b / c)", "a / (b / c)"),
        ("(a / b) / c", "a / b / c"),
        ("a + (b + c)", "a + (b + c)"),
        ("(a = b) = c", "(a = b) = c"),
        ("a = (b = c)", "a = (b = c)"),
        ("(a IS NULL) IS NULL", "(a IS NULL) IS NULL"),
        ("(a = b) IS NOT NULL", "(a = b) IS NOT NULL"),
        ("(a + 1) IS NULL", "a + 1 IS NULL"),
        ("NOT (a AND b)", "NOT (a AND b)"),
        ("(NOT a) AND b", "NOT a AND b"),
        ("NOT (NOT a)", "NOT NOT a"),
        ("a = (NOT b)", "a = (NOT b)"),
        ("(a OR b) AND (c OR d)", "(a OR b) AND (c OR d)"),
        ("a OR (b AND c)", "a OR b AND c"),
        ("(a OR b) OR c", "a OR b OR c"),
        ("a OR (b OR c)", "a OR (b OR c)"),
        ("-(a + b)", "-(a + b)"),
        ("(-a) * b", "-a * b"),
        ("-(a * b)", "-(a * b)"),
        ("-(-a)", "- -a"),
        ("-(5)", "-(5)"),
        ("-(-5)", "- -5"),
        ("-('x')", "-'x'"),
        ("-(a IS NULL)", "-(a IS NULL)"),
        ("((((1))))", "1"),
        ("(((a + b))) * ((c))", "(a + b) * c"),
        (
            "((a = 1) AND ((b = 2) OR (c = 3)))",
            "a = 1 AND (b = 2 OR c = 3)",
        ),
    ] {
        let e = expr(sql);
        assert_eq!(e.to_string(), printed, "{sql}");
        assert_round_trip(&e);
    }
}

#[test]
fn bracket_errors() {
    assert!(expr_error("(a").contains("1:3: expected ')', found end of input"));
    assert!(expr_error("a)").contains("1:2: expected end of input, found ')'"));
    assert!(expr_error("()").contains("1:2: expected an expression, found ')'"));
    assert!(expr_error("((a)").contains("1:5: expected ')'"));
    assert!(expr_error("(a))").contains("1:4: expected end of input"));
}

// ----- 10. several statements, semicolons, empty statements -----

#[test]
fn statement_separators() {
    let drop = |t: &str| Statement::DropTable { name: t.into() };
    assert_eq!(parse("").unwrap(), vec![]);
    assert_eq!(parse("   \n\t ").unwrap(), vec![]);
    assert_eq!(parse(";").unwrap(), vec![]);
    assert_eq!(parse(";;;").unwrap(), vec![]);
    assert_eq!(parse("-- only a comment").unwrap(), vec![]);
    assert_eq!(parse("DROP TABLE a").unwrap(), vec![drop("a")]);
    assert_eq!(parse("DROP TABLE a;").unwrap(), vec![drop("a")]);
    assert_eq!(parse(";DROP TABLE a;;").unwrap(), vec![drop("a")]);
    assert_eq!(
        parse("DROP TABLE a;DROP TABLE b").unwrap(),
        vec![drop("a"), drop("b")]
    );
    assert_eq!(
        parse("DROP TABLE a; ; -- note\n DROP TABLE b;\n\nDROP TABLE c -- last").unwrap(),
        vec![drop("a"), drop("b"), drop("c")]
    );
    assert!(error("DROP TABLE a DROP TABLE b")
        .contains("1:14: expected ';' or end of input, found DROP"));
    assert!(error("DROP TABLE a;\nDROP TABLE b;\nDROP TABL c")
        .contains("3:6: expected TABLE, INDEX, VIEW, TRIGGER, FUNCTION or USER, found name tabl"));
    assert!(error("DROP TABLE a; hello").contains("1:15: expected a statement"));
    // An error in a later statement means no statements at all are returned.
    assert!(parse("DROP TABLE a; DROP").is_err());
}

// ----- no panics on any input -----

/// Random sequences of SQL pieces, valid or not. Nothing may panic, and anything
/// that does parse must print and parse back to the same statements.
#[test]
fn random_token_soup_never_panics() {
    const PIECES: [&str; 48] = [
        "SELECT",
        "FROM",
        "WHERE",
        "INSERT",
        "INTO",
        "VALUES",
        "UPDATE",
        "SET",
        "DELETE",
        "CREATE",
        "TABLE",
        "DATABASE",
        "DROP",
        "ORDER",
        "BY",
        "LIMIT",
        "AS",
        "AND",
        "OR",
        "NOT",
        "IS",
        "NULL",
        "TRUE",
        "PRIMARY",
        "KEY",
        "INTEGER",
        "t",
        "a",
        "b",
        "0",
        "1",
        "9223372036854775808",
        "'s'",
        "'",
        "(",
        ")",
        ",",
        ";",
        "*",
        "=",
        "<>",
        "<",
        "+",
        "-",
        "/",
        "--",
        "é",
        "\n",
    ];
    let mut rng = Rng(0xfeed_face_dead_beef);
    let mut parsed = 0;
    for _ in 0..30_000 {
        let n = rng.below(16);
        let sql: Vec<&str> = (0..n).map(|_| PIECES[rng.below(PIECES.len())]).collect();
        let sql = sql.join(if rng.below(4) == 0 { "" } else { " " });
        if let Ok(statements) = parse(&sql) {
            parsed += 1;
            let printed: Vec<String> = statements.iter().map(|s| s.to_string()).collect();
            let back = parse(&printed.join(";\n"))
                .unwrap_or_else(|e| panic!("{sql:?} -> {printed:?}: {e}"));
            assert_eq!(back, statements, "{sql:?}");
        }
        if let Ok(e) = parse_expression(&sql) {
            assert_round_trip(&e);
        }
    }
    assert!(parsed > 0, "the soup should sometimes be valid");
}

/// Random characters, including control characters, quotes and non-ASCII.
#[test]
fn random_characters_never_panic() {
    let alphabet: Vec<char> = "aZ_09 \t\n\r'\"()+-*/<>=!;,.$@`\\é😀中\u{0}\u{7}\u{a0}\u{feff}"
        .chars()
        .collect();
    let mut rng = Rng(0x1234_5678_9abc_def1);
    for _ in 0..30_000 {
        let n = rng.below(24);
        let sql: String = (0..n)
            .map(|_| alphabet[rng.below(alphabet.len())])
            .collect();
        let _ = parse(&sql);
        let _ = parse_expression(&sql);
    }
}

/// Every prefix of valid SQL (cut anywhere, even inside a word or a string) is
/// refused or accepted cleanly.
#[test]
fn every_prefix_of_valid_sql_is_handled() {
    let corpus = "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, ok BOOLEAN);\n\
        INSERT INTO users (id, name) VALUES (1, 'Zoë ''Z'' 😀'), (-9223372036854775808, 'b');\n\
        SELECT id, name AS n, id * -2 FROM users WHERE NOT (id > 1 OR name IS NULL) ORDER BY n DESC LIMIT 10;\n\
        UPDATE users SET ok = TRUE WHERE id <> 2 -- note\n;\n\
        DELETE FROM users WHERE id >= 1 AND ok = FALSE; DROP TABLE users; CREATE DATABASE shop";
    assert_eq!(parse(corpus).unwrap().len(), 7);
    let chars: Vec<char> = corpus.chars().collect();
    for end in 0..=chars.len() {
        let prefix: String = chars[..end].iter().collect();
        let _ = parse(&prefix);
    }
}

// ----- depth limits: errors, not stack overflows -----

/// Far past every limit. Before the audit each of these overflowed the stack and
/// aborted the process.
#[test]
fn huge_nesting_is_an_error() {
    on_small_stack(|| {
        let n = 100_000;
        let parens = format!("{}1{}", "(".repeat(n), ")".repeat(n));
        assert!(expr_error(&parens).contains("brackets are nested too deeply"));
        let nots = format!("{}TRUE", "NOT ".repeat(n));
        assert!(expr_error(&nots).contains("expression is nested too deeply"));
        let minus = format!("{}a", "- ".repeat(n));
        assert!(expr_error(&minus).contains("expression is nested too deeply"));
        let chain = format!("1{}", " + 1".repeat(3 * n));
        assert!(expr_error(&chain).contains("expression is nested too deeply"));
        let ors = format!("a = 1{}", " OR a = 1".repeat(n));
        assert!(expr_error(&ors).contains("expression is nested too deeply"));
        // Also inside a statement.
        let sql = format!("SELECT a FROM t WHERE {parens}");
        assert!(error(&sql).contains("brackets are nested too deeply"));
    });
}

/// Exactly at each limit the input is accepted, and the tree can be printed,
/// parsed again, compared and dropped on a 1 MiB stack. One past it is refused
/// at the right place.
#[test]
fn limits_are_exact_and_fit_a_small_stack() {
    on_small_stack(|| {
        let d = MAX_EXPRESSION_DEPTH;
        let b = MAX_BRACKET_DEPTH;
        let accepted = [
            // b brackets.
            format!("{}a{}", "(".repeat(b), ")".repeat(b)),
            // d - 1 NOTs over one value: depth d.
            format!("{}TRUE", "NOT ".repeat(d - 1)),
            format!("{}a", "- ".repeat(d - 1)),
            // A chain of d values: depth d.
            format!("a{}", " + a".repeat(d - 1)),
            // Worst case for the parser's stack: all brackets and all NOT / minus
            // signs on one path.
            format!(
                "{}{}a{}",
                "NOT (".repeat(b),
                "- ".repeat(d - 1 - b),
                ")".repeat(b)
            ),
            // Right-leaning subtraction: brackets at every level, printed back too.
            format!("{}a{}", "a - (".repeat(b), ")".repeat(b)),
        ];
        for sql in &accepted {
            let e = parse_expression(sql).unwrap_or_else(|err| panic!("{}: {err}", &sql[..40]));
            assert_round_trip(&e);
        }

        let refused = [
            (
                format!("{}a{}", "(".repeat(b + 1), ")".repeat(b + 1)),
                format!("1:{}: brackets are nested too deeply (at most {b})", b + 1),
            ),
            (
                format!("{}TRUE", "NOT ".repeat(d)),
                format!(
                    "1:{}: expression is nested too deeply (at most {d} levels)",
                    4 * (d - 1) + 1
                ),
            ),
            (
                format!("{}a", "- ".repeat(d)),
                format!("1:{}: expression is nested too deeply", 2 * (d - 1) + 1),
            ),
            (
                format!("a{}", " + a".repeat(d)),
                format!("1:{}: expression is nested too deeply", 4 * d - 1),
            ),
        ];
        for (sql, want) in &refused {
            let e = expr_error(sql);
            assert!(e.contains(want.as_str()), "got {e}, want {want}");
        }
    });
}
