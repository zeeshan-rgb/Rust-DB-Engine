//! JSON (RFC 8259): reading and writing. Used by the REST API (Phase 12).
//!
//! Strict: no comments, no trailing commas, no text after the value. An object's keys are
//! kept in byte order, and the last of two equal ones wins. Whole numbers within 64 bits
//! are kept exactly.

use std::collections::BTreeMap;
use std::fmt;

/// Arrays and objects may be nested this deep.
pub const MAX_DEPTH: usize = 64;

#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Boolean(bool),
    Integer(i64),
    /// Never infinite and never NaN.
    Real(f64),
    Text(String),
    Array(Vec<Json>),
    Object(BTreeMap<String, Json>),
}

impl Json {
    /// Reads one value and nothing after it. The error says what is wrong and where, in
    /// characters counted from 1.
    pub fn parse(text: &str) -> Result<Json, String> {
        let mut reader = Reader {
            text,
            at: 0,
            depth: 0,
        };
        let value = reader.value()?;
        reader.space();
        if reader.at < text.len() {
            return Err(reader.wrong("unexpected text after the value"));
        }
        Ok(value)
    }

    /// The value of an object's key.
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(map) => map.get(key),
            _ => None,
        }
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            Json::Text(text) => Some(text),
            _ => None,
        }
    }

    fn write(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Boolean(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Integer(i) => out.push_str(&i.to_string()),
            Json::Real(r) => write_real(out, *r),
            Json::Text(text) => write_text(out, text),
            Json::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write(out);
                }
                out.push(']');
            }
            Json::Object(map) => {
                out.push('{');
                for (i, (key, value)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_text(out, key);
                    out.push(':');
                    value.write(out);
                }
                out.push('}');
            }
        }
    }
}

/// Without spaces.
impl fmt::Display for Json {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = String::new();
        self.write(&mut out);
        f.write_str(&out)
    }
}

/// Appends a number that reads back as the same one; JSON has none for infinity and NaN,
/// which become null.
pub fn write_real(out: &mut String, r: f64) {
    if r.is_finite() {
        out.push_str(&format!("{r:?}"));
    } else {
        out.push_str("null");
    }
}

/// Appends `text` as a JSON string.
pub fn write_text(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < ' ' => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

struct Reader<'a> {
    text: &'a str,
    /// In bytes, always between two characters.
    at: usize,
    depth: usize,
}

