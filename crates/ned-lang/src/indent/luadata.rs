// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Read literal Lua rule tables without a VM. The language engine runs on any thread
//! and never calls Lua.

use std::fmt;

use ned_base::{ErrorKind, Kinded};
use thiserror::Error;

#[derive(Clone, Debug, PartialEq)]
pub enum Data {
    Nil,
    Bool(bool),
    Number(f64),
    Str(String),
    Table(Table),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Table {
    /// The positional values, `t[1]` first.
    pub list: Vec<Data>,
    /// The keyed fields, in source order.
    pub fields: Vec<(String, Data)>,
}

impl Table {
    /// The field `key`, or `None` when it is absent or `nil`.
    pub fn get(&self, key: &str) -> Option<&Data> {
        self.fields
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
            .filter(|v| **v != Data::Nil)
    }
}

impl Data {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_table(&self) -> Option<&Table> {
        match self {
            Self::Table(t) => Some(t),
            _ => None,
        }
    }

    /// The number as an integer, if it is integral and its absolute value is below `9.0e15`.
    pub fn as_int(&self) -> Option<i64> {
        match self {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "checked to be integral and in range"
            )]
            Self::Number(n) if n.fract() == 0.0 && n.abs() < 9.0e15 => Some(*n as i64),
            _ => None,
        }
    }
}

impl fmt::Display for Data {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Nil => write!(f, "nil"),
            Self::Bool(b) => write!(f, "{b}"),
            Self::Number(n) => write!(f, "{n}"),
            Self::Str(s) => write!(f, "{s:?}"),
            Self::Table(_) => write!(f, "{{…}}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("line {line}: {message}")]
pub struct DataError {
    /// The 1-based line of the problem.
    pub line: usize,
    pub message: String,
}

impl Kinded for DataError {
    fn kind(&self) -> ErrorKind {
        ErrorKind::InvalidArgument
    }
}

pub fn parse(source: &str) -> Result<Data, DataError> {
    let mut reader = Reader {
        bytes: source.as_bytes(),
        source,
        pos: 0,
    };
    reader.skip_blank()?;
    if !reader.eat_word("return") {
        return Err(reader.error("a data file starts with `return`"));
    }
    let value = reader.value(0)?;
    reader.skip_blank()?;
    if reader.pos < reader.bytes.len() {
        return Err(reader.error("unexpected text after the value"));
    }
    Ok(value)
}

struct Reader<'s> {
    bytes: &'s [u8],
    source: &'s str,
    pos: usize,
}

impl Reader<'_> {
    fn error(&self, message: &str) -> DataError {
        // The error position may lie inside a character.
        let before = &self.bytes[..self.pos.min(self.bytes.len())];
        DataError {
            line: before.iter().filter(|&&b| b == b'\n').count() + 1,
            message: message.to_owned(),
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn starts_with(&self, s: &str) -> bool {
        self.bytes[self.pos..].starts_with(s.as_bytes())
    }

    fn skip_blank(&mut self) -> Result<(), DataError> {
        loop {
            while self.peek().is_some_and(|b| b.is_ascii_whitespace()) {
                self.pos += 1;
            }
            if !self.starts_with("--") {
                return Ok(());
            }
            self.pos += 2;
            if let Some(level) = self.long_bracket_level() {
                self.long_string(level)?;
            } else {
                while self.peek().is_some_and(|b| b != b'\n') {
                    self.pos += 1;
                }
            }
        }
    }

    /// The level of a long bracket opening at the position (`[[` is 0, `[==[` is 2).
    fn long_bracket_level(&self) -> Option<usize> {
        let rest = &self.bytes[self.pos..];
        if rest.first() != Some(&b'[') {
            return None;
        }
        let level = rest[1..].iter().take_while(|&&b| b == b'=').count();
        (rest.get(1 + level) == Some(&b'[')).then_some(level)
    }

    fn long_string(&mut self, level: usize) -> Result<String, DataError> {
        self.pos += level + 2;
        // The first line break following the opening bracket belongs to the delimiter.
        if self.starts_with("\r\n") {
            self.pos += 2;
        } else if self.peek() == Some(b'\n') {
            self.pos += 1;
        }
        let close = format!("]{}]", "=".repeat(level));
        let start = self.pos;
        let Some(len) = self.source[start..].find(&close) else {
            return Err(self.error("unfinished long string"));
        };
        self.pos = start + len + close.len();
        Ok(self.source[start..start + len].to_owned())
    }

    fn eat_word(&mut self, word: &str) -> bool {
        let end = self.pos + word.len();
        let follows_word = self
            .bytes
            .get(end)
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
        if self.starts_with(word) && !follows_word {
            self.pos = end;
            true
        } else {
            false
        }
    }

    fn value(&mut self, depth: usize) -> Result<Data, DataError> {
        self.skip_blank()?;
        if let Some(level) = self.long_bracket_level() {
            return self.long_string(level).map(Data::Str);
        }
        match self.peek() {
            Some(b'{') if depth >= 128 => Err(self.error("tables nested too deeply")),
            Some(b'{') => self.table(depth + 1),
            Some(b'"' | b'\'') => self.quoted().map(Data::Str),
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ if self.eat_word("true") => Ok(Data::Bool(true)),
            _ if self.eat_word("false") => Ok(Data::Bool(false)),
            _ if self.eat_word("nil") => Ok(Data::Nil),
            _ => Err(self.error("expected a table, string, number, boolean or nil")),
        }
    }

    fn number(&mut self) -> Result<Data, DataError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while self.peek().is_some_and(|b| b.is_ascii_digit() || b == b'.') {
            self.pos += 1;
        }
        self.source[start..self.pos]
            .parse()
            .map(Data::Number)
            .map_err(|_| self.error("invalid number"))
    }

    fn quoted(&mut self) -> Result<String, DataError> {
        let quote = self.bytes[self.pos];
        self.pos += 1;
        let mut out = String::new();
        loop {
            let Some(c) = self.source[self.pos..].chars().next() else {
                return Err(self.error("unfinished string"));
            };
            self.pos += c.len_utf8();
            match c {
                '\n' => return Err(self.error("line break in a string")),
                '\\' => out.push(self.escape()?),
                _ if c as u32 == u32::from(quote) => return Ok(out),
                _ => out.push(c),
            }
        }
    }

    fn escape(&mut self) -> Result<char, DataError> {
        let Some(c) = self.source[self.pos..].chars().next() else {
            return Err(self.error("unfinished escape"));
        };
        self.pos += c.len_utf8();
        Ok(match c {
            'n' => '\n',
            't' => '\t',
            'r' => '\r',
            'f' => '\x0c',
            '\\' => '\\',
            '"' => '"',
            '\'' => '\'',
            '0'..='9' => {
                let start = self.pos - 1;
                while self.pos - start < 3 && self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    self.pos += 1;
                }
                let code: u32 = self.source[start..self.pos]
                    .parse()
                    .map_err(|_| self.error("bad escape"))?;
                char::from_u32(code).ok_or_else(|| self.error("bad escape"))?
            }
            _ => return Err(self.error("unsupported escape")),
        })
    }

