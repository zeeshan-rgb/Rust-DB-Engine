//! Phase 13, end to end through a `Session` against a real database file: REAL, JSON and
//! VECTOR, functions, full-text and vector search, views, triggers and CREATE FUNCTION.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use rustdb_common::Error;
use rustdb_execution::{Optimizer, Session, StatementResult};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rustdb-adv-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A session on a new database, with `setup` run.
fn session(setup: &str) -> (TempDir, Session) {
    let dir = TempDir::new();
    let mut s = Session::new();
    s.open(dir.0.join("main.rdb")).unwrap();
    ok(&mut s, setup);
    (dir, s)
}

fn ok(s: &mut Session, sql: &str) -> Vec<StatementResult> {
    s.execute(sql)
        .into_iter()
        .map(|r| r.unwrap_or_else(|e| panic!("{sql}: {e}")))
        .collect()
}

fn fails(s: &mut Session, sql: &str) -> Error {
    match s.execute(sql).pop() {
        Some(Err(e)) => e,
        other => panic!("{sql} should fail, got {other:?}"),
    }
}

/// The rows of a SELECT, each value printed as SQL, a row's values joined by ", ".
fn rows(s: &mut Session, sql: &str) -> Vec<String> {
    match ok(s, sql).pop() {
        Some(StatementResult::Rows { rows, .. }) => rows
            .iter()
            .map(|r| {
                r.iter()
                    .map(|v| v.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .collect(),
        other => panic!("{sql}: {other:?}"),
    }
}

fn affected(s: &mut Session, sql: &str) -> u64 {
    match ok(s, sql).pop() {
        Some(StatementResult::Affected { count }) => count,
        other => panic!("{sql}: {other:?}"),
    }
}

/// The value of an expression, printed as SQL; or its error.
fn value(s: &mut Session, expr: &str) -> String {
    match s.execute(&format!("SELECT {expr} FROM one")).pop() {
        Some(Ok(StatementResult::Rows { rows, .. })) => rows[0][0].to_string(),
        Some(Err(e)) => e.to_string(),
        other => panic!("{expr}: {other:?}"),
    }
}

fn explain(s: &mut Session, sql: &str) -> String {
    match ok(s, &format!("EXPLAIN {sql}")).pop() {
        Some(StatementResult::Explain { plan }) => plan,
        other => panic!("{sql}: {other:?}"),
    }
}

const ONE: &str = "CREATE TABLE one (n INTEGER); INSERT INTO one VALUES (NULL);";

#[track_caller]
fn check(s: &mut Session, all: &[(&str, &str)]) {
    for (expr, want) in all {
        let got = value(s, expr);
        // Errors are given by a part of them.
        if got != *want && !(got.contains(' ') && got.contains(want)) {
            panic!("{expr}\n  got:  {got}\n  want: {want}");
        }
    }
}

#[test]
fn real_numbers() {
    let (_dir, mut s) = session(ONE);
    check(
        &mut s,
        &[
            ("1.5 + 1", "2.5"),
            ("1 / 2", "0"),
            ("1 / 2.0", "0.5"),
            ("-(0.0)", "0.0"),
            ("-(1.5) * 2", "-3.0"),
            ("0.1 + 0.2", "0.30000000000000004"),
            ("1e308 * 10", "REAL overflow: 1e308 * 10.0"),
            ("1.0 / 0", "division by zero: 1.0 / 0.0"),
            ("1 = 1.0", "TRUE"),
            ("1.5 > 1", "TRUE"),
            ("2 IN (1.0, 2.0)", "TRUE"),
            ("2.5 IN (1, 2)", "FALSE"),
            ("2.0 IN (1, 2, NULL)", "TRUE"),
            ("n + 1.5", "NULL"),
            ("n = 1.5", "NULL"),
            ("1.5 + 'a'", "type error: + needs numbers, but 'a' is TEXT"),
            ("1.5 = 'a'", "cannot compare REAL with TEXT"),
            ("-('a')", "minus needs a number"),
            // From 2^53 on, a REAL cannot tell neighbouring INTEGERs apart.
            ("9007199254740993 = 9007199254740992.0", "TRUE"),
        ],
    );
    ok(
        &mut s,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, r REAL, k REAL NOT NULL);
         CREATE UNIQUE INDEX by_k ON t (k); CREATE INDEX by_r ON t (r);
         INSERT INTO t VALUES (1, 2, 1), (2, 0.5, 1.5), (3, NULL, -3), (4, -1e300, 0), (5, 2.0, 7);",
    );
    let e = fails(&mut s, "INSERT INTO t VALUES (6, 0, 1.0)").to_string();
    assert!(e.contains("another row already has it"), "{e}");
    let e = fails(&mut s, "INSERT INTO t VALUES (6.0, 0, 9)").to_string();
    assert!(e.contains("column t.id is INTEGER, but 6.0 is REAL"), "{e}");
    assert_eq!(
        rows(&mut s, "SELECT id, r FROM t ORDER BY r DESC, id"),
        ["1, 2.0", "5, 2.0", "2, 0.5", "4, -1e300", "3, NULL"]
    );
    // An INTEGER is made a REAL before the index is asked.
    let sql = "SELECT id FROM t WHERE k = 1";
    assert!(explain(&mut s, sql).contains("using by_k (#2 = 1.0)"));
    assert_eq!(rows(&mut s, sql), ["1"]);
    assert_eq!(
        rows(
            &mut s,
            "SELECT id FROM t WHERE r >= 0 AND r < 2 ORDER BY id"
        ),
        ["2"]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT COUNT(r), SUM(r), MIN(r), MAX(r) FROM t WHERE id < 4"
        ),
        ["2, 2.5, 0.5, 2.0"]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT AVG(id), AVG(r), AVG(k) FROM t WHERE id <> 4"
        ),
        ["2.75, 1.5, 1.625"]
    );
    assert_eq!(
        rows(&mut s, "SELECT AVG(id), SUM(r) FROM t WHERE id > 9"),
        ["NULL, NULL"]
    );
    assert_eq!(
        rows(&mut s, "SELECT r, COUNT(*) FROM t GROUP BY r ORDER BY r"),
        ["NULL, 1", "-1e300, 1", "0.5, 1", "2.0, 2"]
    );
    // Joins and subqueries between INTEGER and REAL.
    assert_eq!(
        rows(
            &mut s,
            "SELECT a.id, b.id FROM t a JOIN t b ON a.id = b.r ORDER BY b.id"
        ),
        ["2, 1", "2, 5"]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT id FROM t WHERE k IN (SELECT id FROM t) ORDER BY id"
        ),
        ["1"]
    );
    assert_eq!(
        rows(&mut s, "SELECT id FROM t WHERE id IN (SELECT r FROM t)"),
        ["2"]
    );
    assert_eq!(affected(&mut s, "UPDATE t SET r = id WHERE id = 3"), 1);
    assert_eq!(
        affected(&mut s, "INSERT INTO t SELECT id + 10, id, id + 100 FROM t"),
        5
    );
    assert_eq!(
        rows(&mut s, "SELECT r FROM t WHERE id IN (3, 13)"),
        ["3.0", "3.0"]
    );
    let e = fails(&mut s, "SELECT SUM(r * 1e9) FROM t").to_string();
    assert!(e.contains("REAL overflow"), "{e}");
    s.check_tables().unwrap();
}

