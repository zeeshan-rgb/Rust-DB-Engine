//! Row format: how a row is stored as bytes inside a page.
//!
//! ```text
//! | column count u16 | null bitmap ceil(n/8) bytes | values of non-null columns |
//! ```
//!
//! Bit `i` of the bitmap (byte `i / 8`, bit `i % 8`, least significant first) is 1 if
//! column `i` is NULL. INTEGER: 8 bytes little-endian. BOOLEAN: 1 byte, 0 or 1.
//! TEXT: u32 little-endian length, then UTF-8 bytes.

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
            Value::Text(v) => {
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
        row.push(match data_type {
            DataType::Integer => Value::Integer(i64::from_le_bytes(r.array()?)),
            DataType::Boolean => match r.array::<1>()?[0] {
                0 => Value::Boolean(false),
                1 => Value::Boolean(true),
                other => return Err(corrupt(format!("BOOLEAN byte is {other}"))),
            },
            DataType::Text => {
                let len = u32::from_le_bytes(r.array()?) as usize;
                let text = std::str::from_utf8(r.take(len)?)
                    .map_err(|_| corrupt("TEXT value is not valid UTF-8".into()))?;
                Value::Text(text.to_string())
            }
        });
    }
    if r.pos != bytes.len() {
        return Err(corrupt(format!(
            "{} unexpected bytes after the last value",
            bytes.len() - r.pos
        )));
    }
    Ok(row)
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
                "héllo ✓".into(),
                true.into(),
                false.into(),
            ],
            &[Integer, Integer, Integer, Text, Text, Boolean, Boolean],
        );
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
                    (_, Boolean) => Value::Boolean(i % 2 == 0),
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
