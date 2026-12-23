//! Model test: random INSERT, UPDATE, DELETE and SELECT statements (also grouped:
//! GROUP BY, aggregates, HAVING; joined: INNER and LEFT joins of `t` with a second
//! table `u`; and with subqueries: IN, NOT IN, EXISTS and scalar subqueries over `u`
//! or `t` itself, correlated and not, and IN lists) run against the engine and against
//! a plain in-memory model of the same tables, which must agree after every
//! statement: same success or failure, same rows. The database is closed and reopened
//! every few statements.
//!
//! The model is small and written separately from the engine: its own WHERE
//! evaluation (three-valued), its own sort, its own key checks, its own grouping, its
//! own nested-loop join, its own IN with SQL's NULL rules.

use std::cmp::Ordering;
use std::path::PathBuf;

use rustdb_common::Error;
use rustdb_execution::{Optimizer, Session, StatementResult};

/// xorshift64*: a small, deterministic random generator (no dependency).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

/// One row of `t (id INTEGER PRIMARY KEY, a INTEGER, b TEXT, c BOOLEAN)`.
#[derive(Clone, Debug, PartialEq)]
struct Row {
    id: i64,
    a: Option<i64>,
    b: Option<String>,
    c: Option<bool>,
}

impl Row {
    fn sql(&self) -> String {
        format!(
            "({}, {}, {}, {})",
            self.id,
            self.a.map_or("NULL".into(), |a| a.to_string()),
            self.b
                .as_ref()
                .map_or("NULL".into(), |b| format!("'{}'", b.replace('\'', "''"))),
            self.c
                .map_or("NULL".into(), |c| c.to_string().to_uppercase()),
        )
    }

    /// As the engine's `Value` prints them, for comparing results.
    fn printed(&self) -> Vec<String> {
        vec![
            self.id.to_string(),
            self.a.map_or("NULL".into(), |a| a.to_string()),
            self.b
                .as_ref()
                .map_or("NULL".into(), |b| format!("'{}'", b.replace('\'', "''"))),
            self.c
                .map_or("NULL".into(), |c| c.to_string().to_uppercase()),
        ]
    }
}

/// A WHERE clause the model can evaluate, from a small family.
#[derive(Clone, Debug)]
enum Pred {
    ALess(i64),
    AIsNull,
    BEquals(String),
    BLess(String),
    C,
    NotC,
    IdIn(i64, i64),
    And(Box<Pred>, Box<Pred>),
    Or(Box<Pred>, Box<Pred>),
}

impl Pred {
    fn random(rng: &mut Rng, depth: u32) -> Pred {
        let choice = if depth == 0 {
            rng.below(7)
        } else {
            rng.below(9)
        };
        match choice {
            0 => Pred::ALess(rng.below(40) as i64 - 20),
            1 => Pred::AIsNull,
            2 => Pred::BEquals(random_text(rng)),
            3 => Pred::BLess(random_text(rng)),
            4 => Pred::C,
            5 => Pred::NotC,
            6 => {
                let lo = rng.below(60) as i64;
                Pred::IdIn(lo, lo + rng.below(30) as i64)
            }
            7 => Pred::And(
                Box::new(Pred::random(rng, depth - 1)),
                Box::new(Pred::random(rng, depth - 1)),
            ),
            _ => Pred::Or(
                Box::new(Pred::random(rng, depth - 1)),
                Box::new(Pred::random(rng, depth - 1)),
            ),
        }
    }

    fn sql(&self) -> String {
        self.sql_in("")
    }

    /// The SQL with every column name preceded by `table` (such as `t.`).
    fn sql_in(&self, t: &str) -> String {
        match self {
            Pred::ALess(k) => format!("{t}a < {k}"),
            Pred::AIsNull => format!("{t}a IS NULL"),
            Pred::BEquals(s) => format!("{t}b = '{s}'"),
            Pred::BLess(s) => format!("{t}b < '{s}'"),
            Pred::C => format!("{t}c"),
            Pred::NotC => format!("NOT {t}c"),
            Pred::IdIn(lo, hi) => format!("{t}id >= {lo} AND {t}id <= {hi}"),
            Pred::And(l, r) => format!("({}) AND ({})", l.sql_in(t), r.sql_in(t)),
            Pred::Or(l, r) => format!("({}) OR ({})", l.sql_in(t), r.sql_in(t)),
        }
    }

    /// SQL's three-valued result: None is NULL.
    fn eval(&self, row: &Row) -> Option<bool> {
        match self {
            Pred::ALess(k) => row.a.map(|a| a < *k),
            Pred::AIsNull => Some(row.a.is_none()),
            Pred::BEquals(s) => row.b.as_ref().map(|b| *b == unescape(s)),
            Pred::BLess(s) => row
                .b
                .as_ref()
                .map(|b| b.as_bytes() < unescape(s).as_bytes()),
            Pred::C => row.c,
            Pred::NotC => row.c.map(|c| !c),
            Pred::IdIn(lo, hi) => Some(row.id >= *lo && row.id <= *hi),
            Pred::And(l, r) => match (l.eval(row), r.eval(row)) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            },
            Pred::Or(l, r) => match (l.eval(row), r.eval(row)) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            },
        }
    }

    fn keeps(&self, row: &Row) -> bool {
        self.eval(row) == Some(true)
    }
}