#[test]
fn casts() {
    let (_dir, mut s) = session(ONE);
    check(
        &mut s,
        &[
            ("CAST(2.9 AS INTEGER)", "2"),
            ("CAST(-2.9 AS INTEGER)", "-2"),
            ("CAST(1e19 AS INTEGER)", "cannot CAST REAL 1e19 to INTEGER"),
            ("CAST(9223372036854775807.0 AS INTEGER)", "cannot CAST"),
            (
                "CAST(-9223372036854775808.0 AS INTEGER)",
                "-9223372036854775808",
            ),
            ("CAST(' 42 ' AS INTEGER)", "42"),
            (
                "CAST('4 2' AS INTEGER)",
                "cannot CAST TEXT '4 2' to INTEGER",
            ),
            ("CAST('1.50' AS REAL)", "1.5"),
            ("CAST('nan' AS REAL)", "cannot CAST"),
            ("CAST('inf' AS REAL)", "cannot CAST"),
            ("CAST('TRUE' AS BOOLEAN)", "TRUE"),
            ("CAST('yes' AS BOOLEAN)", "cannot CAST"),
            ("CAST(0 AS BOOLEAN)", "FALSE"),
            ("CAST(TRUE AS INTEGER)", "1"),
            ("CAST(1.5 AS BOOLEAN)", "a REAL cannot be CAST to BOOLEAN"),
            ("CAST(1 AS TEXT)", "'1'"),
            ("CAST(1.0 AS TEXT)", "'1.0'"),
            ("CAST(TRUE AS TEXT)", "'TRUE'"),
            ("CAST(TRUE AS JSON)", "'true'"),
            (
                "CAST('{\"b\": 1, \"a\" : [ ] }' AS JSON)",
                "'{\"a\":[],\"b\":1}'",
            ),
            ("CAST('{' AS JSON)", "not JSON"),
            ("CAST(CAST('7' AS JSON) AS INTEGER)", "7"),
            ("CAST(CAST('null' AS JSON) AS INTEGER)", "NULL"),
            ("CAST(CAST('\"x\"' AS JSON) AS INTEGER)", "cannot CAST JSON"),
            ("CAST('[1, 2.50]' AS VECTOR(2))", "'[1,2.5]'"),
            (
                "CAST('[1, 2.50]' AS VECTOR(3))",
                "VECTOR(3) was expected, not VECTOR(2)",
            ),
            ("CAST('[1, \"a\"]' AS VECTOR(2))", "not a number"),
            ("CAST(CAST('[1]' AS VECTOR(1)) AS JSON)", "'[1]'"),
            (
                "CAST(CAST('[1]' AS VECTOR(1)) AS VECTOR(2))",
                "VECTOR(1) cannot be CAST to VECTOR(2)",
            ),
            ("CAST(n AS TEXT)", "NULL"),
            ("CAST(NULL AS VECTOR(3))", "NULL"),
            (
                "CAST(n AS VECTOR(3))",
                "a INTEGER cannot be CAST to VECTOR(3)",
            ),
        ],
    );
}

#[test]
fn scalar_functions() {
    let (_dir, mut s) = session(ONE);
    check(
        &mut s,
        &[
            ("ABS(-3)", "3"),
            ("ABS(-3.5)", "3.5"),
            ("ABS(-9223372036854775808)", "integer overflow"),
            ("ROUND(2.5)", "3.0"),
            ("ROUND(-2.5)", "-3.0"),
            ("ROUND(7)", "7"),
            ("ROUND(3.14159, 2)", "3.14"),
            ("ROUND(3, 2)", "3.0"),
            ("ROUND(1.5, 16)", "ROUND keeps 0 to 15 digits"),
            ("FLOOR(-1.5)", "-2.0"),
            ("CEIL(1.2)", "2.0"),
            ("CEIL(4)", "4"),
            ("SQRT(16)", "4.0"),
            ("SQRT(-1)", "SQRT of a negative number"),
            ("LENGTH('héé')", "3"),
            ("LOWER('ÀB')", "'àb'"),
            ("UPPER('àb')", "'ÀB'"),
            ("TRIM('  a b ')", "'a b'"),
            ("SUBSTR('hello', 2)", "'ello'"),
            ("SUBSTR('hello', 2, 3)", "'ell'"),
            ("SUBSTR('hello', 0, 3)", "'he'"),
            ("SUBSTR('hello', 9)", "''"),
            (
                "SUBSTR('hello', -9223372036854775808, 9223372036854775807)",
                "''",
            ),
            ("SUBSTR('hello', 1, -1)", "negative length"),
            ("REPLACE('banana', 'an', 'AN')", "'bANANa'"),
            ("REPLACE('banana', '', 'x')", "'banana'"),
            ("CONCAT('a', 1, TRUE, 2.5)", "'a1TRUE2.5'"),
            ("CONCAT('a', n)", "NULL"),
            ("COALESCE(n, 5)", "5"),
            ("COALESCE(n, 5, 1.5)", "5.0"),
            ("COALESCE(NULL, NULL)", "NULL"),
            ("COALESCE(1, 1 / 0)", "1"),
            (
                "COALESCE(1, 'a')",
                "argument 2 of COALESCE must be INTEGER, not TEXT",
            ),
            ("LOWER(1)", "argument 1 of LOWER must be TEXT, not INTEGER"),
            (
                "LOWER('a', 'b')",
                "LOWER takes 1 argument, but LOWER('a', 'b') gives 2",
            ),
            ("ROUND()", "ROUND takes 1 or 2 arguments"),
            ("LOWER(*)", "only COUNT takes *"),
            ("nothing(1)", "unknown function NOTHING"),
            // Functions inside aggregates and around them.
            ("ABS(SUM(-2)) + COUNT(*)", "3"),
            ("SUM(LENGTH('abc'))", "3"),
            ("LENGTH(CAST(n AS TEXT))", "NULL"),
        ],
    );
    // A text that doubles stops before it fills the memory.
    let mut doubled = "'0123456789abcdef'".to_string();
    for _ in 0..17 {
        doubled = format!("REPLACE({doubled}, '0', '00')");
    }
    let long = format!("REPLACE({doubled}, '0', '{}')", "x".repeat(100));
    check(&mut s, &[(&long, "longer than 1048576 bytes")]);
    // A function that can fail is tested after the conditions that cannot.
    ok(
        &mut s,
        "CREATE TABLE r (n REAL); INSERT INTO r VALUES (-1), (9)",
    );
    let sql = "SELECT n FROM r WHERE SQRT(n) > 1 AND n >= 0";
    assert_eq!(rows(&mut s, sql), ["9.0"]);
    // WHERE, GROUP BY and ORDER BY through an alias.
    ok(
        &mut s,
        "CREATE TABLE p (name TEXT); INSERT INTO p VALUES ('bo'), ('Al'), ('cy');",
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT name, LOWER(name) AS l FROM p WHERE LENGTH(name) = 2 ORDER BY l"
        ),
        ["'Al', 'al'", "'bo', 'bo'", "'cy', 'cy'"]
    );
}