impl Reader<'_> {
    fn wrong(&self, what: &str) -> String {
        let place = self.text[..self.at].chars().count() + 1;
        format!("{what} at character {place}")
    }

    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.at).copied()
    }

    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn eat(&mut self, byte: u8) -> bool {
        let found = self.peek() == Some(byte);
        self.at += usize::from(found);
        found
    }

    fn value(&mut self) -> Result<Json, String> {
        self.space();
        for (word, value) in [
            ("null", Json::Null),
            ("true", Json::Boolean(true)),
            ("false", Json::Boolean(false)),
        ] {
            if self.text[self.at..].starts_with(word) {
                self.at += word.len();
                return Ok(value);
            }
        }
        match self.peek() {
            Some(b'"') => self.string().map(Json::Text),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(open @ (b'[' | b'{')) => {
                self.depth += 1;
                if self.depth > MAX_DEPTH {
                    return Err(self.wrong(&format!("nested deeper than {MAX_DEPTH}")));
                }
                self.at += 1;
                let value = if open == b'[' {
                    self.array()
                } else {
                    self.object()
                };
                self.depth -= 1;
                value
            }
            Some(_) => Err(self.wrong("not a JSON value")),
            None => Err(self.wrong("the text ends where a value should be")),
        }
    }

    fn array(&mut self) -> Result<Json, String> {
        let mut items = Vec::new();
        self.space();
        if self.eat(b']') {
            return Ok(Json::Array(items));
        }
        loop {
            items.push(self.value()?);
            self.space();
            if self.eat(b']') {
                return Ok(Json::Array(items));
            }
            if !self.eat(b',') {
                return Err(self.wrong("expected ',' or ']'"));
            }
        }
    }

    fn object(&mut self) -> Result<Json, String> {
        let mut map = BTreeMap::new();
        self.space();
        if self.eat(b'}') {
            return Ok(Json::Object(map));
        }
        loop {
            self.space();
            if self.peek() != Some(b'"') {
                return Err(self.wrong("expected a key in double quotes"));
            }
            let key = self.string()?;
            self.space();
            if !self.eat(b':') {
                return Err(self.wrong("expected ':'"));
            }
            let value = self.value()?;
            map.insert(key, value);
            self.space();
            if self.eat(b'}') {
                return Ok(Json::Object(map));
            }
            if !self.eat(b',') {
                return Err(self.wrong("expected ',' or '}'"));
            }
        }
    }

    fn digits(&mut self) -> Result<(), String> {
        let start = self.at;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.at += 1;
        }
        match self.at > start {
            true => Ok(()),
            false => Err(self.wrong("expected a digit")),
        }
    }

    fn number(&mut self) -> Result<Json, String> {
        let start = self.at;
        self.eat(b'-');
        let zero = self.peek() == Some(b'0');
        let first = self.at;
        self.digits()?;
        if zero && self.at > first + 1 {
            self.at = first;
            return Err(self.wrong("a number must not start with 0"));
        }
        let mut whole = true;
        if self.eat(b'.') {
            whole = false;
            self.digits()?;
        }
        if self.eat(b'e') || self.eat(b'E') {
            whole = false;
            let _ = self.eat(b'+') || self.eat(b'-');
            self.digits()?;
        }
        let text = &self.text[start..self.at];
        if whole {
            if let Ok(i) = text.parse() {
                return Ok(Json::Integer(i));
            }
        }
        match text.parse::<f64>() {
            Ok(r) if r.is_finite() => Ok(Json::Real(r)),
            _ => {
                self.at = start;
                Err(self.wrong("the number is too large"))
            }
        }
    }

    /// Four hexadecimal digits.
    fn unit(&mut self) -> Result<u32, String> {
        let digits = self.text.as_bytes().get(self.at..self.at + 4);
        let Some(digits) = digits.filter(|d| d.iter().all(u8::is_ascii_hexdigit)) else {
            return Err(self.wrong("expected four hexadecimal digits"));
        };
        self.at += 4;
        Ok(digits
            .iter()
            .fold(0, |n, &d| n * 16 + (d as char).to_digit(16).unwrap_or(0)))
    }

    fn string(&mut self) -> Result<String, String> {
        self.at += 1; // the opening quote
        let mut out = String::new();
        loop {
            let rest = &self.text[self.at..];
            let plain = rest
                .find(|c| c == '"' || c == '\\' || c < ' ')
                .ok_or_else(|| self.wrong("a text without its closing quote"))?;
            out.push_str(&rest[..plain]);
            self.at += plain;
            if self.eat(b'"') {
                return Ok(out);
            }
            if !self.eat(b'\\') {
                return Err(self.wrong("a control character in a text (write \\n, \\t, \\u...)"));
            }
            let escape = self.peek();
            let c = match escape {
                Some(c @ (b'"' | b'\\' | b'/')) => c as char,
                Some(b'b') => '\u{8}',
                Some(b'f') => '\u{c}',
                Some(b'n') => '\n',
                Some(b'r') => '\r',
                Some(b't') => '\t',
                Some(b'u') => {
                    self.at += 1;
                    let mut code = self.unit()?;
                    if (0xD800..0xDC00).contains(&code) {
                        // Characters above FFFF are written as two units.
                        if !(self.eat(b'\\') && self.eat(b'u')) {
                            return Err(self.wrong("half a character"));
                        }
                        let low = self.unit()?;
                        if !(0xDC00..0xE000).contains(&low) {
                            return Err(self.wrong("half a character"));
                        }
                        code = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                    }
                    let c = char::from_u32(code);
                    out.push(c.ok_or_else(|| self.wrong("half a character"))?);
                    continue;
                }
                _ => return Err(self.wrong("unknown escape in a text")),
            };
            self.at += 1;
            out.push(c);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_read_and_write_back() {
        for (text, written) in [
            ("null", "null"),
            (" [ true , false ] ", "[true,false]"),
            ("[]", "[]"),
            ("{ }", "{}"),
            ("-9223372036854775808", "-9223372036854775808"),
            ("9223372036854775808", "9.223372036854776e18"),
            ("[0, -0, 1.50, 1e3, 2E-2]", "[0,0,1.5,1000.0,0.02]"),
            (
                r#"{"b":1,"a":{"c":[{}]},"b":2}"#,
                r#"{"a":{"c":[{}]},"b":2}"#,
            ),
            (
                r#""\u0041\ud83e\udd80\/\b\f\n""#,
                "\"A🦀/\\u0008\\u000c\\n\"",
            ),
            ("\"日本 \u{7f}\"", "\"日本 \u{7f}\""),
        ] {
            let value = Json::parse(text).unwrap_or_else(|e| panic!("{text}: {e}"));
            assert_eq!(value.to_string(), written);
            assert_eq!(Json::parse(written).unwrap(), value);
        }
        let mut out = String::new();
        write_real(&mut out, f64::NAN);
        assert_eq!(out, "null");
    }

    #[test]
    fn what_is_not_json_is_refused() {
        for (text, why) in [
            ("", "the text ends"),
            ("[1,]", "not a JSON value at character 4"),
            ("[1 2]", "expected ',' or ']' at character 4"),
            ("{a:1}", "double quotes"),
            (r#"{"a" 1}"#, "expected ':'"),
            (r#"{"a":1,}"#, "double quotes"),
            ("01", "must not start with 0"),
            ("-", "expected a digit"),
            ("1.", "expected a digit"),
            ("1e", "expected a digit"),
            ("1e999", "too large at character 1"),
            ("nul", "not a JSON value"),
            ("nulls", "after the value"),
            ("\"é", "closing quote at character 2"),
            ("\"a\nb\"", "control character"),
            (r#""\x""#, "unknown escape"),
            (r#""\u12G4""#, "hexadecimal"),
            (r#""\u+123""#, "hexadecimal"),
            (r#""\ud800""#, "half a character"),
            (r#""\ud800\u0041""#, "half a character"),
            (r#""\udc00""#, "half a character"),
        ] {
            let err = Json::parse(text).unwrap_err();
            assert!(err.contains(why), "{text}: {err}");
        }
        let deep = |n: usize| "[".repeat(n) + &"]".repeat(n);
        assert!(Json::parse(&deep(MAX_DEPTH)).is_ok());
        assert!(Json::parse(&deep(MAX_DEPTH + 1)).is_err());
        assert!(Json::parse(&"[".repeat(1_000_000)).is_err());
        // Neighbours do not add up.
        assert!(Json::parse(&format!("[{}[]]", "[],".repeat(1000))).is_ok());
    }
}
