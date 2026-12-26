//! Row format: how a row is stored as bytes inside a page.
//!
//! ```text
//! | column count u16 | null bitmap ceil(n/8) bytes | values of non-null columns |
//! ```
//!
//! Bit `i` of the bitmap (byte `i / 8`, bit `i % 8`, least significant first) is 1 if
//! column `i` is NULL. INTEGER: 8 bytes little-endian. BOOLEAN: 1 byte, 0 or 1.
//! TEXT: u32 little-endian length, then UTF-8 bytes. REAL: the 8 bytes of an IEEE 754
//! number, little-endian. JSON: as TEXT. VECTOR(n): n numbers of 4 bytes, little-endian.

use rustdb_common::{Error, Result};

use crate::types::{DataType, Row, Value, MAX_COLUMNS};

/// Encodes a row. The caller checks the row against the schema first.
pub fn encode_row(values: &[Value]) -> Result<Vec<u8>> {
    if values.len() > MAX_COLUMNS {
        return Err(Error::InvalidInput(format!(
            "a row can have at most {MAX_COLUMNS} values, not {}",
            values.len()
        )));
    }
    let n = values.len();
    let mut out = Vec::with_capacity(2 + n.div_ceil(8) + n * 8);
    out.extend_from_slice(&(n as u16).to_le_bytes());
    let bitmap_at = out.len();
    out.resize(bitmap_at + n.div_ceil(8), 0);
    for (i, value) in values.iter().enumerate() {
        match value {
            Value::Null => out[bitmap_at + i / 8] |= 1 << (i % 8),
            Value::Integer(v) => out.extend_from_slice(&v.to_le_bytes()),
            Value::Boolean(v) => out.push(*v as u8),
            Value::Real(v) => out.extend_from_slice(&v.to_le_bytes()),
            Value::Vector(v) => v
                .iter()
                .for_each(|n| out.extend_from_slice(&n.to_le_bytes())),
            Value::Text(v) | Value::Json(v) => {
                let len = u32::try_from(v.len())
                    .map_err(|_| Error::InvalidInput("TEXT value longer than 4 GiB".into()))?;
                out.extend_from_slice(&len.to_le_bytes());
                out.extend_from_slice(v.as_bytes());
            }
        }
    }
    Ok(out)
}

/// Decodes a row stored for columns of `types`.
///
/// A row with fewer columns than `types` reads the missing ones as NULL (for a future
/// `ALTER TABLE ADD COLUMN`). Every other mismatch is a `Corrupt` error.
pub fn decode_row(bytes: &[u8], types: &[DataType]) -> Result<Row> {
    let mut r = Reader { buf: bytes, pos: 0 };
    let count = u16::from_le_bytes(r.array()?) as usize;
    if count > types.len() {
        return Err(corrupt(format!(
            "row has {count} columns but the table has {}",
            types.len()
        )));
    }
    let bitmap = r.take(count.div_ceil(8))?;
    for bit in count..bitmap.len() * 8 {
        if bitmap[bit / 8] & (1 << (bit % 8)) != 0 {
            return Err(corrupt("unused bits in the null bitmap are set".into()));
        }
    }
    let mut row = Vec::with_capacity(types.len());
    for (i, data_type) in types.iter().enumerate() {
        if i >= count || bitmap[i / 8] & (1 << (i % 8)) != 0 {
            row.push(Value::Null);
            continue;
        }
        row.push(r.value(*data_type)?);
    }
    if r.pos != bytes.len() {
        return Err(corrupt(format!(
            "{} unexpected bytes after the last value",
            bytes.len() - r.pos
        )));
    }
    Ok(row)
}