#[test]
fn json_values() {
    let (_dir, mut s) = session(
        r#"CREATE TABLE one (j JSON);
        INSERT INTO one VALUES ('{"a": {"b": [10, 2.5, "x", null, true]}, "k k": 1, "e": "é"}');"#,
    );
    check(
        &mut s,
        &[
            ("JSON_GET(j, '$.a.b[0]')", "'10'"),
            ("JSON_GET(j, '$.a')", "'{\"b\":[10,2.5,\"x\",null,true]}'"),
            ("JSON_GET(j, '$.\"k k\"')", "'1'"),
            ("JSON_GET(j, '$.zz.b[3]')", "NULL"),
            ("JSON_GET(j, '$.a.b[9]')", "NULL"),
            ("JSON_GET(j, '$.a.b[99999999999999999999]')", "NULL"),
            ("JSON_GET(j, '$.a.b[3]')", "'null'"),
            ("JSON_TEXT(j, '$.a.b[3]')", "NULL"),
            ("JSON_TEXT(j, '$.a.b[2]')", "'x'"),
            ("JSON_TEXT(j, '$.a.b[4]')", "'true'"),
            ("JSON_TEXT(j, '$.e')", "'é'"),
            ("JSON_TYPE(j)", "'object'"),
            ("JSON_TYPE(j, '$.a.b')", "'array'"),
            ("JSON_TYPE(j, '$.a.b[1]')", "'number'"),
            ("JSON_LENGTH(j)", "3"),
            ("JSON_LENGTH(j, '$.a.b')", "5"),
            ("JSON_LENGTH(j, '$.e')", "NULL"),
            ("JSON_LENGTH('[1,2]')", "2"),
            ("CAST(JSON_GET(j, '$.a.b[1]') AS REAL) + 1", "3.5"),
            ("JSON_GET(j, 'a')", "must start with $"),
            ("JSON_GET(j, '$a')", "a . or [ is missing"),
            ("JSON_GET(j, '$.')", "a name is missing"),
            ("JSON_GET(j, '$.zz[x]')", "needs a number"),
            ("JSON_GET(j, '$.zz[1')", "a ] is missing"),
            ("JSON_GET(j, '$.\"zz')", "a \" is missing"),
            ("j = j", "values of type JSON cannot be compared"),
            ("j IN (j)", "cannot be compared"),
            ("MAX(j)", "cannot be compared"),
            ("COUNT(j)", "1"),
            ("j IS NULL", "FALSE"),
            ("j = 'a'", "cannot compare JSON with TEXT"),
        ],
    );
    for (sql, why) in [
        ("SELECT j FROM one ORDER BY j", "in ORDER BY j"),
        ("SELECT j AS x FROM one ORDER BY x", "in ORDER BY x"),
        ("SELECT j FROM one GROUP BY j", "in GROUP BY j"),
        ("INSERT INTO one VALUES ('{a}')", "not JSON"),
        (
            "INSERT INTO one VALUES (5)",
            "column one.j is JSON, but 5 is INTEGER",
        ),
        ("CREATE INDEX i ON one (j)", "JSON"),
        (
            "SELECT 1 FROM one a JOIN one b ON a.j = b.j",
            "cannot be compared",
        ),
    ] {
        let e = fails(&mut s, sql).to_string();
        assert!(e.contains(why), "{sql}: {e}");
    }
    // A text that is no JSON fails when the row is reached, and changes nothing.
    ok(
        &mut s,
        "CREATE TABLE t (x TEXT); INSERT INTO t VALUES ('[1]'), ('[');",
    );
    fails(&mut s, "INSERT INTO one SELECT x FROM t");
    assert_eq!(rows(&mut s, "SELECT COUNT(*) FROM one"), ["1"]);
    ok(&mut s, "INSERT INTO one SELECT x FROM t WHERE x <> '['");
    assert_eq!(
        rows(&mut s, "SELECT j FROM one WHERE JSON_TYPE(j) = 'array'"),
        ["'[1]'"]
    );
}

