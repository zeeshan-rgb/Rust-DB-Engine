//! Index keys: values turned into bytes whose plain byte order is the SQL sort order
//! (docs/phase5/INDEX_DESIGN.md §4, decision D3).
//!
//! | value   | bytes                                                                 |
//! |---------|-----------------------------------------------------------------------|
//! | NULL    | `00`                                                                  |
//! | BOOLEAN | `01`, then `00` (FALSE) or `01` (TRUE)                                |
//! | INTEGER | `01`, then 8 bytes big-endian with the sign bit flipped               |
//! | TEXT    | `01`, then the UTF-8 bytes with each `00` written as `00 FF`, then `00 00` |
//!
//! | REAL    | `01`, then 8 bytes big-endian: the number's bits, all flipped if it is negative, else only the sign bit |
//!
//! JSON and VECTOR values have no order and are never index keys. Statistics count their
//! different values by these bytes: JSON as TEXT, VECTOR as `01` and 4 bytes per number.
//!
//! NULL sorts first. TEXT sorts by its UTF-8 bytes, as the SQL engine compares it.
//! Every encoding shows where it ends, so a composite key is simply the encodings of
//! its columns one after another, and a key followed by more bytes (an index entry
//! appends the row id) still sorts by the key first.

use rustdb_common::{Error, Result};

use crate::types::{DataType, Value};

/// Largest encoded key (all columns of one index entry, without the row id).
/// Decision D6: four entries must always fit on one index page.
pub const MAX_KEY_SIZE: usize = 990;

const NULL: u8 = 0x00;
const NOT_NULL: u8 = 0x01;

/// Appends the encoding of `value` to `out`.
pub fn encode_value(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Null => out.push(NULL),
        Value::Boolean(b) => {
            out.push(NOT_NULL);
            out.push(u8::from(*b));
        }
        Value::Integer(i) => {
            out.push(NOT_NULL);
            out.extend_from_slice(&((*i as u64) ^ (1 << 63)).to_be_bytes());
        }
        Value::Real(r) => {
            out.push(NOT_NULL);
            let bits = (r + 0.0).to_bits();
            let flip = if bits >> 63 == 1 { u64::MAX } else { 1 << 63 };
            out.extend_from_slice(&(bits ^ flip).to_be_bytes());
        }
        Value::Vector(v) => {
            out.push(NOT_NULL);
            v.iter()
                .for_each(|n| out.extend_from_slice(&n.to_be_bytes()));
        }
        Value::Text(s) | Value::Json(s) => {
            out.push(NOT_NULL);
            for &b in s.as_bytes() {
                out.push(b);
                if b == 0 {
                    out.push(0xFF);
                }
            }
            out.extend_from_slice(&[0, 0]);
        }
    }
}

/// The key of `values`, the indexed columns in index order.
pub fn encode_key(values: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    for v in values {
        encode_value(v, &mut out);
    }
    out
}

/// Refuses a key longer than [`MAX_KEY_SIZE`]. `what` names the index for the message.
pub fn check_key_size(key: &[u8], what: &str) -> Result<()> {
    if key.len() > MAX_KEY_SIZE {
        return Err(Error::InvalidInput(format!(
            "the key for {what} is {} bytes; an index key can be at most {MAX_KEY_SIZE} bytes \
             (about {} bytes of TEXT in a one-column index)",
            key.len(),
            MAX_KEY_SIZE - 3
        )));
    }
    Ok(())
}

