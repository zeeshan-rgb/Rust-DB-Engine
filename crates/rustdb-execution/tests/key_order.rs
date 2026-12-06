//! Index keys (rustdb_catalog::key) must sort exactly as the SQL engine compares
//! values (expr::compare), with NULL first as in ORDER BY ... ASC. Otherwise an index
//! scan would return rows in another order, or miss rows, compared with a table scan
//! (docs/phase5/INDEX_DESIGN.md §4).

use std::cmp::Ordering;

use rustdb_catalog::{encode_key, Value};
use rustdb_execution::compare;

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
}

fn integer(rng: &mut Rng) -> Value {
    let edges = [i64::MIN, i64::MIN + 1, -1, 0, 1, i64::MAX - 1, i64::MAX];
    match rng.below(3) {
        0 => edges[rng.below(edges.len() as u64) as usize].into(),
        1 => (rng.below(21) as i64 - 10).into(),
        _ => (rng.next() as i64).into(),
    }
}

fn text(rng: &mut Rng) -> Value {
    let chars = [
        '\0',
        '\u{1}',
        'a',
        'b',
        'B',
        'z',
        'é',
        '\u{ff}',
        '\u{10FFFF}',
    ];
    let len = rng.below(5) as usize;
    (0..len)
        .map(|_| chars[rng.below(chars.len() as u64) as usize])
        .collect::<String>()
        .into()
}

fn boolean(rng: &mut Rng) -> Value {
    (rng.below(2) == 1).into()
}

/// NULL first, then the engine's own comparison.
fn sql_order(a: &Value, b: &Value) -> Ordering {
    match (a.is_null(), b.is_null()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => compare(a, b).unwrap(),
    }
}

fn value(rng: &mut Rng, kind: u64) -> Value {
    if rng.below(8) == 0 {
        return Value::Null;
    }
    match kind {
        0 => integer(rng),
        1 => text(rng),
        _ => boolean(rng),
    }
}

#[test]
fn one_column_keys_sort_like_the_engine() {
    let mut rng = Rng(0x5EED_1234_ABCD_0001);
    for kind in 0..3 {
        for _ in 0..20_000 {
            let (a, b) = (value(&mut rng, kind), value(&mut rng, kind));
            assert_eq!(
                encode_key(std::slice::from_ref(&a)).cmp(&encode_key(std::slice::from_ref(&b))),
                sql_order(&a, &b),
                "{a} vs {b}"
            );
        }
    }
}

#[test]
fn composite_keys_sort_column_by_column() {
    let mut rng = Rng(0x5EED_1234_ABCD_0002);
    let kinds = [(0, 1), (1, 0), (1, 1), (2, 0), (0, 0)];
    for (k1, k2) in kinds {
        for _ in 0..10_000 {
            let a = [value(&mut rng, k1), value(&mut rng, k2)];
            let b = [value(&mut rng, k1), value(&mut rng, k2)];
            let expected = sql_order(&a[0], &b[0]).then_with(|| sql_order(&a[1], &b[1]));
            assert_eq!(
                encode_key(&a).cmp(&encode_key(&b)),
                expected,
                "{a:?} vs {b:?}"
            );
        }
    }
}