    fn table(&mut self, depth: usize) -> Result<Data, DataError> {
        self.pos += 1;
        let mut table = Table::default();
        loop {
            self.skip_blank()?;
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Ok(Data::Table(table));
            }
            if let Some(key) = self.field_key()? {
                let value = self.value(depth)?;
                table.fields.push((key, value));
            } else {
                table.list.push(self.value(depth)?);
            }
            self.skip_blank()?;
            match self.peek() {
                Some(b',' | b';') => self.pos += 1,
                Some(b'}') => {}
                _ => return Err(self.error("expected `,` or `}` in a table")),
            }
        }
    }

    fn field_key(&mut self) -> Result<Option<String>, DataError> {
        let start = self.pos;
        let key = if self.peek() == Some(b'[') && self.long_bracket_level().is_none() {
            self.pos += 1;
            self.skip_blank()?;
            if !matches!(self.peek(), Some(b'"' | b'\'')) {
                return Err(self.error("a bracketed key must be a string"));
            }
            let key = self.quoted()?;
            self.skip_blank()?;
            if self.peek() != Some(b']') {
                return Err(self.error("expected `]`"));
            }
            self.pos += 1;
            key
        } else {
            let len = self.bytes[self.pos..]
                .iter()
                .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
                .count();
            if len == 0 || self.bytes[self.pos].is_ascii_digit() {
                return Ok(None);
            }
            let key = self.source[self.pos..self.pos + len].to_owned();
            self.pos += len;
            key
        };
        self.skip_blank()?;
        if self.peek() == Some(b'=') && self.bytes.get(self.pos + 1) != Some(&b'=') {
            self.pos += 1;
            Ok(Some(key))
        } else {
            // A bare word that is not a key: `true`, `false` or `nil` as a list value.
            self.pos = start;
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::indent::RuleSet;

    #[test]
    fn escapes_and_errors() {
        assert_eq!(
            parse(r#"return "a\tb\\c\65""#).unwrap(),
            Data::Str("a\tb\\cA".to_owned())
        );
        assert_eq!(
            parse("return { true, nil }").unwrap(),
            Data::Table(Table {
                list: vec![Data::Bool(true), Data::Nil],
                fields: Vec::new(),
            })
        );
        assert_eq!(parse("{}").unwrap_err().line, 1);
        assert_eq!(parse("return {\n  1 2 }").unwrap_err().line, 2);
        assert!(parse("return \"open").is_err());
        assert!(parse("return f()").is_err());
        let error = parse("return {\n  \"\\é\" }").unwrap_err();
        assert_eq!(error.line, 2);
        assert!(RuleSet::from_lua("return { { node_is = \"\\é\", anchor = \"parent\" } }").is_err());
    }

    #[test]
    fn nested_data_has_a_depth_limit_and_long_strings_skip_crlf() {
        assert_eq!(
            parse("return [[\r\nabc]]").unwrap(),
            parse("return [[\nabc]]").unwrap()
        );
        let deep = format!("return\n{}{}", "{".repeat(256), "}".repeat(256));
        assert_eq!(parse(&deep).unwrap_err().line, 2);
    }
}