fn random_text(rng: &mut Rng) -> String {
    const WORDS: [&str; 7] = ["ant", "bee", "Cat", "dog", "it's", "ému", ""];
    WORDS[rng.below(WORDS.len() as u64) as usize].replace('\'', "''")
}

fn unescape(s: &str) -> String {
    s.replace("''", "'")
}

fn random_row(rng: &mut Rng, id: i64) -> Row {
    Row {
        id,
        a: (!rng.chance(20)).then(|| rng.below(40) as i64 - 20),
        b: (!rng.chance(20)).then(|| unescape(&random_text(rng))),
        c: (!rng.chance(20)).then(|| rng.chance(50)),
    }
}

/// NULL is the smallest value (as in the engine).
fn cmp_opt<T: Ord>(x: &Option<T>, y: &Option<T>) -> Ordering {
    match (x, y) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(x), Some(y)) => x.cmp(y),
    }
}

/// How an UPDATE's SET changes one row, in the model.
type Change = Box<dyn Fn(&Row) -> Row>;

struct Model {
    rows: Vec<Row>,
    /// The rows of `u (id INTEGER PRIMARY KEY, k INTEGER, v TEXT)`.
    u: Vec<URow>,
    /// The next id for a new row of `u` (never reused, so inserts never clash).
    next_u: i64,
    /// How often each interesting case came up, to show the test reaches them.
    seen: [u32; 10],
}

/// One row of `u`. `k` takes values like `t.a`, `v` like `t.b`, so they match often.
#[derive(Clone, Debug)]
struct URow {
    id: i64,
    k: Option<i64>,
    v: Option<String>,
}

/// A join condition between `t` and `u`, from a small family: the first, second,
/// fourth and sixth are run as hash joins, the others as nested loops.
#[derive(Clone, Copy, Debug)]
enum On {
    KEqualsA,
    KEqualsAAndVEqualsB,
    ALessK,
    KEqualsAOrVEqualsB,
    KEqualsAAndUIdAbove(i64),
    VEqualsBAndC,
}

impl On {
    fn sql(self) -> String {
        match self {
            On::KEqualsA => "u.k = t.a".into(),
            On::KEqualsAAndVEqualsB => "u.k = t.a AND t.b = u.v".into(),
            On::ALessK => "t.a < u.k".into(),
            On::KEqualsAOrVEqualsB => "u.k = t.a OR u.v = t.b".into(),
            On::KEqualsAAndUIdAbove(n) => format!("t.a = u.k AND u.id > {n}"),
            On::VEqualsBAndC => "u.v = t.b AND t.c".into(),
        }
    }

    /// SQL's three-valued result: None is NULL.
    fn eval(self, t: &Row, u: &URow) -> Option<bool> {
        let k_eq_a = t.a.zip(u.k).map(|(a, k)| a == k);
        let v_eq_b = t.b.as_ref().zip(u.v.as_ref()).map(|(b, v)| b == v);
        let and = |x: Option<bool>, y: Option<bool>| match (x, y) {
            (Some(false), _) | (_, Some(false)) => Some(false),
            (Some(true), Some(true)) => Some(true),
            _ => None,
        };
        match self {
            On::KEqualsA => k_eq_a,
            On::KEqualsAAndVEqualsB => and(k_eq_a, v_eq_b),
            On::ALessK => t.a.zip(u.k).map(|(a, k)| a < k),
            On::KEqualsAOrVEqualsB => match (k_eq_a, v_eq_b) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            },
            On::KEqualsAAndUIdAbove(n) => and(k_eq_a, Some(u.id > n)),
            On::VEqualsBAndC => and(v_eq_b, t.c),
        }
    }
}

/// A condition on a row of `t` that holds a subquery or an IN list (Phase 4b part 3).
#[derive(Clone, Debug)]
enum Cond {
    /// `t.a [NOT] IN (SELECT k FROM u [WHERE id > n])`: not correlated.
    AInU { negated: bool, above: Option<i64> },
    /// `t.b [NOT] IN (SELECT v FROM u)`: not correlated, TEXT.
    BInU { negated: bool },
    /// `[NOT] EXISTS (SELECT 1 FROM u WHERE u.k = t.a)`: correlated.
    Exists { negated: bool },
    /// `t.a [NOT] IN (SELECT u.k FROM u WHERE u.v = t.b)`: correlated.
    AInMatchingU { negated: bool },
    /// `t.a < (SELECT MAX(u.k) FROM u WHERE u.v = t.b)`: correlated scalar.
    ABelowMax,
    /// `(SELECT COUNT(*) FROM u WHERE u.k = t.a) > 1`: correlated scalar, never NULL.
    TwoMatches,
    /// `t.a [NOT] IN (v, ...)`, with NULLs sometimes.
    AInList {
        negated: bool,
        list: Vec<Option<i64>>,
    },
    /// `t.a [NOT] IN (SELECT s.a FROM t s WHERE s.c)`: reads `t` itself.
    AInTrueT { negated: bool },
}