#[test]
fn vector_search() {
    let (_dir, mut s) = session(
        "CREATE TABLE one (v VECTOR(2));
         INSERT INTO one VALUES ('[3, 4]');
         CREATE TABLE d (id INTEGER PRIMARY KEY, v VECTOR(3), kind TEXT);",
    );
    check(
        &mut s,
        &[
            ("L2_DISTANCE(v, '[0, 0]')", "5.0"),
            ("L2_DISTANCE('[0, 0]', v)", "5.0"),
            ("INNER_PRODUCT(v, v)", "25.0"),
            ("COSINE_DISTANCE(v, '[6, 8]')", "0.0"),
            ("COSINE_DISTANCE(v, '[-3, -4]')", "2.0"),
            ("COSINE_DISTANCE(v, '[0, 0]')", "NULL"),
            ("L2_DISTANCE(v, NULL)", "NULL"),
            (
                "L2_DISTANCE(v, '[1]')",
                "VECTOR(2) was expected, not VECTOR(1)",
            ),
            ("L2_DISTANCE('[1]', '[2]')", "must be a VECTOR"),
            (
                "L2_DISTANCE(v, 5)",
                "argument 2 of L2_DISTANCE must be VECTOR(2), not INTEGER",
            ),
            (
                "L2_DISTANCE(v, CAST('[1]' AS VECTOR(1)))",
                "must be VECTOR(2), not VECTOR(1)",
            ),
            ("v = v", "compare distances"),
        ],
    );
    let e = fails(&mut s, "INSERT INTO d VALUES (1, '[1, 2]', 'x')").to_string();
    assert!(e.contains("VECTOR(3) was expected"), "{e}");
    let e = fails(&mut s, "CREATE TABLE x (v VECTOR(1001))").to_string();
    assert!(e.contains("1 to 1000"), "{e}");
    // The nearest rows, against all distances worked out here.
    let mut points = Vec::new();
    for i in 0..300i64 {
        let p = [
            (i * 37 % 101) as f64,
            (i * 53 % 89) as f64,
            (i * 11 % 97) as f64,
        ];
        points.push((i, p));
        ok(
            &mut s,
            &format!(
                "INSERT INTO d VALUES ({i}, '[{}, {}, {}]', '{}')",
                p[0],
                p[1],
                p[2],
                i % 3
            ),
        );
    }
    let query = [50.0, 40.0, 30.0];
    let mut near: Vec<(f64, i64)> = points
        .iter()
        .filter(|(i, _)| i % 3 == 1)
        .map(|(i, p)| {
            let d: f64 = p.iter().zip(query).map(|(a, b)| (a - b) * (a - b)).sum();
            (d.sqrt(), *i)
        })
        .collect();
    near.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let want: Vec<String> = near[..10]
        .iter()
        .map(|(d, i)| format!("{i}, {d:?}"))
        .collect();
    let sql = "SELECT id, L2_DISTANCE(v, '[50, 40, 30]') AS d FROM d WHERE kind = '1' \
               ORDER BY d, id LIMIT 10";
    assert_eq!(rows(&mut s, sql), want);
    assert!(explain(&mut s, sql).contains("TopN 10 by L2_DISTANCE(#1, '[50,40,30]')"));
}

const DOCS: &str = "
    CREATE TABLE docs (id INTEGER PRIMARY KEY, body TEXT, n INTEGER);
    INSERT INTO docs VALUES
        (1, 'The quick brown Fox', 1), (2, 'A lazy dog; a quick dog.', 1), (3, NULL, 1),
        (4, 'Foxes and dogs', 2), (5, '', 2), (6, 'Größe zählt: QUICK!', 2);";

#[test]
fn full_text_search() {
    let (_dir, mut s) = session(DOCS);
    let mut answers = Vec::new();
    for indexed in [false, true] {
        if indexed {
            ok(&mut s, "CREATE FULLTEXT INDEX body_words ON docs (body)");
        }
        for (query, want) in [
            ("quick", "1 2 6"),
            ("QUICK dog", "2"),
            ("fox", "1"),
            ("fox*", "1 4"),
            ("dog* fox*", "4"),
            ("größe", "6"),
            ("quick cat", ""),
            ("", ""),
            ("...", ""),
        ] {
            let sql = format!("SELECT id FROM docs WHERE MATCH(body, '{query}') ORDER BY id");
            assert_eq!(rows(&mut s, &sql).join(" "), want, "{query}, {indexed}");
            assert_eq!(explain(&mut s, &sql).contains("TextSearch"), indexed);
        }
        answers.push(rows(
            &mut s,
            "SELECT id, MATCH(body, 'quick'), MATCH_SCORE(body, 'quick dog') AS s FROM docs \
             ORDER BY s DESC, id",
        ));
    }
    assert_eq!(answers[0], answers[1]);
    assert_eq!(answers[0][0], format!("2, TRUE, {:?}", 0.5 + 2.0 / 3.0));
    assert_eq!(answers[0][5], "3, NULL, NULL");
    assert_eq!(
        explain(
            &mut s,
            "SELECT id FROM docs WHERE MATCH(body, 'quick dog') AND n = 1"
        ),
        "Project #0\n  Filter (MATCH(#1, 'quick dog') AND (#2 = 1))\n    \
         TextSearch docs using body_words (#1 'quick dog')\n"
    );
    // The index follows changes, and serves joins, UPDATE, DELETE and correlated queries.
    ok(
        &mut s,
        "UPDATE docs SET body = 'slow cat' WHERE MATCH(body, 'lazy')",
    );
    assert_eq!(
        rows(&mut s, "SELECT id FROM docs WHERE MATCH(body, 'cat')"),
        ["2"]
    );
    ok(
        &mut s,
        "CREATE TABLE q (w TEXT); INSERT INTO q VALUES ('cat'), ('fox'), ('none');",
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT w, (SELECT MAX(id) FROM docs WHERE MATCH(docs.body, q.w)) FROM q"
        ),
        ["'cat', 2", "'fox', 1", "'none', NULL"]
    );
    assert_eq!(
        rows(&mut s, "SELECT w, id FROM q JOIN docs ON MATCH(body, w)"),
        ["'cat', 2", "'fox', 1"]
    );
    assert_eq!(
        affected(&mut s, "DELETE FROM docs WHERE MATCH(body, 'quick')"),
        2
    );
    assert_eq!(rows(&mut s, "SELECT COUNT(*) FROM docs"), ["4"]);
    // It is not used, nor in the way, for anything else.
    let plan = explain(
        &mut s,
        "SELECT id FROM docs WHERE body = 'slow cat' ORDER BY body LIMIT 1",
    );
    assert!(!plan.contains("body_words"), "{plan}");
    assert_eq!(rows(&mut s, "SELECT MIN(body) FROM docs"), ["''"]);
    // Each column is searched in its own index.
    ok(
        &mut s,
        "CREATE TABLE two (id INTEGER, a TEXT, b TEXT);
         CREATE FULLTEXT INDEX two_a ON two (a); CREATE FULLTEXT INDEX two_b ON two (b);
         INSERT INTO two VALUES (1, 'red', 'blue'), (2, 'blue', 'red');",
    );
    assert_eq!(
        rows(&mut s, "SELECT id FROM two WHERE MATCH(a, 'red')"),
        ["1"]
    );
    assert_eq!(
        rows(&mut s, "SELECT id FROM two WHERE MATCH(b, 'red')"),
        ["2"]
    );
    s.check_tables().unwrap();
    ok(&mut s, "ANALYZE; DROP INDEX body_words");
    for (sql, why) in [
        ("CREATE FULLTEXT INDEX i ON docs (n)", "TEXT"),
        ("CREATE FULLTEXT INDEX i ON docs (zz)", "no column named zz"),
        (
            "SELECT MATCH(n, 'a') FROM docs",
            "argument 1 of MATCH must be TEXT",
        ),
    ] {
        let e = fails(&mut s, sql).to_string();
        assert!(e.contains(why), "{sql}: {e}");
    }
}

