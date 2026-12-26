//! Lexer: SQL text → tokens.
//!
//! One pass over the characters, keeping the current line and column. Whitespace and
//! `--` comments are skipped. Every error is `Error::Syntax("line:column: message")`.

use rustdb_common::{Error, Result};

use crate::ast::Real;
use crate::token::{Keyword, Pos, Token, TokenKind};
use crate::MAX_IDENTIFIER_LEN;

/// Splits `sql` into tokens. The last token is always `Eof`.
pub fn tokenize(sql: &str) -> Result<Vec<Token>> {
    let mut lexer = Lexer {
        chars: sql.chars().collect(),
        at: 0,
        pos: Pos { line: 1, column: 1 },
    };
    let mut tokens = Vec::new();
    loop {
        lexer.skip_space_and_comments();
        let pos = lexer.pos;
        let Some(c) = lexer.peek() else {
            tokens.push(Token {
                kind: TokenKind::Eof,
                pos,
            });
            return Ok(tokens);
        };
        let kind = if c.is_ascii_alphabetic() || c == '_' {
            lexer.word(pos)?
        } else if c.is_ascii_digit() {
            lexer.number(pos)?
        } else if c == '\'' {
            lexer.string(pos)?
        } else {
            lexer.symbol(pos)?
        };
        tokens.push(Token { kind, pos });
    }
}

fn syntax(pos: Pos, msg: impl std::fmt::Display) -> Error {
    Error::Syntax(format!("{pos}: {msg}"))
}

struct Lexer {
    chars: Vec<char>,
    at: usize,
    pos: Pos,
}

impl Lexer {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn peek_next(&self) -> Option<char> {
        self.chars.get(self.at + 1).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.at += 1;
        // Saturating: a line of over 4 billion characters must not panic in a
        // debug build. Positions past u32::MAX just stop counting.
        if c == '\n' {
            self.pos.line = self.pos.line.saturating_add(1);
            self.pos.column = 1;
        } else {
            self.pos.column = self.pos.column.saturating_add(1);
        }
        Some(c)
    }

    fn skip_space_and_comments(&mut self) {
        loop {
            match self.peek() {
                Some(c) if c.is_whitespace() => {
                    self.bump();
                }
                Some('-') if self.peek_next() == Some('-') => {
                    while self.peek().is_some_and(|c| c != '\n') {
                        self.bump();
                    }
                }
                _ => return,
            }
        }
    }

    /// A keyword or a name.
    fn word(&mut self, pos: Pos) -> Result<TokenKind> {
        let mut word = String::new();
        while let Some(c) = self.peek() {
            if c.is_ascii_alphanumeric() || c == '_' {
                word.push(c);
                self.bump();
            } else if c.is_alphanumeric() {
                return Err(syntax(
                    self.pos,
                    format!("'{c}' is not allowed in a name (use ASCII letters, digits, '_')"),
                ));
            } else {
                break;
            }
        }
        if let Some(keyword) = Keyword::lookup(&word) {
            return Ok(TokenKind::Keyword(keyword));
        }
        if word.len() > MAX_IDENTIFIER_LEN {
            return Err(syntax(
                pos,
                format!(
                    "name is {} bytes; names can be at most {MAX_IDENTIFIER_LEN}",
                    word.len()
                ),
            ));
        }
        Ok(TokenKind::Ident(word.to_ascii_lowercase()))
    }

    /// Digits, then a fraction and an exponent if there are (`12`, `1.5`, `1e-3`).
    fn number(&mut self, pos: Pos) -> Result<TokenKind> {
        let start = self.at;
        self.digits();
        let mut whole = true;
        if self.peek() == Some('.') {
            whole = false;
            self.bump();
            if !self.digits() {
                return Err(syntax(self.pos, "a digit must follow the '.' of a number"));
            }
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            let sign = usize::from(matches!(self.peek_next(), Some('+' | '-')));
            let digit = self.chars.get(self.at + 1 + sign);
            if digit.is_some_and(char::is_ascii_digit) {
                whole = false;
                for _ in 0..=sign {
                    self.bump();
                }
                self.digits();
            }
        }
        if self
            .peek()
            .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.')
        {
            return Err(syntax(pos, "a number cannot be followed by letters"));
        }
        let text: String = self.chars[start..self.at].iter().collect();
        if whole {
            return text.parse().map(TokenKind::Integer).map_err(|_| {
                syntax(
                    pos,
                    "integer is too large (INTEGER is 64-bit; write 1e20 for a REAL)",
                )
            });
        }
        match text.parse().ok().and_then(Real::new) {
            Some(r) => Ok(TokenKind::Real(r)),
            None => Err(syntax(pos, "the number is too large for REAL")),
        }
    }