impl Cond {
    fn random(rng: &mut Rng, next_u: i64) -> Cond {
        let negated = rng.chance(50);
        match rng.below(8) {
            0 => Cond::AInU {
                negated,
                above: rng
                    .chance(30)
                    .then(|| rng.below(next_u.max(1) as u64) as i64),
            },
            1 => Cond::BInU { negated },
            2 => Cond::Exists { negated },
            3 => Cond::AInMatchingU { negated },
            4 => Cond::ABelowMax,
            5 => Cond::TwoMatches,
            6 => Cond::AInList {
                negated,
                list: (0..1 + rng.below(4))
                    .map(|_| (!rng.chance(20)).then(|| rng.below(40) as i64 - 20))
                    .collect(),
            },
            _ => Cond::AInTrueT { negated },
        }
    }

    fn sql(&self) -> String {
        let not = |negated: &bool| if *negated { "NOT " } else { "" };
        match self {
            Cond::AInU { negated, above } => format!(
                "t.a {}IN (SELECT k FROM u{})",
                not(negated),
                above.map_or(String::new(), |n| format!(" WHERE id > {n}"))
            ),
            Cond::BInU { negated } => format!("t.b {}IN (SELECT v FROM u)", not(negated)),
            Cond::Exists { negated } => {
                format!("{}EXISTS (SELECT 1 FROM u WHERE u.k = t.a)", not(negated))
            }
            Cond::AInMatchingU { negated } => {
                format!("t.a {}IN (SELECT u.k FROM u WHERE u.v = t.b)", not(negated))
            }
            Cond::ABelowMax => "t.a < (SELECT MAX(u.k) FROM u WHERE u.v = t.b)".into(),
            Cond::TwoMatches => "(SELECT COUNT(*) FROM u WHERE u.k = t.a) > 1".into(),
            Cond::AInList { negated, list } => format!(
                "t.a {}IN ({})",
                not(negated),
                list.iter()
                    .map(|v| int_or_null(*v))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Cond::AInTrueT { negated } => {
                format!("t.a {}IN (SELECT s.a FROM t s WHERE s.c)", not(negated))
            }
        }
    }

    /// SQL's three-valued result for row `row`, with `t` and `u` as they are now.
    fn eval(&self, row: &Row, t: &[Row], u: &[URow]) -> Option<bool> {
        match self {
            Cond::AInU { negated, above } => {
                let set: Vec<Option<i64>> = u
                    .iter()
                    .filter(|r| above.is_none_or(|n| r.id > n))
                    .map(|r| r.k)
                    .collect();
                in_model(&row.a, &set, *negated)
            }
            Cond::BInU { negated } => {
                let set: Vec<Option<String>> = u.iter().map(|r| r.v.clone()).collect();
                in_model(&row.b, &set, *negated)
            }
            Cond::Exists { negated } => {
                let found = u.iter().any(|r| r.k.is_some() && r.k == row.a);
                Some(found != *negated)
            }
            Cond::AInMatchingU { negated } => {
                let set: Vec<Option<i64>> = u
                    .iter()
                    .filter(|r| r.v.is_some() && r.v == row.b)
                    .map(|r| r.k)
                    .collect();
                in_model(&row.a, &set, *negated)
            }
            Cond::ABelowMax => {
                let max = u
                    .iter()
                    .filter(|r| r.v.is_some() && r.v == row.b)
                    .filter_map(|r| r.k)
                    .max();
                row.a.zip(max).map(|(a, m)| a < m)
            }
            Cond::TwoMatches => {
                let n = u.iter().filter(|r| r.k.is_some() && r.k == row.a).count();
                Some(n > 1)
            }
            Cond::AInList { negated, list } => in_model(&row.a, list, *negated),
            Cond::AInTrueT { negated } => {
                let set: Vec<Option<i64>> = t
                    .iter()
                    .filter(|r| r.c == Some(true))
                    .map(|r| r.a)
                    .collect();
                in_model(&row.a, &set, *negated)
            }
        }
    }
}

/// `x [NOT] IN (set)` with SQL's NULL rules: TRUE if a value equals `x`; else FALSE
/// for an empty set; else NULL if `x` or a value is NULL; else FALSE.
fn in_model<T: PartialEq>(x: &Option<T>, set: &[Option<T>], negated: bool) -> Option<bool> {
    let found = x
        .as_ref()
        .is_some_and(|x| set.iter().any(|v| v.as_ref() == Some(x)));
    let result = if found {
        Some(true)
    } else if set.is_empty() {
        Some(false)
    } else if x.is_none() || set.iter().any(Option::is_none) {
        None
    } else {
        Some(false)
    };
    result.map(|b| b != negated)
}

fn text_or_null(v: &Option<String>) -> String {
    v.as_ref()
        .map_or("NULL".into(), |v| format!("'{}'", v.replace('\'', "''")))
}

const REFUSED_INSERT: usize = 0;
const REFUSED_UPDATE: usize = 1;
const MOVED_KEY: usize = 2;
const SELECTED_ROWS: usize = 3;
const DELETED_ROWS: usize = 4;
const GROUPED_ROWS: usize = 5;
const JOINED_ROWS: usize = 6;
const PADDED_ROWS: usize = 7;
const SUBQUERY_ROWS: usize = 8;
const SUBQUERY_NULLS: usize = 9;

/// How the engine's result compares with what the model expects.
fn check_ok(result: &Result<StatementResult, Error>, sql: &str) -> StatementResult {
    match result {
        Ok(r) => r.clone(),
        Err(e) => panic!("{sql}\nfailed in the engine but not in the model: {e}"),
    }
}

fn check_constraint(result: &Result<StatementResult, Error>, sql: &str) {
    match result {
        Err(Error::Constraint(_)) => {}
        other => panic!("{sql}\nmodel expects a constraint error, engine gave {other:?}"),
    }
}

fn run(s: &mut Session, sql: &str) -> Result<StatementResult, Error> {
    let mut results = s.execute(sql);
    assert_eq!(results.len(), 1, "{sql}");
    results.pop().unwrap()
}

/// How the statements of a run are planned (Phase 8).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Plans {
    /// As in Phase 7.
    Off,
    /// By rules: the tables have no statistics.
    Rules,
    /// By cost, with ANALYZE every 100 steps, so mostly with old statistics.
    Cost,
    /// Anything possible, drawn at random.
    Random,
}

