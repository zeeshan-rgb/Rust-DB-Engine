//! Model test: random INSERT, UPDATE, DELETE and SELECT statements run against the
//! engine and against a plain in-memory model of the same table, which must agree
//! after every statement: same success or failure, same rows. The database is closed
//! and reopened every few statements.
//!
//! The model is small and written separately from the engine: its own WHERE
//! evaluation (three-valued), its own sort, its own key checks.

use std::cmp::Ordering;
use std::path::PathBuf;

use rustdb_common::Error;
use rustdb_execution::{Session, StatementResult};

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
        match self {
            Pred::ALess(k) => format!("a < {k}"),
            Pred::AIsNull => "a IS NULL".into(),
            Pred::BEquals(s) => format!("b = '{s}'"),
            Pred::BLess(s) => format!("b < '{s}'"),
            Pred::C => "c".into(),
            Pred::NotC => "NOT c".into(),
            Pred::IdIn(lo, hi) => format!("id >= {lo} AND id <= {hi}"),
            Pred::And(l, r) => format!("({}) AND ({})", l.sql(), r.sql()),
            Pred::Or(l, r) => format!("({}) OR ({})", l.sql(), r.sql()),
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
    /// How often each interesting case came up, to show the test reaches them.
    seen: [u32; 5],
}

const REFUSED_INSERT: usize = 0;
const REFUSED_UPDATE: usize = 1;
const MOVED_KEY: usize = 2;
const SELECTED_ROWS: usize = 3;
const DELETED_ROWS: usize = 4;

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

fn select_all(s: &mut Session) -> Vec<Vec<String>> {
    match run(s, "SELECT * FROM t ORDER BY id").unwrap() {
        StatementResult::Rows { rows, .. } => rows
            .iter()
            .map(|r| r.iter().map(|v| v.to_string()).collect())
            .collect(),
        other => panic!("{other:?}"),
    }
}

impl Model {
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
        let (set, change): (String, Change) = match rng.below(5) {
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
            _ => {
                // Moves keys; often refused (see the key rules below).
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
        // Key rules: a new key must not be given to two rows, and must not be held by
        // any other row, changed or not (a row keeping its own key is fine).
        let refused = new_rows.iter().enumerate().any(|(n, new)| {
            new_rows[..n].iter().any(|other| other.id == new.id)
                || self
                    .rows
                    .iter()
                    .enumerate()
                    .any(|(i, r)| r.id == new.id && i != matching[n])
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
}

fn model_run(seed: u64, steps: usize) -> [u32; 5] {
    let dir = std::env::temp_dir().join(format!("rustdb-model-{}-{seed}", std::process::id()));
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
    let mut rng = Rng(seed);
    let mut model = Model {
        rows: Vec::new(),
        seen: [0; 5],
    };
    for step in 0..steps {
        match rng.below(10) {
            0..=3 => model.insert(&mut rng, &mut s),
            4..=5 => model.update(&mut rng, &mut s),
            6 => model.delete(&mut rng, &mut s),
            _ => model.select(&mut rng, &mut s),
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
        }
    }
    assert_eq!(select_all(&mut s), model.sorted_by_id());
    s.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    model.seen
}

#[test]
fn engine_agrees_with_the_model() {
    for seed in [1, 2, 3, 0x5eed, 0xdead_beef] {
        let seen = model_run(seed, 600);
        assert!(
            seen.iter().all(|&n| n >= 3),
            "seed {seed} rarely reached some cases (refused insert, refused update, \
             moved key, selected rows, deleted rows): {seen:?}"
        );
    }
}
