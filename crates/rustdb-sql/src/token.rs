//! Tokens: the words and symbols of SQL text, with where they start.

use std::fmt;

use crate::ast::{Literal, Real};

/// A position in the SQL text: line and column, both counted from 1. Columns count
/// characters, not bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pos {
    pub line: u32,
    pub column: u32,
}

impl fmt::Display for Pos {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.line, self.column)
    }
}

/// Reserved words. They cannot be used as table or column names. Type names
/// (`INTEGER`, `TEXT`, `BOOLEAN`) are *not* reserved: they are identifiers that the
/// parser recognises in a column definition, so `text` can still name a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Keyword {
    And,
    As,
    Asc,
    By,
    Create,
    Cross,
    Database,
    Delete,
    Desc,
    Drop,
    Exists,
    False,
    From,
    Group,
    Having,
    In,
    Inner,
    Insert,
    Into,
    Is,
    Join,
    Key,
    Left,
    Limit,
    Not,
    Null,
    On,
    Or,
    Order,
    Outer,
    Primary,
    Select,
    Set,
    Table,
    True,
    Update,
    Values,
    Where,
}

impl Keyword {
    const ALL: [Keyword; 38] = [
        Keyword::And,
        Keyword::As,
        Keyword::Asc,
        Keyword::By,
        Keyword::Create,
        Keyword::Cross,
        Keyword::Database,
        Keyword::Delete,
        Keyword::Desc,
        Keyword::Drop,
        Keyword::Exists,
        Keyword::False,
        Keyword::From,
        Keyword::Group,
        Keyword::Having,
        Keyword::In,
        Keyword::Inner,
        Keyword::Insert,
        Keyword::Into,
        Keyword::Is,
        Keyword::Join,
        Keyword::Key,
        Keyword::Left,
        Keyword::Limit,
        Keyword::Not,
        Keyword::Null,
        Keyword::On,
        Keyword::Or,
        Keyword::Order,
        Keyword::Outer,
        Keyword::Primary,
        Keyword::Select,
        Keyword::Set,
        Keyword::Table,
        Keyword::True,
        Keyword::Update,
        Keyword::Values,
        Keyword::Where,
    ];

    /// The keyword in upper case, as SQL is usually written.
    pub fn as_str(self) -> &'static str {
        match self {
            Keyword::And => "AND",
            Keyword::As => "AS",
            Keyword::Asc => "ASC",
            Keyword::By => "BY",
            Keyword::Create => "CREATE",
            Keyword::Cross => "CROSS",
            Keyword::Database => "DATABASE",
            Keyword::Delete => "DELETE",
            Keyword::Desc => "DESC",
            Keyword::Drop => "DROP",
            Keyword::Exists => "EXISTS",
            Keyword::False => "FALSE",
            Keyword::From => "FROM",
            Keyword::Group => "GROUP",
            Keyword::Having => "HAVING",
            Keyword::In => "IN",
            Keyword::Inner => "INNER",
            Keyword::Insert => "INSERT",
            Keyword::Into => "INTO",
            Keyword::Is => "IS",
            Keyword::Join => "JOIN",
            Keyword::Key => "KEY",
            Keyword::Left => "LEFT",
            Keyword::Limit => "LIMIT",
            Keyword::Not => "NOT",
            Keyword::Null => "NULL",
            Keyword::On => "ON",
            Keyword::Or => "OR",
            Keyword::Order => "ORDER",
            Keyword::Outer => "OUTER",
            Keyword::Primary => "PRIMARY",
            Keyword::Select => "SELECT",
            Keyword::Set => "SET",
            Keyword::Table => "TABLE",
            Keyword::True => "TRUE",
            Keyword::Update => "UPDATE",
            Keyword::Values => "VALUES",
            Keyword::Where => "WHERE",
        }
    }

    /// The keyword spelled by `word` (any case), if it is one.
    pub fn lookup(word: &str) -> Option<Keyword> {
        Keyword::ALL
            .into_iter()
            .find(|k| k.as_str().eq_ignore_ascii_case(word))
    }
}

/// What a token is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenKind {
    Keyword(Keyword),
    /// A name, already lowercased.
    Ident(String),
    /// `?`, the place of a value given apart from the text (Phase 12).
    Question,
    /// A value given for a `?`.
    Value(Literal),
    /// Digits only; the sign is a separate `Minus` token. Up to `u64::MAX`, so that
    /// `-9223372036854775808` can be parsed.
    Integer(u64),
    /// A number with a fraction or an exponent (Phase 13).
    Real(Real),
    /// A string literal, with `''` already turned into `'`.
    String(String),
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    Plus,
    Minus,
    Star,
    Slash,
    LParen,
    RParen,
    Comma,
    /// `.`, between a table name and a column name (`c.name`).
    Dot,
    Semicolon,
    /// End of the input. Always the last token.
    Eof,
}

impl fmt::Display for TokenKind {
    /// How the token is named in error messages.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TokenKind::Keyword(k) => f.write_str(k.as_str()),
            TokenKind::Ident(name) => write!(f, "name {name}"),
            TokenKind::Question => f.write_str("'?'"),
            // Not its content: values may be private.
            TokenKind::Value(_) => f.write_str("a value given for '?'"),
            TokenKind::Integer(n) => write!(f, "number {n}"),
            TokenKind::Real(r) => write!(f, "number {r}"),
            TokenKind::String(s) => write!(f, "string '{}'", s.replace('\'', "''")),
            TokenKind::Eq => f.write_str("'='"),
            TokenKind::NotEq => f.write_str("'<>'"),
            TokenKind::Lt => f.write_str("'<'"),
            TokenKind::LtEq => f.write_str("'<='"),
            TokenKind::Gt => f.write_str("'>'"),
            TokenKind::GtEq => f.write_str("'>='"),
            TokenKind::Plus => f.write_str("'+'"),
            TokenKind::Minus => f.write_str("'-'"),
            TokenKind::Star => f.write_str("'*'"),
            TokenKind::Slash => f.write_str("'/'"),
            TokenKind::LParen => f.write_str("'('"),
            TokenKind::RParen => f.write_str("')'"),
            TokenKind::Comma => f.write_str("','"),
            TokenKind::Dot => f.write_str("'.'"),
            TokenKind::Semicolon => f.write_str("';'"),
            TokenKind::Eof => f.write_str("end of input"),
        }
    }
}

/// A token and where it starts in the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub pos: Pos,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keywords_are_found_in_any_case_and_listed_once() {
        assert_eq!(Keyword::lookup("select"), Some(Keyword::Select));
        assert_eq!(Keyword::lookup("SeLeCt"), Some(Keyword::Select));
        assert_eq!(Keyword::lookup("users"), None);
        assert_eq!(
            Keyword::lookup("integer"),
            None,
            "type names are not reserved"
        );
        for k in Keyword::ALL {
            assert_eq!(Keyword::lookup(k.as_str()), Some(k));
        }
        let mut names: Vec<_> = Keyword::ALL.iter().map(|k| k.as_str()).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), Keyword::ALL.len());
    }

    #[test]
    fn tokens_are_named_readably() {
        assert_eq!(TokenKind::Keyword(Keyword::From).to_string(), "FROM");
        assert_eq!(TokenKind::Ident("users".into()).to_string(), "name users");
        assert_eq!(
            TokenKind::String("it's".into()).to_string(),
            "string 'it''s'"
        );
        assert_eq!(TokenKind::Eof.to_string(), "end of input");
        assert_eq!(Pos { line: 2, column: 7 }.to_string(), "2:7");
    }
}