fn select_all(s: &mut Session) -> Vec<Vec<String>> {
    select_rows(s, "SELECT * FROM t ORDER BY id")
}

fn select_rows(s: &mut Session, sql: &str) -> Vec<Vec<String>> {
    match run(s, sql).unwrap() {
        StatementResult::Rows { rows, .. } => rows
            .iter()
            .map(|r| r.iter().map(|v| v.to_string()).collect())
            .collect(),
        other => panic!("{other:?}"),
    }
}

impl Model {
    /// `u`'s rows, by id, as `SELECT * FROM u ORDER BY id` prints them.
    fn u_by_id(&self) -> Vec<Vec<String>> {
        let mut rows = self.u.clone();
        rows.sort_by_key(|r| r.id);
        rows.iter()
            .map(|r| vec![r.id.to_string(), int_or_null(r.k), text_or_null(&r.v)])
            .collect()
    }

    /// Adds a few rows to `u`, or deletes some.
    fn change_u(&mut self, rng: &mut Rng, s: &mut Session) {
        if rng.chance(70) {
            let count = 1 + rng.below(3);
            let rows: Vec<URow> = (0..count)
                .map(|_| {
                    self.next_u += 1;
                    URow {
                        id: self.next_u,
                        k: (!rng.chance(20)).then(|| rng.below(40) as i64 - 20),
                        v: (!rng.chance(20)).then(|| unescape(&random_text(rng))),
                    }
                })
                .collect();
            let values: Vec<String> = rows
                .iter()
                .map(|r| format!("({}, {}, {})", r.id, int_or_null(r.k), text_or_null(&r.v)))
                .collect();
            let sql = format!("INSERT INTO u VALUES {}", values.join(", "));
            let r = check_ok(&run(s, &sql), &sql);
            assert_eq!(r, StatementResult::Affected { count }, "{sql}");
            self.u.extend(rows);
        } else {
            let k = rng.below(40) as i64 - 20;
            let sql = format!("DELETE FROM u WHERE k < {k}");
            let r = check_ok(&run(s, &sql), &sql);
            let before = self.u.len();
            self.u.retain(|r| !r.k.is_some_and(|rk| rk < k));
            let count = (before - self.u.len()) as u64;
            assert_eq!(r, StatementResult::Affected { count }, "{sql}");
        }
    }

    /// `t` joined with `u` (INNER or LEFT) on a random condition, with a random WHERE
    /// on `t`'s columns. ORDER BY t.id, u.id fixes the order: a padded row has a NULL
    /// u.id and is the only row of its t.id.
    fn join_select(&mut self, rng: &mut Rng, s: &mut Session) {
        let on = match rng.below(6) {
            0 => On::KEqualsA,
            1 => On::KEqualsAAndVEqualsB,
            2 => On::ALessK,
            3 => On::KEqualsAOrVEqualsB,
            4 => On::KEqualsAAndUIdAbove(rng.below(self.next_u.max(1) as u64) as i64),
            _ => On::VEqualsBAndC,
        };
        let left = rng.chance(50);
        let pred = rng.chance(60).then(|| Pred::random(rng, 1));
        let limit = rng.chance(25).then(|| rng.below(10));
        let mut sql = format!(
            "SELECT t.id, t.a, t.b, u.id, u.k, u.v FROM t {} u ON {}",
            if left { "LEFT JOIN" } else { "JOIN" },
            on.sql()
        );
        if let Some(pred) = &pred {
            sql.push_str(&format!(" WHERE {}", pred.sql_in("t.")));
        }
        sql.push_str(" ORDER BY t.id, u.id");
        if let Some(limit) = limit {
            sql.push_str(&format!(" LIMIT {limit}"));
        }

        // The model's nested loops; WHERE reads only t's columns, so it can run first.
        let mut t_rows: Vec<&Row> = self
            .rows
            .iter()
            .filter(|r| pred.as_ref().is_none_or(|p| p.keeps(r)))
            .collect();
        t_rows.sort_by_key(|r| r.id);
        let mut u_rows: Vec<&URow> = self.u.iter().collect();
        u_rows.sort_by_key(|r| r.id);
        let mut expected: Vec<Vec<String>> = Vec::new();
        let mut padded = false;
        for t in t_rows {
            let left_part = vec![t.id.to_string(), int_or_null(t.a), text_or_null(&t.b)];
            let mut matched = false;
            for u in &u_rows {
                if on.eval(t, u) == Some(true) {
                    matched = true;
                    let mut row = left_part.clone();
                    row.extend([u.id.to_string(), int_or_null(u.k), text_or_null(&u.v)]);
                    expected.push(row);
                }
            }
            if left && !matched {
                padded = true;
                let mut row = left_part;
                row.extend(["NULL".to_string(), "NULL".into(), "NULL".into()]);
                expected.push(row);
            }
        }
        if let Some(limit) = limit {
            expected.truncate(limit as usize);
        }
        let actual = select_rows(s, &sql);
        assert_eq!(actual, expected, "{sql}");
        if !actual.is_empty() {
            self.seen[JOINED_ROWS] += 1;
        }
        if padded && !actual.is_empty() {
            self.seen[PADDED_ROWS] += 1;
        }
    }