#[test]
fn views() {
    let (_dir, mut s) = session(
        "CREATE TABLE c (id INTEGER PRIMARY KEY, name TEXT, city TEXT);
         CREATE TABLE o (id INTEGER PRIMARY KEY, c INTEGER, amount REAL);
         CREATE INDEX by_c ON o (c);
         INSERT INTO c VALUES (1, 'Ada', 'Oslo'), (2, 'Bo', 'Lima'), (3, 'Cy', 'Oslo');
         INSERT INTO o VALUES (1, 1, 10), (2, 1, 5), (3, 2, 7), (4, 3, 1), (5, NULL, 100);
         CREATE VIEW sales AS SELECT o.id, name, city, amount * 2 AS twice, c.id AS cust
           FROM o JOIN c ON o.c = c.id WHERE amount > 1;
         CREATE VIEW totals AS SELECT city, SUM(twice) AS total, COUNT(*) AS n
           FROM sales GROUP BY city;
         CREATE VIEW best AS SELECT * FROM sales ORDER BY twice DESC LIMIT 2;",
    );
    // Written out: planned as if there were no view, with its index.
    let sql = "SELECT s.name, twice FROM sales s WHERE cust = 1 AND s.twice > 10.0 ORDER BY twice";
    assert_eq!(rows(&mut s, sql), ["'Ada', 20.0"]);
    let plan = explain(&mut s, "SELECT id FROM sales WHERE id = 3");
    assert!(
        plan.contains("IndexScan o using") && !plan.contains("View"),
        "{plan}"
    );
    assert_eq!(
        rows(&mut s, "SELECT * FROM totals ORDER BY city"),
        ["'Lima', 14.0, 1", "'Oslo', 30.0, 2"]
    );
    // Grouping a view, and a grouped view with a condition: a step of its own.
    assert_eq!(
        rows(
            &mut s,
            "SELECT city, MAX(twice) FROM sales GROUP BY city ORDER BY city"
        ),
        ["'Lima', 14.0", "'Oslo', 20.0"]
    );
    let sql = "SELECT total FROM totals WHERE n > 1";
    assert_eq!(rows(&mut s, sql), ["30.0"]);
    assert!(explain(&mut s, sql).contains("\n    View totals\n      Project"));
    assert_eq!(rows(&mut s, "SELECT id FROM best"), ["1", "3"]);
    assert_eq!(
        rows(&mut s, "SELECT id FROM best WHERE city = 'Lima'"),
        ["3"]
    );
    // A view's own order holds, unless the query has one.
    ok(
        &mut s,
        "CREATE VIEW down AS SELECT id FROM o ORDER BY amount DESC",
    );
    assert_eq!(
        rows(&mut s, "SELECT id FROM down WHERE id < 5"),
        ["1", "3", "2", "4"]
    );
    assert_eq!(
        rows(&mut s, "SELECT id FROM down ORDER BY id LIMIT 2"),
        ["1", "2"]
    );
    ok(&mut s, "DROP VIEW down");
    // In joins, subqueries, twice in one query, and as the source of an INSERT.
    assert_eq!(
        rows(
            &mut s,
            "SELECT c.name, t.total FROM c LEFT JOIN totals t ON t.city = c.city AND t.n > 1 \
             ORDER BY c.id"
        ),
        ["'Ada', 30.0", "'Bo', NULL", "'Cy', 30.0"]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT a.id, b.id FROM best a JOIN best b ON a.id < b.id"
        ),
        ["1, 3"]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT name FROM c WHERE 2 <= (SELECT COUNT(*) FROM sales s WHERE s.cust = c.id)"
        ),
        ["'Ada'"]
    );
    // A subquery that reads the row of a view.
    assert_eq!(
        rows(
            &mut s,
            "SELECT id FROM sales s WHERE EXISTS (SELECT 1 FROM c WHERE c.city = s.city \
             AND c.id <> s.cust) ORDER BY id"
        ),
        ["1", "2"]
    );
    ok(
        &mut s,
        "CREATE TABLE copy (id INTEGER, t REAL); INSERT INTO copy SELECT id, twice FROM sales",
    );
    assert_eq!(
        rows(&mut s, "SELECT COUNT(*), SUM(t) FROM copy"),
        ["3, 44.0"]
    );
    assert_eq!(
        rows(&mut s, "SHOW COLUMNS FROM totals"),
        [
            "'city', 'TEXT', FALSE, FALSE",
            "'total', 'REAL', FALSE, FALSE",
            "'n', 'INTEGER', FALSE, FALSE"
        ]
    );
    assert_eq!(
        rows(&mut s, "SHOW VIEWS")[2],
        "'totals', 'CREATE VIEW totals AS SELECT city, SUM(twice) AS total, COUNT(*) AS n \
         FROM sales GROUP BY city'"
    );
    for (sql, why) in [
        (
            "INSERT INTO sales VALUES (1)",
            "sales is a view: it can only be read",
        ),
        ("UPDATE sales SET id = 1", "is a view"),
        ("DELETE FROM sales", "is a view"),
        ("CREATE INDEX i ON sales (id)", "is a view"),
        ("DROP TABLE sales", "is a view"),
        ("DROP VIEW c", "no view named c"),
        ("DROP TABLE o", "view sales uses table o: drop it first"),
        (
            "DROP VIEW sales",
            "view best uses view sales: drop it first",
        ),
        (
            "CREATE TABLE sales (a INTEGER)",
            "a view sales already exists",
        ),
        (
            "CREATE VIEW c AS SELECT id FROM o",
            "a table c already exists",
        ),
        (
            "CREATE VIEW sales AS SELECT id FROM o",
            "view sales already exists",
        ),
        (
            "CREATE VIEW v AS SELECT id + 1 FROM o",
            "column 1 of view v needs a name: id + 1 AS name",
        ),
        (
            "CREATE VIEW v AS SELECT id, id FROM o",
            "two columns named id",
        ),
        ("CREATE VIEW v AS SELECT NULL AS x FROM o", "always NULL"),
        ("CREATE VIEW v AS SELECT zz FROM o", "no column named zz"),
        ("CREATE VIEW v AS SELECT id FROM v", "no table named v"),
        ("SELECT zz FROM sales", "table sales has no column named zz"),
    ] {
        let e = fails(&mut s, sql).to_string();
        assert!(e.contains(why), "{sql}: {e}");
    }
    ok(
        &mut s,
        "DROP VIEW best; DROP VIEW totals; DROP VIEW sales; DROP TABLE o",
    );
    assert!(rows(&mut s, "SHOW VIEWS").is_empty());
}