/// Reads the key at the start of `bytes`, one value per type in `types`. Returns the
/// values and how many bytes they took (an index entry has more bytes after the key).
pub fn decode_key(bytes: &[u8], types: &[DataType]) -> Result<(Vec<Value>, usize)> {
    let bad = |why: &str| Error::Corrupt(format!("index key cannot be read: {why}"));
    let mut values = Vec::with_capacity(types.len());
    let mut pos = 0;
    for &t in types {
        let tag = *bytes.get(pos).ok_or_else(|| bad("too short"))?;
        pos += 1;
        match tag {
            NULL => {
                values.push(Value::Null);
                continue;
            }
            NOT_NULL => {}
            _ => return Err(bad(&format!("unknown tag {tag:#04x}"))),
        }
        match t {
            DataType::Boolean => {
                let b = *bytes.get(pos).ok_or_else(|| bad("too short"))?;
                if b > 1 {
                    return Err(bad("boolean byte is not 0 or 1"));
                }
                values.push(Value::Boolean(b == 1));
                pos += 1;
            }
            DataType::Integer | DataType::Real => {
                let raw: [u8; 8] = bytes
                    .get(pos..pos + 8)
                    .ok_or_else(|| bad("too short"))?
                    .try_into()
                    .expect("8 bytes");
                let bits = u64::from_be_bytes(raw);
                values.push(if t == DataType::Integer {
                    Value::Integer((bits ^ (1 << 63)) as i64)
                } else {
                    let flip = if bits >> 63 == 0 { u64::MAX } else { 1 << 63 };
                    Value::real(f64::from_bits(bits ^ flip)).map_err(|_| bad("not a number"))?
                });
                pos += 8;
            }
            DataType::Vector(_) => return Err(bad("a VECTOR is never a key")),
            DataType::Text | DataType::Json => {
                let mut text = Vec::new();
                loop {
                    let b = *bytes.get(pos).ok_or_else(|| bad("text has no end mark"))?;
                    pos += 1;
                    if b != 0 {
                        text.push(b);
                        continue;
                    }
                    match bytes.get(pos) {
                        Some(0) => {
                            pos += 1;
                            break;
                        }
                        Some(0xFF) => {
                            text.push(0);
                            pos += 1;
                        }
                        _ => return Err(bad("text has a 00 byte that is not escaped")),
                    }
                }
                let text = String::from_utf8(text).map_err(|_| bad("text is not UTF-8"))?;
                values.push(Value::Text(text));
            }
        }
    }
    Ok((values, pos))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples() -> Vec<Value> {
        let mut v = vec![Value::Null, false.into(), true.into()];
        for i in [
            i64::MIN,
            i64::MIN + 1,
            -256,
            -1,
            0,
            1,
            255,
            256,
            i64::MAX - 1,
            i64::MAX,
        ] {
            v.push(i.into());
        }
        for s in [
            "", "\0", "\0\0", "a", "a\0", "a\0b", "a\u{1}", "ab", "b", "é", "\u{ff}",
        ] {
            v.push(s.into());
        }
        for r in [
            f64::MIN,
            -1.5,
            -1.0,
            -5e-324,
            0.0,
            5e-324,
            0.1,
            1.0,
            2e19,
            f64::MAX,
        ] {
            v.push(r.into());
        }
        v
    }

    #[test]
    fn documented_bytes() {
        assert_eq!(encode_key(&[Value::Null]), [0]);
        assert_eq!(encode_key(&[true.into()]), [1, 1]);
        assert_eq!(encode_key(&[0.into()]), [1, 0x80, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(
            encode_key(&[(-1).into()]),
            [1, 0x7F, 255, 255, 255, 255, 255, 255, 255]
        );
        assert_eq!(encode_key(&["a\0".into()]), [1, b'a', 0, 0xFF, 0, 0]);
        assert_eq!(encode_key(&[1.0.into()]), [1, 0xBF, 0xF0, 0, 0, 0, 0, 0, 0]);
        // There is one zero.
        assert_eq!(encode_key(&[Value::Real(-0.0)]), encode_key(&[0.0.into()]));
    }

    #[test]
    fn keys_round_trip_and_report_their_length() {
        let types = |v: &Value| v.data_type();
        for a in samples() {
            for b in samples() {
                let (ta, tb) = (types(&a), types(&b));
                // NULL fits any type; use INTEGER for it.
                let tys = [
                    ta.unwrap_or(DataType::Integer),
                    tb.unwrap_or(DataType::Integer),
                ];
                let mut key = encode_key(&[a.clone(), b.clone()]);
                let len = key.len();
                key.extend_from_slice(b"row id");
                let (back, used) = decode_key(&key, &tys).unwrap();
                assert_eq!(back, vec![a.clone(), b.clone()]);
                assert_eq!(used, len);
            }
        }
    }

    #[test]
    fn same_type_values_sort_like_their_bytes_null_first() {
        // The full check against the SQL engine's own comparison is in
        // rustdb-execution (tests/key_order.rs); this one needs no other crate.
        let s = samples();
        for a in &s {
            for b in &s {
                let same_type = a.data_type() == b.data_type();
                if !(same_type || a.is_null() || b.is_null()) {
                    continue;
                }
                let expected = match (a, b) {
                    (Value::Null, Value::Null) => std::cmp::Ordering::Equal,
                    (Value::Null, _) => std::cmp::Ordering::Less,
                    (_, Value::Null) => std::cmp::Ordering::Greater,
                    (Value::Integer(x), Value::Integer(y)) => x.cmp(y),
                    (Value::Boolean(x), Value::Boolean(y)) => x.cmp(y),
                    (Value::Real(x), Value::Real(y)) => x.total_cmp(y),
                    (Value::Text(x), Value::Text(y)) => x.as_bytes().cmp(y.as_bytes()),
                    _ => unreachable!(),
                };
                assert_eq!(
                    encode_key(std::slice::from_ref(a)).cmp(&encode_key(std::slice::from_ref(b))),
                    expected,
                    "{a} vs {b}"
                );
            }
        }
    }

    #[test]
    fn composite_keys_sort_by_first_column_first() {
        let k = |a: &str, b: i64| encode_key(&[a.into(), b.into()]);
        assert!(k("a", 99) < k("ab", 0));
        assert!(k("a", 1) < k("a", 2));
        assert!(k("a", i64::MAX) < k("a\0", i64::MIN));
        assert!(encode_key(&[Value::Null, 5.into()]) < encode_key(&["".into(), 0.into()]));
    }

    #[test]
    fn key_size_limit_is_exact() {
        // A one-column TEXT key: tag + text + end mark = text + 3 bytes.
        let at_limit = encode_key(&["x".repeat(MAX_KEY_SIZE - 3).into()]);
        assert_eq!(at_limit.len(), MAX_KEY_SIZE);
        check_key_size(&at_limit, "index t_x").unwrap();
        let over = encode_key(&["x".repeat(MAX_KEY_SIZE - 2).into()]);
        let err = check_key_size(&over, "index t_x").unwrap_err();
        assert!(err.to_string().contains("at most 990 bytes"), "{err}");
    }

    #[test]
    fn damaged_keys_are_corrupt_not_a_panic() {
        let cases: [(&[u8], DataType); 8] = [
            (&[1, 255, 240, 0, 0, 0, 0, 0, 0], DataType::Real), // infinity
            (&[1, 0, 0, 0, 0], DataType::Vector(1)),
            (&[], DataType::Integer),
            (&[2], DataType::Integer),
            (&[1, 0, 0], DataType::Integer),
            (&[1, 2], DataType::Boolean),
            (&[1, b'a', 0], DataType::Text),
            (&[1, b'a', 0, 7], DataType::Text),
        ];
        for (bytes, t) in cases {
            let err = decode_key(bytes, &[t]).unwrap_err();
            assert!(matches!(err, Error::Corrupt(_)), "{bytes:?}: {err}");
        }
        let err = decode_key(&[1, 0xC3, 0, 0], &[DataType::Text]).unwrap_err();
        assert!(err.to_string().contains("not UTF-8"), "{err}");
    }
}