    /// A SELECT of `t` whose WHERE holds a subquery or an IN list, and maybe a plain
    /// condition too.
    fn subquery_select(&mut self, rng: &mut Rng, s: &mut Session) {
        let cond = Cond::random(rng, self.next_u);
        let pred = rng.chance(40).then(|| Pred::random(rng, 1));
        let mut sql = format!("SELECT t.id, t.a FROM t WHERE ({})", cond.sql());
        if let Some(pred) = &pred {
            sql.push_str(&format!(" AND ({})", pred.sql_in("t.")));
        }
        sql.push_str(" ORDER BY t.id");
        let mut rows: Vec<&Row> = self
            .rows
            .iter()
            .filter(|r| cond.eval(r, &self.rows, &self.u) == Some(true))
            .filter(|r| pred.as_ref().is_none_or(|p| p.keeps(r)))
            .collect();
        rows.sort_by_key(|r| r.id);
        let expected: Vec<Vec<String>> = rows
            .iter()
            .map(|r| vec![r.id.to_string(), int_or_null(r.a)])
            .collect();
        let actual = select_rows(s, &sql);
        assert_eq!(actual, expected, "{sql}");
        if !actual.is_empty() {
            self.seen[SUBQUERY_ROWS] += 1;
        }
    }

    /// `UPDATE t SET c = (condition)`: every new value is worked out from the table as
    /// it was, also when the condition reads `t` itself.
    fn subquery_update(&mut self, rng: &mut Rng, s: &mut Session) {
        let cond = Cond::random(rng, self.next_u);
        let pred = rng.chance(50).then(|| Pred::random(rng, 1));
        let mut sql = format!("UPDATE t SET c = ({})", cond.sql());
        if let Some(pred) = &pred {
            sql.push_str(&format!(" WHERE {}", pred.sql()));
        }
        let old = self.rows.clone();
        let mut count = 0;
        let mut nulls = false;
        for row in self.rows.iter_mut() {
            if pred.as_ref().is_none_or(|p| p.keeps(row)) {
                row.c = cond.eval(row, &old, &self.u);
                nulls |= row.c.is_none();
                count += 1;
            }
        }
        let r = check_ok(&run(s, &sql), &sql);
        assert_eq!(r, StatementResult::Affected { count }, "{sql}");
        assert_eq!(select_all(s), self.sorted_by_id(), "{sql}");
        if nulls {
            self.seen[SUBQUERY_NULLS] += 1;
        }
    }

    fn sorted_by_id(&self) -> Vec<Vec<String>> {
        let mut rows = self.rows.clone();
        rows.sort_by_key(|r| r.id);
        rows.iter().map(Row::printed).collect()
    }

    fn insert(&mut self, rng: &mut Rng, s: &mut Session) {
        let count = 1 + rng.below(4);
        let rows: Vec<Row> = (0..count)
            .map(|_| {
                let id = rng.below(120) as i64;
                random_row(rng, id)
            })
            .collect();
        let values: Vec<String> = rows.iter().map(Row::sql).collect();
        let sql = format!("INSERT INTO t VALUES {}", values.join(", "));
        let result = run(s, &sql);
        let clash = rows.iter().enumerate().any(|(i, row)| {
            self.rows.iter().any(|r| r.id == row.id) || rows[..i].iter().any(|r| r.id == row.id)
        });
        if clash {
            self.seen[REFUSED_INSERT] += 1;
            check_constraint(&result, &sql);
        } else {
            let r = check_ok(&result, &sql);
            assert_eq!(r, StatementResult::Affected { count }, "{sql}");
            self.rows.extend(rows);
        }
    }