/// A query on a view gives what the query with the view written out gives, for every plan.
#[test]
fn views_equal_the_queries_they_stand_for() {
    let (_dir, mut s) = session(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b REAL, w TEXT);
         CREATE INDEX by_a ON t (a); CREATE FULLTEXT INDEX words ON t (w);",
    );
    for i in 0..60 {
        let a = if i % 7 == 0 {
            "NULL".into()
        } else {
            (i % 5).to_string()
        };
        let w = ["red fish", "blue fish", "one red", "two"][i % 4];
        ok(
            &mut s,
            &format!("INSERT INTO t VALUES ({i}, {a}, {}.5, '{w} {i}')", i % 9),
        );
    }
    ok(
        &mut s,
        "CREATE VIEW plain AS SELECT id AS k, a + 1 AS a1, b, w FROM t WHERE b < 7;
         CREATE VIEW grouped AS SELECT a, SUM(b) AS s, COUNT(*) AS n FROM t GROUP BY a;
         CREATE VIEW pairs AS SELECT x.id AS i, y.id AS j, y.w AS w FROM t x LEFT JOIN t y
             ON x.id = y.a AND y.b > 2;",
    );
    // (on the view, written out)
    let pairs = [
        (
            "SELECT k, a1 FROM plain WHERE a1 = 3 AND MATCH(w, 'red')",
            "SELECT id, a + 1 FROM t WHERE b < 7 AND a + 1 = 3 AND MATCH(w, 'red')",
        ),
        (
            "SELECT p.k, t.id FROM plain p JOIN t ON t.a = p.k WHERE MATCH(t.w, 'fish')",
            "SELECT p.id, t.id FROM t p JOIN t ON t.a = p.id WHERE MATCH(t.w, 'fish') AND p.b < 7",
        ),
        (
            "SELECT a1, COUNT(b) FROM plain WHERE k > 9 GROUP BY a1",
            "SELECT a + 1 AS a1, COUNT(b) FROM t WHERE b < 7 AND id > 9 GROUP BY a",
        ),
        (
            "SELECT g.n, t.id FROM grouped g JOIN t ON t.a = g.a AND t.b < g.s",
            "SELECT (SELECT COUNT(*) FROM t u WHERE u.a = t.a), id FROM t WHERE a IS NOT NULL",
        ),
        (
            "SELECT i, j FROM pairs WHERE j IS NULL OR MATCH(w, 'two')",
            "SELECT x.id, y.id FROM t x LEFT JOIN t y ON x.id = y.a AND y.b > 2 \
             WHERE y.id IS NULL OR MATCH(y.w, 'two')",
        ),
        (
            "SELECT k FROM plain p WHERE k IN (SELECT t.a FROM t WHERE t.b > p.b)",
            "SELECT id FROM t p WHERE b < 7 AND id IN (SELECT t.a FROM t WHERE t.b > p.b)",
        ),
        (
            "SELECT i, COUNT(j) FROM pairs GROUP BY i HAVING COUNT(j) > 0",
            "SELECT a, COUNT(*) FROM t WHERE b > 2 AND a IS NOT NULL GROUP BY a",
        ),
    ];
    let mut wants = Vec::new();
    for (_, written) in pairs {
        let mut want = rows(&mut s, written);
        want.sort();
        assert!(want.len() > 2, "{written}");
        wants.push(want);
    }
    for round in 0..60 {
        if round == 30 {
            ok(&mut s, "ANALYZE");
        }
        s.set_optimizer(match round % 30 {
            0 => Optimizer::Auto,
            1 => Optimizer::Off,
            seed => Optimizer::random(seed),
        });
        for ((view, _), want) in pairs.iter().zip(&wants) {
            let mut got = rows(&mut s, view);
            got.sort();
            assert_eq!(got, *want, "round {round}: {view}");
        }
    }
}