/// Decodes only column `index` of a row stored for columns of `types`, skipping the
/// values before it. Used by scans that compare one column (the primary key check).
/// Checks only what it reads; [`decode_row`] checks the whole row.
pub fn decode_column(bytes: &[u8], types: &[DataType], index: usize) -> Result<Value> {
    if index >= types.len() {
        return Err(Error::InvalidInput(format!(
            "column {index} does not exist; the table has {} columns",
            types.len()
        )));
    }
    let mut r = Reader { buf: bytes, pos: 0 };
    let count = u16::from_le_bytes(r.array()?) as usize;
    if count > types.len() {
        return Err(corrupt(format!(
            "row has {count} columns but the table has {}",
            types.len()
        )));
    }
    if index >= count {
        return Ok(Value::Null); // stored before the column was added
    }
    let bitmap = r.take(count.div_ceil(8))?;
    let is_null = |i: usize| bitmap[i / 8] & (1 << (i % 8)) != 0;
    for (i, data_type) in types.iter().enumerate().take(index) {
        if is_null(i) {
            continue;
        }
        let len = match data_type {
            DataType::Integer | DataType::Real => 8,
            DataType::Boolean => 1,
            DataType::Vector(n) => usize::from(*n) * 4,
            DataType::Text | DataType::Json => u32::from_le_bytes(r.array()?) as usize,
        };
        r.take(len)?;
    }
    if is_null(index) {
        return Ok(Value::Null);
    }
    r.value(types[index])
}

