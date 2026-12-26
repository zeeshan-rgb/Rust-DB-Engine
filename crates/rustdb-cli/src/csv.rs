//! CSV (RFC 4180), for `.import` and `.mode csv`. NULL is an empty field, and an empty text
//! is `""`, so that what was written can be read back.

/// Reads records; a field is `None` if it is empty and not in quotes.
pub struct Reader<'a> {
    text: &'a str,
    /// The line the next record starts in, from 1.
    pub line: usize,
}

pub type Record = Vec<Option<String>>;

impl<'a> Reader<'a> {
    pub fn new(text: &'a str) -> Reader<'a> {
        Reader {
            text: text.strip_prefix('\u{FEFF}').unwrap_or(text),
            line: 1,
        }
    }

    /// The next record. Empty lines are skipped.
    pub fn record(&mut self) -> Result<Option<Record>, String> {
        loop {
            let rest = self.text;
            let rest = rest
                .strip_prefix("\r\n")
                .or_else(|| rest.strip_prefix('\n'));
            match rest {
                Some(rest) => {
                    self.text = rest;
                    self.line += 1;
                }
                None => break,
            }
        }
        if self.text.is_empty() {
            return Ok(None);
        }
        let mut record = Record::new();
        loop {
            record.push(self.field()?);
            if let Some(rest) = self.text.strip_prefix(',') {
                self.text = rest;
                continue;
            }
            for end in ["\r\n", "\n"] {
                if let Some(rest) = self.text.strip_prefix(end) {
                    self.text = rest;
                    self.line += 1;
                    break;
                }
            }
            return Ok(Some(record));
        }
    }

    fn field(&mut self) -> Result<Option<String>, String> {
        let Some(mut rest) = self.text.strip_prefix('"') else {
            let end = self.text.find([',', '\n']).unwrap_or(self.text.len());
            let (field, rest) = self.text.split_at(end);
            // The carriage return belongs to the line end.
            let field = match rest.starts_with(',') {
                true => field,
                false => field.strip_suffix('\r').unwrap_or(field),
            };
            if field.contains('"') {
                return Err(format!(
                    "line {}: a quote inside a field without quotes",
                    self.line
                ));
            }
            self.text = rest;
            return Ok((!field.is_empty()).then(|| field.to_string()));
        };
        let mut field = String::new();
        loop {
            let Some((part, after)) = rest.split_once('"') else {
                return Err(format!("line {}: a quoted field does not end", self.line));
            };
            field.push_str(part);
            match after.strip_prefix('"') {
                Some(after) => {
                    field.push('"');
                    rest = after;
                }
                None => {
                    if !(after.is_empty() || after.starts_with([',', '\r', '\n'])) {
                        return Err(format!("line {}: text after a quoted field", self.line));
                    }
                    self.line += field.matches('\n').count();
                    // At the end of the text a lone carriage return is one too.
                    self.text = if after == "\r" { "" } else { after };
                    return Ok(Some(field));
                }
            }
        }
    }
}

/// Appends one record.
pub fn write<'a>(out: &mut String, fields: impl Iterator<Item = Option<&'a str>>) {
    for (i, field) in fields.enumerate() {
        if i > 0 {
            out.push(',');
        }
        match field {
            None => {}
            Some(text) if text.is_empty() || text.contains([',', '"', '\r', '\n']) => {
                out.push('"');
                out.push_str(&text.replace('"', "\"\""));
                out.push('"');
            }
            Some(text) => out.push_str(text),
        }
    }
    out.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Result<Vec<Record>, String> {
        let mut reader = Reader::new(text);
        let mut records = Vec::new();
        while let Some(record) = reader.record()? {
            records.push(record);
        }
        Ok(records)
    }

    #[test]
    fn records_and_odd_fields() {
        let some = |t: &str| Some(t.to_string());
        assert_eq!(
            read("\u{FEFF}a,b\r\n\r\n1,\n\"\",\"x, \"\"y\"\"\r\nz\"\n,end").unwrap(),
            [
                vec![some("a"), some("b")],
                vec![some("1"), None],
                vec![some(""), some("x, \"y\"\r\nz")],
                vec![None, some("end")],
            ]
        );
        assert!(read("").unwrap().is_empty());
        for (text, why) in [
            ("a\nb\"c", "line 2: a quote inside"),
            ("\"a\nb\"\n\"c", "line 3: a quoted field does not end"),
            ("\"a\"b", "line 1: text after"),
        ] {
            assert!(read(text).unwrap_err().contains(why), "{text}");
        }
        let fields = [Some(""), None, Some("a,b"), Some("\"\r\n"), Some("é")];
        let mut out = String::new();
        write(&mut out, fields.into_iter());
        let back: Record = fields.iter().map(|f| f.map(String::from)).collect();
        assert_eq!(read(&out).unwrap(), [back]);
    }
}