    fn update(&mut self, rng: &mut Rng, s: &mut Session) {
        let pred = Pred::random(rng, 2);
        let (set, change): (String, Change) = match rng.below(6) {
            0 => {
                let k = rng.below(9) as i64 - 4;
                (
                    format!("a = a + {k}"),
                    Box::new(move |r: &Row| Row {
                        a: r.a.map(|a| a + k),
                        ..r.clone()
                    }),
                )
            }
            1 => {
                let text = random_text(rng);
                let value = unescape(&text);
                (
                    format!("b = '{text}'"),
                    Box::new(move |r: &Row| Row {
                        b: Some(value.clone()),
                        ..r.clone()
                    }),
                )
            }
            2 => (
                "c = NOT c, a = NULL".into(),
                Box::new(|r: &Row| Row {
                    c: r.c.map(|c| !c),
                    a: None,
                    ..r.clone()
                }),
            ),
            3 => (
                "b = b, c = a > 0".into(),
                Box::new(|r: &Row| Row {
                    c: r.a.map(|a| a > 0),
                    ..r.clone()
                }),
            ),
            4 => {
                // One key for every matching row: refused unless at most one row
                // matches and no other row has the key.
                let k = rng.below(40) as i64;
                (
                    format!("id = {k}"),
                    Box::new(move |r: &Row| Row { id: k, ..r.clone() }),
                )
            }
            _ => {
                // Moves keys; refused when a key lands on a row the UPDATE does not
                // change (see the key rules below).
                let k = [1, -1, 5, 200][rng.below(4) as usize];
                (
                    format!("id = id + {k}"),
                    Box::new(move |r: &Row| Row {
                        id: r.id + k,
                        ..r.clone()
                    }),
                )
            }
        };
        let sql = format!("UPDATE t SET {set} WHERE {}", pred.sql());
        let result = run(s, &sql);
        let matching: Vec<usize> = (0..self.rows.len())
            .filter(|&i| pred.keeps(&self.rows[i]))
            .collect();
        let new_rows: Vec<Row> = matching.iter().map(|&i| change(&self.rows[i])).collect();
        // Key rules (Phase 7 D7): keys must be unique after the whole UPDATE. A new
        // key must not be given to two rows, nor be held by a row the UPDATE does not
        // change; a key a changed row gives up is free for another changed row.
        let refused = new_rows.iter().enumerate().any(|(n, new)| {
            new_rows[..n].iter().any(|other| other.id == new.id)
                || self
                    .rows
                    .iter()
                    .enumerate()
                    .any(|(i, r)| r.id == new.id && !matching.contains(&i))
        });
        if refused {
            self.seen[REFUSED_UPDATE] += 1;
            check_constraint(&result, &sql);
        } else {
            let r = check_ok(&result, &sql);
            assert_eq!(
                r,
                StatementResult::Affected {
                    count: matching.len() as u64
                },
                "{sql}"
            );
            if set.starts_with("id") && !matching.is_empty() {
                self.seen[MOVED_KEY] += 1;
            }
            for (&i, new) in matching.iter().zip(new_rows) {
                self.rows[i] = new;
            }
        }
    }

    fn delete(&mut self, rng: &mut Rng, s: &mut Session) {
        let pred = Pred::random(rng, 1);
        let sql = format!("DELETE FROM t WHERE {}", pred.sql());
        let r = check_ok(&run(s, &sql), &sql);
        let before = self.rows.len();
        self.rows.retain(|r| !pred.keeps(r));
        let count = (before - self.rows.len()) as u64;
        if count > 0 {
            self.seen[DELETED_ROWS] += 1;
        }
        assert_eq!(r, StatementResult::Affected { count }, "{sql}");
    }

    fn select(&mut self, rng: &mut Rng, s: &mut Session) {
        let pred = Pred::random(rng, 2);
        // ORDER BY keys end with id, so the order is fully determined.
        let (order, keys): (&str, fn(&Row, &Row) -> Ordering) = match rng.below(5) {
            0 => ("id", |x, y| x.id.cmp(&y.id)),
            1 => ("a, id", |x, y| cmp_opt(&x.a, &y.a).then(x.id.cmp(&y.id))),
            2 => ("a DESC, id DESC", |x, y| {
                cmp_opt(&y.a, &x.a).then(y.id.cmp(&x.id))
            }),
            3 => ("b, c DESC, id", |x, y| {
                cmp_opt(
                    &x.b.as_ref().map(|b| b.as_bytes()),
                    &y.b.as_ref().map(|b| b.as_bytes()),
                )
                .then(cmp_opt(&y.c, &x.c))
                .then(x.id.cmp(&y.id))
            }),
            _ => ("c, a DESC, id", |x, y| {
                cmp_opt(&x.c, &y.c)
                    .then(cmp_opt(&y.a, &x.a))
                    .then(x.id.cmp(&y.id))
            }),
        };
        let limit = rng.chance(50).then(|| rng.below(12));
        let mut sql = format!("SELECT * FROM t WHERE {} ORDER BY {order}", pred.sql());
        if let Some(limit) = limit {
            sql.push_str(&format!(" LIMIT {limit}"));
        }
        let mut expected: Vec<Row> = self
            .rows
            .iter()
            .filter(|r| pred.keeps(r))
            .cloned()
            .collect();
        expected.sort_by(keys);
        if let Some(limit) = limit {
            expected.truncate(limit as usize);
        }
        let expected: Vec<Vec<String>> = expected.iter().map(Row::printed).collect();
        match check_ok(&run(s, &sql), &sql) {
            StatementResult::Rows { rows, .. } => {
                let actual: Vec<Vec<String>> = rows
                    .iter()
                    .map(|r| r.iter().map(|v| v.to_string()).collect())
                    .collect();
                assert_eq!(actual, expected, "{sql}");
                if !actual.is_empty() {
                    self.seen[SELECTED_ROWS] += 1;
                }
            }
            other => panic!("{sql}: {other:?}"),
        }
    }