#[test]
fn triggers() {
    let (_dir, mut s) = session(
        "CREATE TABLE stock (id INTEGER PRIMARY KEY, qty INTEGER);
         CREATE TABLE sales (id INTEGER PRIMARY KEY, item INTEGER, n INTEGER);
         CREATE TABLE log (what TEXT, a INTEGER, b INTEGER);
         INSERT INTO stock VALUES (1, 10), (2, 5);
         CREATE TRIGGER take AFTER INSERT ON sales
           DO UPDATE stock SET qty = qty - new.n WHERE id = new.item;
         CREATE TRIGGER enough AFTER UPDATE ON stock WHEN new.qty < 0 DO RAISE 'not enough';
         CREATE TRIGGER z_log AFTER UPDATE ON stock WHEN new.qty <> old.qty
           DO INSERT INTO log VALUES (CONCAT('stock ', new.id), old.qty, new.qty);
         CREATE TRIGGER back AFTER DELETE ON sales
           DO INSERT INTO log SELECT 'deleted', old.id, s.qty FROM stock s WHERE s.id = old.item;",
    );
    // One count: the rows of the statement itself.
    assert_eq!(
        affected(
            &mut s,
            "INSERT INTO sales VALUES (1, 1, 3), (2, 2, 4), (3, 1, 2)"
        ),
        3
    );
    // Row by row, each seeing what the one before did.
    assert_eq!(
        rows(&mut s, "SELECT * FROM log"),
        ["'stock 1', 10, 7", "'stock 2', 5, 1", "'stock 1', 7, 5"]
    );
    // A trigger two levels down refuses: nothing of the statement stays.
    let e = fails(&mut s, "INSERT INTO sales VALUES (4, 1, 1), (5, 2, 2)");
    assert_eq!(
        e.to_string(),
        "constraint violated: not enough (in trigger enough)"
    );
    assert_eq!(rows(&mut s, "SELECT * FROM stock"), ["1, 5", "2, 1"]);
    assert_eq!(rows(&mut s, "SELECT COUNT(*) FROM sales"), ["3"]);
    assert_eq!(rows(&mut s, "SELECT COUNT(*) FROM log"), ["3"]);
    // Inside a transaction only the statement is undone.
    ok(&mut s, "BEGIN; INSERT INTO sales VALUES (4, 1, 5)");
    fails(&mut s, "INSERT INTO sales VALUES (5, 1, 1)");
    ok(&mut s, "COMMIT");
    assert_eq!(rows(&mut s, "SELECT * FROM stock"), ["1, 0", "2, 1"]);
    ok(&mut s, "DELETE FROM log; DELETE FROM sales WHERE id > 1");
    assert_eq!(
        rows(&mut s, "SELECT * FROM log"),
        ["'deleted', 2, 1", "'deleted', 3, 0", "'deleted', 4, 0"]
    );
    // INSERT ... SELECT fires as well; an UPDATE of no row does not.
    ok(&mut s, "DELETE FROM log; UPDATE stock SET qty = 100");
    ok(
        &mut s,
        "UPDATE stock SET qty = 7 WHERE id = 99; DELETE FROM log",
    );
    ok(&mut s, "INSERT INTO sales SELECT id + 10, id, 1 FROM stock");
    assert_eq!(rows(&mut s, "SELECT COUNT(*) FROM log"), ["2"]);
    // WHEN with a subquery is worked out anew for each row.
    ok(
        &mut s,
        "CREATE TABLE few (n INTEGER);
         CREATE TRIGGER few_only AFTER INSERT ON few WHEN (SELECT COUNT(*) FROM log) > 4
           DO RAISE 'log is full';
         CREATE TRIGGER a_log AFTER INSERT ON few
           DO INSERT INTO log VALUES ('few', new.n, (NULL));",
    );
    ok(&mut s, "INSERT INTO few VALUES (1), (2)");
    let e = fails(&mut s, "INSERT INTO few VALUES (3)").to_string();
    assert!(e.contains("log is full (in trigger few_only)"), "{e}");
    assert_eq!(rows(&mut s, "SELECT COUNT(*) FROM log"), ["4"]);
    // Also within one statement. All its rows are there before the first trigger runs:
    // 3 > 1, 3 > 2, but not 3 > 3.
    ok(
        &mut s,
        "CREATE TABLE one_by_one (n INTEGER);
         CREATE TRIGGER two AFTER INSERT ON one_by_one
           WHEN (SELECT COUNT(*) FROM one_by_one) > (SELECT COUNT(*) FROM log WHERE a = 0)
           DO INSERT INTO log VALUES ('seen', 0, 0);
         INSERT INTO log VALUES ('x', 0, 0);
         INSERT INTO one_by_one VALUES (1), (2), (3);",
    );
    assert_eq!(rows(&mut s, "SELECT COUNT(*) FROM log WHERE a = 0"), ["3"]);
    ok(&mut s, "DROP TABLE one_by_one");
    s.check_tables().unwrap();

    assert_eq!(rows(&mut s, "SHOW TRIGGERS").len(), 6);
    assert_eq!(
        rows(&mut s, "SHOW TRIGGERS")[2],
        "'enough', 'stock', 'CREATE TRIGGER enough AFTER UPDATE ON stock WHEN new.qty < 0 \
         DO RAISE ''not enough'''"
    );
    for (sql, why) in [
        ("DROP TABLE log", "uses table log: drop it first"),
        ("DROP TRIGGER zz", "no trigger named zz"),
        (
            "CREATE TRIGGER back AFTER DELETE ON log DO RAISE 'x'",
            "already exists",
        ),
        (
            "CREATE TRIGGER g AFTER INSERT ON zz DO RAISE 'x'",
            "no table named zz",
        ),
        (
            "CREATE TRIGGER g AFTER INSERT ON log WHEN old.a = 1 DO RAISE 'x'",
            "old",
        ),
        (
            "CREATE TRIGGER g AFTER DELETE ON log DO DELETE FROM few WHERE n = new.a",
            "new",
        ),
        (
            "CREATE TRIGGER g AFTER INSERT ON log WHEN new.a DO RAISE 'x'",
            "WHEN needs a BOOLEAN",
        ),
        (
            "CREATE TRIGGER g AFTER INSERT ON log DO INSERT INTO few VALUES (new.what)",
            "is TEXT",
        ),
        (
            "CREATE TRIGGER g AFTER INSERT ON log DO INSERT INTO few VALUES (a)",
            "VALUES has no row",
        ),
    ] {
        let e = fails(&mut s, sql).to_string();
        assert!(e.contains(why), "{sql}: {e}");
    }
    // Dropping a table drops its triggers, which are not in its way.
    ok(&mut s, "DROP TABLE few; DROP TABLE sales");
    assert_eq!(rows(&mut s, "SHOW TRIGGERS").len(), 2);
}

#[test]
fn triggers_that_run_each_other_end() {
    let (_dir, mut s) = session(
        "CREATE TABLE t (n INTEGER PRIMARY KEY);
         CREATE TRIGGER more AFTER INSERT ON t WHEN new.n < 15 DO INSERT INTO t VALUES (new.n + 1);",
    );
    ok(&mut s, "INSERT INTO t VALUES (1)");
    assert_eq!(rows(&mut s, "SELECT COUNT(*), MAX(n) FROM t"), ["15, 15"]);
    let e = fails(&mut s, "INSERT INTO t VALUES (-20)").to_string();
    assert!(e.contains("more than 16 times deep"), "{e}");
    assert_eq!(rows(&mut s, "SELECT COUNT(*) FROM t"), ["15"]);
}