fn corrupt(msg: String) -> Error {
    Error::Corrupt(format!("row: {msg}"))
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|&end| end <= self.buf.len())
            .ok_or_else(|| corrupt("record ends in the middle of a value".into()))?;
        let out = &self.buf[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn text(&mut self) -> Result<String> {
        let len = u32::from_le_bytes(self.array()?) as usize;
        let text = std::str::from_utf8(self.take(len)?)
            .map_err(|_| corrupt("TEXT value is not valid UTF-8".into()))?;
        Ok(text.to_string())
    }

    /// The next value, which is not NULL.
    fn value(&mut self, data_type: DataType) -> Result<Value> {
        Ok(match data_type {
            DataType::Integer => Value::Integer(i64::from_le_bytes(self.array()?)),
            DataType::Real => {
                let r = f64::from_le_bytes(self.array()?);
                if !r.is_finite() {
                    return Err(corrupt(format!("REAL value is {r}")));
                }
                Value::Real(r)
            }
            DataType::Boolean => match self.array::<1>()?[0] {
                0 => Value::Boolean(false),
                1 => Value::Boolean(true),
                other => return Err(corrupt(format!("BOOLEAN byte is {other}"))),
            },
            DataType::Text => Value::Text(self.text()?),
            DataType::Json => Value::Json(self.text()?),
            DataType::Vector(n) => {
                let bytes = self.take(usize::from(n) * 4)?;
                let v: Vec<f32> = bytes
                    .as_chunks()
                    .0
                    .iter()
                    .map(|b| f32::from_le_bytes(*b))
                    .collect();
                if v.iter().any(|n| !n.is_finite()) {
                    return Err(corrupt("a number in a VECTOR is not finite".into()));
                }
                Value::Vector(v)
            }
        })
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut out = [0u8; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use DataType::*;

    fn round_trip(values: Vec<Value>, types: &[DataType]) {
        let bytes = encode_row(&values).unwrap();
        assert_eq!(decode_row(&bytes, types).unwrap(), values);
    }

    #[test]
    fn every_type_round_trips() {
        round_trip(
            vec![
                Value::Integer(i64::MIN),
                Value::Integer(i64::MAX),
                Value::Integer(0),
                "".into(),
                "hÃ©llo âœ“".into(),
                true.into(),
                false.into(),
            ],
            &[Integer, Integer, Integer, Text, Text, Boolean, Boolean],
        );
    }

    #[test]
    fn the_types_of_phase_13_round_trip_and_are_skipped_right() {
        let types = [Real, Json, Vector(3), Real, Integer];
        let row = vec![
            Value::Real(-1.5e300),
            Value::json("{\"b\": [1, 2.0], \"a\": null}").unwrap(),
            Value::vector(vec![1.0, -0.5, 3e30]).unwrap(),
            Value::Real(0.0),
            7.into(),
        ];
        round_trip(row.clone(), &types);
        let bytes = encode_row(&row).unwrap();
        for (i, value) in row.iter().enumerate() {
            assert_eq!(&decode_column(&bytes, &types, i).unwrap(), value);
        }
        // Real, then JSON "{}", then a vector: numbers that are not finite are damage.
        for (at, value) in [
            (3, f64::NAN.to_le_bytes().to_vec()),
            (11, f32::INFINITY.to_le_bytes().to_vec()),
        ] {
            let mut bad = encode_row(&[1.5.into(), Value::Vector(vec![1.0])]).unwrap();
            bad[at..at + value.len()].copy_from_slice(&value);
            let err = decode_row(&bad, &[Real, Vector(1)]).unwrap_err();
            assert!(matches!(err, Error::Corrupt(_)), "{err}");
        }
    }

    #[test]
    fn null_in_every_position() {
        let types = [
            Integer, Text, Boolean, Integer, Text, Boolean, Integer, Text, Boolean,
        ];
        for null_at in 0..types.len() {
            let values: Vec<Value> = types
                .iter()
                .enumerate()
                .map(|(i, t)| match (i == null_at, t) {
                    (true, _) => Value::Null,
                    (_, Integer) => Value::Integer(i as i64),
                    (_, Text) => Value::Text(format!("v{i}")),
                    (_, _) => Value::Boolean(i % 2 == 0),
                })
                .collect();
            round_trip(values, &types);
        }
        round_trip(vec![Value::Null; 9], &types);
    }

    #[test]
    fn documented_example_is_18_bytes() {
        let bytes = encode_row(&[42.into(), "Ada".into(), Value::Null]).unwrap();
        assert_eq!(bytes.len(), 18);
        assert_eq!(&bytes[0..2], &[3, 0]); // column count
        assert_eq!(bytes[2], 0b100); // column 2 is NULL
        assert_eq!(&bytes[3..11], &42i64.to_le_bytes());
        assert_eq!(&bytes[11..15], &3u32.to_le_bytes());
        assert_eq!(&bytes[15..18], b"Ada");
    }

    #[test]
    fn shorter_old_rows_read_missing_columns_as_null() {
        let bytes = encode_row(&[1.into()]).unwrap();
        assert_eq!(
            decode_row(&bytes, &[Integer, Text]).unwrap(),
            vec![Value::Integer(1), Value::Null]
        );
    }

    #[test]
    fn decode_column_matches_decode_row() {
        let types = [Text, Integer, Boolean, Text, Integer];
        let rows = [
            vec![
                "hÃ©llo".into(),
                5.into(),
                true.into(),
                "x".into(),
                (-9).into(),
            ],
            vec![Value::Null, 5.into(), Value::Null, "".into(), Value::Null],
            vec![Value::Null; 5],
        ];
        for values in rows {
            let bytes = encode_row(&values).unwrap();
            for (i, expected) in values.iter().enumerate() {
                assert_eq!(&decode_column(&bytes, &types, i).unwrap(), expected);
            }
        }
        // Old, shorter rows: added columns read as NULL.
        let short = encode_row(&[1.into()]).unwrap();
        assert_eq!(decode_column(&short, &types, 3).unwrap(), Value::Null);
        assert!(decode_column(&short, &types, 5).is_err());
        let bad = encode_row(&["abc".into(), 5.into()]).unwrap();
        assert!(decode_column(&bad[..bad.len() - 3], &types, 1).is_err());
    }

    #[test]
    fn damaged_rows_are_rejected() {
        let good = encode_row(&[7.into(), "abc".into(), true.into()]).unwrap();
        let types = [Integer, Text, Boolean];
        let check = |bytes: &[u8], expected: &str| {
            let err = decode_row(bytes, &types).unwrap_err();
            assert!(matches!(err, Error::Corrupt(_)), "{err}");
            assert!(err.to_string().contains(expected), "{err}");
        };

        check(&good[..good.len() - 1], "ends in the middle");
        check(&[], "ends in the middle");
        let mut extra = good.clone();
        extra.push(0);
        check(&extra, "unexpected bytes");
        let mut too_many = good.clone();
        too_many[0] = 4;
        check(&too_many, "row has 4 columns");
        let mut bad_bool = good.clone();
        *bad_bool.last_mut().unwrap() = 2;
        check(&bad_bool, "BOOLEAN byte is 2");
        let mut bad_utf8 = good.clone();
        bad_utf8[15] = 0xFF;
        check(&bad_utf8, "not valid UTF-8");
        let mut huge_len = good.clone();
        huge_len[11..15].copy_from_slice(&u32::MAX.to_le_bytes());
        check(&huge_len, "ends in the middle");
        let mut padding = good;
        padding[2] = 0b1000_0000; // bit 7: column 7 does not exist
        check(&padding, "unused bits");
    }
}