    /// Whether there was at least one.
    fn digits(&mut self) -> bool {
        let start = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.bump();
        }
        self.at > start
    }

    fn string(&mut self, pos: Pos) -> Result<TokenKind> {
        self.bump(); // opening quote
        let mut text = String::new();
        loop {
            match self.bump() {
                None => return Err(syntax(pos, "string is not closed (missing ')")),
                Some('\'') if self.peek() == Some('\'') => {
                    self.bump();
                    text.push('\'');
                }
                Some('\'') => return Ok(TokenKind::String(text)),
                Some(c) => text.push(c),
            }
        }
    }

    fn symbol(&mut self, pos: Pos) -> Result<TokenKind> {
        let c = self.bump().expect("called with a character left");
        let two = |lexer: &mut Lexer, next: char, yes: TokenKind, no: TokenKind| {
            if lexer.peek() == Some(next) {
                lexer.bump();
                yes
            } else {
                no
            }
        };
        Ok(match c {
            '=' => TokenKind::Eq,
            '<' => match self.peek() {
                Some('=') => {
                    self.bump();
                    TokenKind::LtEq
                }
                Some('>') => {
                    self.bump();
                    TokenKind::NotEq
                }
                _ => TokenKind::Lt,
            },
            '>' => two(self, '=', TokenKind::GtEq, TokenKind::Gt),
            '!' if self.peek() == Some('=') => {
                self.bump();
                TokenKind::NotEq
            }
            '+' => TokenKind::Plus,
            '-' => TokenKind::Minus,
            '*' => TokenKind::Star,
            '/' => TokenKind::Slash,
            '(' => TokenKind::LParen,
            ')' => TokenKind::RParen,
            ',' => TokenKind::Comma,
            '.' => TokenKind::Dot,
            ';' => TokenKind::Semicolon,
            '?' => TokenKind::Question,
            '"' => {
                return Err(syntax(
                    pos,
                    "quoted names (\"...\") are not supported; strings use single quotes",
                ))
            }
            // A name that starts with a non-ASCII letter gets the same message as
            // one that contains one.
            other if other.is_alphanumeric() => {
                return Err(syntax(
                    pos,
                    format!("'{other}' is not allowed in a name (use ASCII letters, digits, '_')"),
                ))
            }
            // `escape_debug` so a control character shows as `\u{7}`, not raw.
            other => {
                return Err(syntax(
                    pos,
                    format!("unexpected character '{}'", other.escape_debug()),
                ))
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use TokenKind::*;

    fn kinds(sql: &str) -> Vec<TokenKind> {
        tokenize(sql).unwrap().into_iter().map(|t| t.kind).collect()
    }

    fn error(sql: &str) -> std::string::String {
        let err = tokenize(sql).unwrap_err();
        assert!(matches!(err, Error::Syntax(_)), "{err}");
        err.to_string()
    }

    #[test]
    fn a_whole_statement() {
        assert_eq!(
            kinds("SELECT name, id FROM Users WHERE id >= 10;"),
            vec![
                Keyword(crate::Keyword::Select),
                Ident("name".into()),
                Comma,
                Ident("id".into()),
                Keyword(crate::Keyword::From),
                Ident("users".into()),
                Keyword(crate::Keyword::Where),
                Ident("id".into()),
                GtEq,
                Integer(10),
                Semicolon,
                Eof
            ]
        );
    }

    #[test]
    fn every_operator() {
        assert_eq!(
            kinds("= <> != < <= > >= + - * / ( ) , ;"),
            vec![
                Eq, NotEq, NotEq, Lt, LtEq, Gt, GtEq, Plus, Minus, Star, Slash, LParen, RParen,
                Comma, Semicolon, Eof
            ]
        );
        // No spaces needed between symbols.
        assert_eq!(
            kinds("a<=b"),
            vec![Ident("a".into()), LtEq, Ident("b".into()), Eof]
        );
        assert_eq!(kinds("1-2"), vec![Integer(1), Minus, Integer(2), Eof]);
    }

    #[test]
    fn positions_count_lines_and_characters() {
        let tokens = tokenize("SELECT\n  é_bad").unwrap_err();
        assert!(tokens.to_string().contains("2:3"), "{tokens}");
        let tokens = tokenize("SELECT 'é',\n  x").unwrap();
        let pos: Vec<_> = tokens.iter().map(|t| t.pos.to_string()).collect();
        assert_eq!(pos, vec!["1:1", "1:8", "1:11", "2:3", "2:4"]);
    }

    #[test]
    fn strings_and_escapes() {
        assert_eq!(kinds("'it''s'"), vec![String("it's".into()), Eof]);
        assert_eq!(kinds("''"), vec![String("".into()), Eof]);
        assert_eq!(
            kinds("'two\nlines ✓'"),
            vec![String("two\nlines ✓".into()), Eof]
        );
        assert_eq!(
            kinds("'-- not a comment'"),
            vec![String("-- not a comment".into()), Eof]
        );
        assert!(error("SELECT 'open").contains("1:8: string is not closed"));
    }

    #[test]
    fn comments_and_whitespace_are_skipped() {
        assert_eq!(
            kinds("-- first\nSELECT -- trailing\n\t1 --last"),
            vec![Keyword(crate::Keyword::Select), Integer(1), Eof]
        );
        assert_eq!(kinds(""), vec![Eof]);
        assert_eq!(kinds("   \n "), vec![Eof]);
    }

    #[test]
    fn integers_up_to_u64() {
        assert_eq!(kinds("0 42"), vec![Integer(0), Integer(42), Eof]);
        assert_eq!(
            kinds("9223372036854775808"),
            vec![Integer(9_223_372_036_854_775_808), Eof]
        );
        assert_eq!(kinds("18446744073709551615"), vec![Integer(u64::MAX), Eof]);
        assert!(error("18446744073709551616").contains("too large"));
        assert!(error("12abc").contains("followed by letters"));
    }

    #[test]
    fn names_are_lowercased_and_limited() {
        assert_eq!(
            kinds("Users _x a1"),
            vec![
                Ident("users".into()),
                Ident("_x".into()),
                Ident("a1".into()),
                Eof
            ]
        );
        assert_eq!(kinds("INTEGER"), vec![Ident("integer".into()), Eof]);
        let long = "a".repeat(64);
        assert!(error(&long).contains("names can be at most 63"));
        assert_eq!(kinds(&"a".repeat(63)).len(), 2);
    }

    #[test]
    fn bad_characters_are_reported_with_their_position() {
        assert!(error("SELECT @").contains("1:8: unexpected character '@'"));
        assert!(error("a ! b").contains("unexpected character '!'"));
        assert!(error("SELECT \"x\"").contains("quoted names"));
        assert!(error("naïve").contains("'ï' is not allowed in a name"));
    }
}