#[test]
fn user_functions() {
    let (_dir, mut s) = session(ONE);
    ok(
        &mut s,
        "CREATE FUNCTION vat(price REAL, rate REAL) RETURNS REAL AS ROUND(price * rate / 100, 2);
         CREATE FUNCTION gross(price REAL) RETURNS REAL AS price + vat(price, 19);
         CREATE FUNCTION initial(s TEXT) RETURNS TEXT AS UPPER(SUBSTR(TRIM(s), 1, 1));
         CREATE FUNCTION answer() RETURNS INTEGER AS 42;
         CREATE FUNCTION tag(j JSON) RETURNS TEXT AS JSON_TEXT(j, '$.tag');
         CREATE FUNCTION half(i INTEGER) RETURNS REAL AS i;",
    );
    check(
        &mut s,
        &[
            ("gross(100)", "119.0"),
            ("GROSS(n)", "NULL"),
            ("initial('  bob')", "'B'"),
            ("answer() + 1", "43"),
            ("tag('{\"tag\": \"x\"}')", "'x'"),
            ("half(3)", "3.0"),
            ("SUM(half(3)) + half(SUM(1))", "4.0"),
            (
                "gross('a')",
                "argument 1 of gross must be REAL, but 'a' is TEXT",
            ),
            (
                "gross(1, 2)",
                "gross has 1 parameters, but GROSS(1, 2) gives 2",
            ),
        ],
    );
    ok(&mut s, "CREATE VIEW v AS SELECT gross(5.0) AS g FROM one");
    ok(
        &mut s,
        "CREATE TABLE t (a REAL); CREATE TABLE u (b REAL);
         CREATE TRIGGER g AFTER INSERT ON t DO INSERT INTO u VALUES (gross(new.a));
         INSERT INTO t VALUES (10);",
    );
    assert_eq!(
        rows(&mut s, "SELECT b, g FROM u CROSS JOIN v"),
        ["11.9, 5.95"]
    );
    for (sql, why) in [
        (
            "DROP FUNCTION vat",
            "function gross uses function vat: drop it first",
        ),
        (
            "DROP FUNCTION gross",
            "view v uses function gross: drop it first",
        ),
        (
            "CREATE FUNCTION lower(a TEXT) RETURNS TEXT AS a",
            "LOWER is a function that RustDB has",
        ),
        (
            "CREATE FUNCTION sum(a TEXT) RETURNS TEXT AS a",
            "has already",
        ),
        (
            "CREATE FUNCTION f(a TEXT) RETURNS TEXT AS f(a)",
            "unknown function F",
        ),
        (
            "CREATE FUNCTION f(a TEXT, a TEXT) RETURNS TEXT AS a",
            "two parameters named a",
        ),
        (
            "CREATE FUNCTION f(a TEXT) RETURNS TEXT AS b",
            "no column named b",
        ),
        (
            "CREATE FUNCTION f(a TEXT) RETURNS INTEGER AS a",
            "returns INTEGER, but a is TEXT",
        ),
        (
            "CREATE FUNCTION f(a TEXT) RETURNS INTEGER AS (SELECT n FROM one)",
            "subqueries are not allowed in a function",
        ),
        (
            "CREATE FUNCTION f(a INTEGER) RETURNS INTEGER AS SUM(a)",
            "aggregates are not allowed",
        ),
        (
            "CREATE FUNCTION vat() RETURNS INTEGER AS 1",
            "function vat already exists",
        ),
    ] {
        let e = fails(&mut s, sql).to_string();
        assert!(e.contains(why), "{sql}: {e}");
    }
    assert_eq!(rows(&mut s, "SHOW FUNCTIONS").len(), 6);
}

/// Arguments are worked out once, so a function that uses its own twice, called by one
/// that does the same, takes long only as often as the bodies run.
#[test]
fn nested_functions_and_views_have_a_limit() {
    let (_dir, mut s) = session(ONE);
    ok(
        &mut s,
        "CREATE FUNCTION f0(x INTEGER) RETURNS INTEGER AS x + 1",
    );
    let mut last = 0;
    let e = loop {
        let sql = format!(
            "CREATE FUNCTION f{}(x INTEGER) RETURNS INTEGER AS f{last}(x) + 1",
            last + 1
        );
        match s.execute(&sql).pop() {
            Some(Ok(_)) => last += 1,
            Some(Err(e)) => break e.to_string(),
            None => unreachable!(),
        }
    };
    assert!(e.contains("nested too deeply"), "{e}");
    assert!((10..40).contains(&last), "{last}");
    check(&mut s, &[(&format!("f{last}(0)"), &(last + 1).to_string())]);
    ok(&mut s, "CREATE VIEW v0 AS SELECT n FROM one");
    let mut views = 0;
    let e = loop {
        // With a LIMIT, each view stays a step of its own.
        let sql = format!(
            "CREATE VIEW v{} AS SELECT n FROM v{views} LIMIT 9",
            views + 1
        );
        match s.execute(&sql).pop() {
            Some(Ok(_)) => views += 1,
            Some(Err(e)) => break e.to_string(),
            None => unreachable!(),
        }
    };
    assert!(e.contains("nested too deeply"), "{e}");
    assert!((8..20).contains(&views), "{views}");
    assert_eq!(rows(&mut s, &format!("SELECT * FROM v{views}")), ["NULL"]);
}

/// The deepest use of everything on a 1 MiB stack (a Windows main thread), in a debug
/// build.
#[test]
fn the_deepest_definitions_run_on_a_small_stack() {
    std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(|| {
            let (_dir, mut s) = session(ONE);
            let plus = |start: &str, n: usize| format!("{start}{}", " + 1".repeat(n));
            // A function as high as one can be, at the bottom of the deepest expression.
            let body = plus("x", 62);
            ok(
                &mut s,
                &format!("CREATE FUNCTION f(x INTEGER) RETURNS INTEGER AS {body}"),
            );
            check(&mut s, &[(&plus("f(0)", 126), "188")]);
            // The same through views, the innermost one with a high condition.
            let mut sql = format!("SELECT n FROM one WHERE {} = 27", plus("1", 26));
            let mut views = 0;
            while let Some(Ok(_)) = s.execute(&format!("CREATE VIEW v{views} AS {sql}")).pop() {
                sql = format!("SELECT n FROM v{views} LIMIT 9");
                views += 1;
            }
            assert!(views > 4, "{views}");
            let last = views - 1;
            let deep = format!("(SELECT COUNT(*) FROM v{last})");
            check(&mut s, &[(&plus(&deep, 120), "121")]);
            // Triggers 16 deep, the last statement with a deep expression.
            let deep = plus("new.n", 120);
            ok(
                &mut s,
                &format!(
                    "CREATE TABLE t (n INTEGER);
                     CREATE TRIGGER more AFTER INSERT ON t WHEN new.n < 1815
                       DO INSERT INTO t VALUES ({deep});
                     INSERT INTO t VALUES (0);"
                ),
            );
            assert_eq!(rows(&mut s, "SELECT MAX(n) FROM t"), ["1920"]);
        })
        .unwrap()
        .join()
        .unwrap();
}

/// REAL, JSON and VECTOR as values for `?`.
#[test]
fn parameters() {
    use rustdb_catalog::Value;
    use rustdb_execution::StatementResult::Rows;
    let (_dir, mut s) = session("CREATE TABLE t (r REAL, j JSON, v VECTOR(2))");
    let row = vec![
        Value::real(1.25).unwrap(),
        Value::json("{\"a\": 1}").unwrap(),
        Value::vector(vec![0.1, -3.0]).unwrap(),
    ];
    for r in s.execute_with("INSERT INTO t VALUES (?, ?, ?)", &row) {
        r.unwrap();
    }
    let got = s.execute_with("SELECT * FROM t WHERE r = ?", &row[..1]);
    let Some(Ok(Rows { rows: got, .. })) = got.into_iter().next() else {
        panic!()
    };
    assert_eq!(got, std::slice::from_ref(&row));
    let got = s.execute_with("SELECT L2_DISTANCE(v, ?) FROM t", &row[2..]);
    let Some(Ok(Rows { rows: got, .. })) = got.into_iter().next() else {
        panic!()
    };
    assert_eq!(got[0][0].to_string(), "0.0");
}