    /// A grouped SELECT: random WHERE, GROUP BY (none, a, b, c or b and c), every
    /// aggregate, sometimes HAVING and LIMIT. ORDER BY the GROUP BY columns fixes the
    /// order, since each group has its own key.
    fn group_select(&mut self, rng: &mut Rng, s: &mut Session) {
        let pred = Pred::random(rng, 1);
        let (by_a, by_b, by_c) = match rng.below(5) {
            0 => (false, false, false),
            1 => (true, false, false),
            2 => (false, true, false),
            3 => (false, false, true),
            _ => (false, true, true),
        };
        let keys: Vec<&str> = [(by_a, "a"), (by_b, "b"), (by_c, "c")]
            .into_iter()
            .filter_map(|(on, name)| on.then_some(name))
            .collect();
        let having = match rng.below(3) {
            0 => None,
            1 => Some(Having::CountAbove(rng.below(3) as i64)),
            _ => Some(Having::SumBelow(rng.below(40) as i64 - 20)),
        };
        let limit = rng.chance(30).then(|| rng.below(5));

        let mut list: Vec<&str> = keys.clone();
        list.extend(AGGREGATES);
        let mut sql = format!("SELECT {} FROM t WHERE {}", list.join(", "), pred.sql());
        if !keys.is_empty() {
            sql.push_str(&format!(" GROUP BY {}", keys.join(", ")));
        }
        if let Some(h) = &having {
            sql.push_str(&match h {
                Having::CountAbove(k) => format!(" HAVING COUNT(*) > {k}"),
                Having::SumBelow(k) => format!(" HAVING SUM(a) < {k}"),
            });
        }
        if !keys.is_empty() {
            sql.push_str(&format!(" ORDER BY {}", keys.join(", ")));
        }
        if let Some(limit) = limit {
            sql.push_str(&format!(" LIMIT {limit}"));
        }

        // The model: a group's key holds only the GROUP BY columns (others None, so
        // equal everywhere); NULL keys are equal to each other here, as in GROUP BY.
        let mut groups: Vec<(Row, Vec<&Row>)> = Vec::new();
        for row in self.rows.iter().filter(|r| pred.keeps(r)) {
            let key = Row {
                id: 0,
                a: if by_a { row.a } else { None },
                b: if by_b { row.b.clone() } else { None },
                c: if by_c { row.c } else { None },
            };
            match groups.iter_mut().find(|(k, _)| *k == key) {
                Some((_, members)) => members.push(row),
                None => groups.push((key, vec![row])),
            }
        }
        // Without GROUP BY there is always one group, even with no rows.
        if keys.is_empty() && groups.is_empty() {
            let none = Row {
                id: 0,
                a: None,
                b: None,
                c: None,
            };
            groups.push((none, Vec::new()));
        }
        groups.sort_by(|(x, _), (y, _)| {
            cmp_opt(&x.a, &y.a)
                .then(cmp_opt(
                    &x.b.as_ref().map(|b| b.as_bytes()),
                    &y.b.as_ref().map(|b| b.as_bytes()),
                ))
                .then(cmp_opt(&x.c, &y.c))
        });
        let mut expected = Vec::new();
        for (key, members) in &groups {
            let a_values: Vec<i64> = members.iter().filter_map(|r| r.a).collect();
            let sum = (!a_values.is_empty()).then(|| a_values.iter().sum::<i64>());
            let kept = match &having {
                None => true,
                Some(Having::CountAbove(k)) => members.len() as i64 > *k,
                Some(Having::SumBelow(k)) => sum.is_some_and(|s| s < *k),
            };
            if !kept {
                continue;
            }
            let printed = key.printed();
            let mut out: Vec<String> = Vec::new();
            for (on, i) in [(by_a, 1), (by_b, 2), (by_c, 3)] {
                if on {
                    out.push(printed[i].clone());
                }
            }
            let min_b = members
                .iter()
                .filter_map(|r| r.b.as_ref())
                .min_by(|x, y| x.as_bytes().cmp(y.as_bytes()));
            let max_c = members.iter().filter_map(|r| r.c).max();
            out.extend([
                members.len().to_string(),
                a_values.len().to_string(),
                int_or_null(sum),
                int_or_null(a_values.iter().min().copied()),
                int_or_null(a_values.iter().max().copied()),
                min_b.map_or("NULL".into(), |b| format!("'{}'", b.replace('\'', "''"))),
                max_c.map_or("NULL".into(), |c| c.to_string().to_uppercase()),
            ]);
            expected.push(out);
        }
        if let Some(limit) = limit {
            expected.truncate(limit as usize);
        }
        match check_ok(&run(s, &sql), &sql) {
            StatementResult::Rows { rows, .. } => {
                let actual: Vec<Vec<String>> = rows
                    .iter()
                    .map(|r| r.iter().map(|v| v.to_string()).collect())
                    .collect();
                assert_eq!(actual, expected, "{sql}");
                if actual.len() >= 2 {
                    self.seen[GROUPED_ROWS] += 1;
                }
            }
            other => panic!("{sql}: {other:?}"),
        }
    }
}

/// Every grouped SELECT computes all of these, after the GROUP BY columns.
const AGGREGATES: [&str; 7] = [
    "COUNT(*)", "COUNT(a)", "SUM(a)", "MIN(a)", "MAX(a)", "MIN(b)", "MAX(c)",
];

enum Having {
    CountAbove(i64),
    SumBelow(i64),
}

fn int_or_null(v: Option<i64>) -> String {
    v.map_or("NULL".into(), |v| v.to_string())
}

/// With `indexed`, `t` and `u` also have secondary indexes on the columns the
/// statements compare. The model does not know: no answer may change.
fn model_run(seed: u64, steps: usize, indexed: bool, plans: Plans) -> [u32; 10] {
    let dir = std::env::temp_dir().join(format!(
        "rustdb-model-{}-{seed}-{indexed}-{plans:?}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file: PathBuf = dir.join("model.rdb");
    let mut s = Session::new();
    s.open(&file).unwrap();
    run(
        &mut s,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b TEXT, c BOOLEAN)",
    )
    .unwrap();
    run(
        &mut s,
        "CREATE TABLE u (id INTEGER PRIMARY KEY, k INTEGER, v TEXT)",
    )
    .unwrap();
    if indexed {
        for sql in [
            "CREATE INDEX t_ab ON t (a, b)",
            "CREATE INDEX t_ba ON t (b, a)",
            "CREATE INDEX t_c ON t (c, id)",
            "CREATE INDEX u_k ON u (k)",
            "CREATE UNIQUE INDEX u_v ON u (v, id)",
        ] {
            run(&mut s, sql).unwrap();
        }
    }
    let mut rng = Rng(seed);
    let mut model = Model {
        rows: Vec::new(),
        u: Vec::new(),
        next_u: 0,
        seen: [0; 10],
    };
    s.set_optimizer(match plans {
        Plans::Off => Optimizer::Off,
        Plans::Random => Optimizer::random(seed),
        Plans::Rules | Plans::Cost => Optimizer::Auto,
    });
    for step in 0..steps {
        if plans == Plans::Cost && step % 100 == 20 {
            run(&mut s, "ANALYZE").unwrap();
        }
        match rng.below(14) {
            0..=3 => model.insert(&mut rng, &mut s),
            4..=5 => model.update(&mut rng, &mut s),
            6 => model.delete(&mut rng, &mut s),
            7..=8 => model.select(&mut rng, &mut s),
            9 => model.group_select(&mut rng, &mut s),
            10 => model.change_u(&mut rng, &mut s),
            11 => model.join_select(&mut rng, &mut s),
            12 => model.subquery_select(&mut rng, &mut s),
            _ => model.subquery_update(&mut rng, &mut s),
        }
        if step % 50 == 49 {
            // Restart: everything must come back from the file.
            s.close().unwrap();
            s.open(&file).unwrap();
        }
        if step % 25 == 24 {
            assert_eq!(
                select_all(&mut s),
                model.sorted_by_id(),
                "seed {seed}, step {step}"
            );
            assert_eq!(
                select_rows(&mut s, "SELECT * FROM u ORDER BY id"),
                model.u_by_id(),
                "seed {seed}, step {step}"
            );
        }
    }
    assert_eq!(select_all(&mut s), model.sorted_by_id());
    s.check_tables().unwrap();
    s.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    model.seen
}

/// Each way of planning is a test of its own, so that they run at the same time.
fn agrees(plans: Plans) {
    for (seed, indexed) in [1, 2, 3, 0x5eed, 0xdead_beef]
        .into_iter()
        .flat_map(|seed| [(seed, false), (seed, true)])
    {
        let seen = model_run(seed, 800, indexed, plans);
        assert!(
            seen.iter().all(|&n| n >= 3),
            "seed {seed} rarely reached some cases (refused insert, refused update, \
             moved key, selected rows, deleted rows, grouped rows, joined rows, padded \
             rows, rows chosen by a subquery, NULLs set by a subquery): {seen:?}"
        );
    }
}

#[test]
fn engine_agrees_with_the_model_optimizer_off() {
    agrees(Plans::Off);
}

#[test]
fn engine_agrees_with_the_model_without_statistics() {
    agrees(Plans::Rules);
}

#[test]
fn engine_agrees_with_the_model_with_statistics() {
    agrees(Plans::Cost);
}

#[test]
fn engine_agrees_with_the_model_random_plans() {
    agrees(Plans::Random);
}
