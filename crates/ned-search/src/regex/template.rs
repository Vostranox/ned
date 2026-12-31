// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Resolve group references before the first replacement. Missing Emacs groups insert nothing.
//! `$` is always literal. Only the caller can evaluate `\,(…)` expressions in Lua.

use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TemplateSyntax {
    /// Python's rules with `\&` (the whole match) and `\#` (the replacement count).
    Ned,
    Emacs,
    /// Unknown escapes are errors for ASCII letters. Other unknown escapes keep the backslash.
    Python,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TemplateError {
    #[error("invalid replacement: {0}")]
    Syntax(String),
    #[error("unknown group name {0:?}")]
    UnknownName(String),
}

pub trait GroupNames {
    /// How many groups there are, the whole match included.
    fn group_count(&self) -> usize;
    fn group_index(&self, name: &str) -> Option<usize>;
    fn group_name(&self, index: usize) -> Option<&str>;
}

impl GroupNames for [Option<&str>] {
    fn group_count(&self) -> usize {
        self.len()
    }

    fn group_index(&self, name: &str) -> Option<usize> {
        self.iter().position(|n| *n == Some(name))
    }

    fn group_name(&self, index: usize) -> Option<&str> {
        self.get(index).copied().flatten()
    }
}

/// Explicit Emacs group numbers use `gN` names and can leave gaps in the indices.
fn emacs_group(n: usize, groups: &(impl GroupNames + ?Sized)) -> Option<usize> {
    if let Some(index) = groups.group_index(&super::emacs::group_name(n)) {
        return Some(index);
    }
    let numbered = (1..groups.group_count()).any(|i| groups.group_name(i).is_some_and(is_emacs_number));
    (!numbered && n < groups.group_count()).then_some(n)
}

fn is_emacs_number(name: &str) -> bool {
    name.strip_prefix('g')
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Template {
    parts: Vec<Part>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Part {
    Text(String),
    Group(usize),
    Count,
    /// A `\,(…)` expression, with its source as written.
    Expr(Vec<Code>, String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Code {
    Lua(String),
    /// A group's text as a Lua string (`\&`, `\N`).
    Group(usize),
    /// A group's text as a Lua number (`\#N`).
    Number(usize),
    /// The replacement count (`\#`).
    Count,
}

impl Template {
    pub fn parse(
        src: &str,
        syntax: TemplateSyntax,
        groups: &(impl GroupNames + ?Sized),
    ) -> Result<Self, TemplateError> {
        let mut p = Parser {
            src: src.chars().collect(),
            i: 0,
            parts: Vec::new(),
            text: String::new(),
        };
        while let Some(c) = p.next() {
            if c != '\\' {
                p.text.push(c);
                continue;
            }
            let Some(d) = p.next() else {
                return Err(syntax_error("bad escape (end of pattern)"));
            };
            match syntax {
                TemplateSyntax::Emacs => p.emacs_escape(d, groups)?,
                TemplateSyntax::Python => p.python_escape(d, groups)?,
                TemplateSyntax::Ned => match d {
                    '&' => p.part(Part::Group(0)),
                    '#' => p.part(Part::Count),
                    ',' => p.expression(syntax, groups)?,
                    _ => p.python_escape(d, groups)?,
                },
            }
        }
        p.flush();
        Ok(Template { parts: p.parts })
    }

    pub fn is_literal(&self) -> bool {
        self.parts.iter().all(|p| matches!(p, Part::Text(_)))
    }

    pub fn has_expressions(&self) -> bool {
        self.parts.iter().any(|p| matches!(p, Part::Expr(..)))
    }

    /// `count` is the number of prior replacements. For previews without Lua, expressions
    /// remain as source and absent groups insert nothing.
    pub fn expand<'t>(&self, group: impl Fn(usize) -> Option<&'t str>, count: usize, out: &mut String) {
        self.expand_parts(&group, count, &mut |_, source| source.to_owned(), out);
    }

    /// Missing expression values expand to empty strings.
    pub fn expand_with<'t>(
        &self,
        group: impl Fn(usize) -> Option<&'t str>,
        count: usize,
        values: &[String],
        out: &mut String,
    ) {
        let mut value = |k: usize, _: &str| values.get(k).cloned().unwrap_or_default();
        self.expand_parts(&group, count, &mut value, out);
    }

    /// Pass the evaluated results to `expand_with` in this order.
    pub fn expression_sources<'t>(
        &self,
        group: impl Fn(usize) -> Option<&'t str>,
        count: usize,
    ) -> Vec<String> {
        use fmt::Write as _;
        self.parts
            .iter()
            .filter_map(|part| match part {
                Part::Expr(code, _) => Some(code),
                _ => None,
            })
            .map(|code| {
                let mut source = String::new();
                for piece in code {
                    match piece {
                        Code::Lua(lua) => source.push_str(lua),
                        // In parentheses, so a method call on it reads (`\1:upper()`).
                        Code::Group(i) => {
                            source.push('(');
                            lua_string(group(*i).unwrap_or(""), &mut source);
                            source.push(')');
                        }
                        Code::Number(i) => {
                            source.push_str("tonumber(");
                            lua_string(group(*i).unwrap_or(""), &mut source);
                            source.push(')');
                        }
                        Code::Count => {
                            let _ = write!(source, "{count}");
                        }
                    }
                }
                source
            })
            .collect()
    }

    fn expand_parts<'t>(
        &self,
        group: &impl Fn(usize) -> Option<&'t str>,
        count: usize,
        expression: &mut impl FnMut(usize, &str) -> String,
        out: &mut String,
    ) {
        let mut k = 0;
        for part in &self.parts {
            match part {
                Part::Text(t) => out.push_str(t),
                Part::Group(i) => out.push_str(group(*i).unwrap_or("")),
                Part::Count => {
                    use fmt::Write as _;
                    let _ = write!(out, "{count}");
                }
                Part::Expr(_, source) => {
                    out.push_str(&expression(k, source));
                    k += 1;
                }
            }
        }
    }
}

/// Quote captured text so it cannot become executable Lua.
fn lua_string(text: &str, out: &mut String) {
    use fmt::Write as _;
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => {
                let mut buf = [0; 4];
                for b in c.encode_utf8(&mut buf).bytes() {
                    let _ = write!(out, "\\{b:03}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

struct Parser {
    src: Vec<char>,
    i: usize,
    parts: Vec<Part>,
    text: String,
}

impl Parser {
    fn next(&mut self) -> Option<char> {
        let c = self.src.get(self.i).copied();
        self.i += usize::from(c.is_some());
        c
    }

    fn peek(&self) -> Option<char> {
        self.src.get(self.i).copied()
    }

    fn flush(&mut self) {
        if !self.text.is_empty() {
            self.parts.push(Part::Text(std::mem::take(&mut self.text)));
        }
    }

    fn part(&mut self, part: Part) {
        self.flush();
        self.parts.push(part);
    }

    fn group(&mut self, index: usize, groups: &(impl GroupNames + ?Sized)) -> Result<(), TemplateError> {
        if index >= groups.group_count() {
            return Err(syntax_error(&format!("invalid group reference {index}")));
        }
        self.part(Part::Group(index));
        Ok(())
    }

    fn emacs_escape(&mut self, d: char, groups: &(impl GroupNames + ?Sized)) -> Result<(), TemplateError> {
        match d {
            '&' => self.part(Part::Group(0)),
            '1'..='9' => {
                if let Some(index) = emacs_group(d as usize - '0' as usize, groups) {
                    self.part(Part::Group(index));
                }
            }
            '#' => self.part(Part::Count),
            ',' => self.expression(TemplateSyntax::Emacs, groups)?,
            '\\' => self.text.push('\\'),
            '?' => self.text.push_str(r"\?"),
            _ => return Err(syntax_error("Invalid use of `\\' in replacement text")),
        }
        Ok(())
    }

    /// Ignore parentheses and group references inside Lua strings.
    fn expression(
        &mut self,
        syntax: TemplateSyntax,
        groups: &(impl GroupNames + ?Sized),
    ) -> Result<(), TemplateError> {
        if self.next() != Some('(') {
            return Err(syntax_error("\\, takes a parenthesized expression: \\,(…)"));
        }
        let start = self.i;
        let (mut code, mut lua) = (Vec::new(), String::new());
        let mut depth = 1;
        let mut quote: Option<char> = None;
        let group = |n: usize| match syntax {
            TemplateSyntax::Emacs => emacs_group(n, groups),
            _ => (n < groups.group_count()).then_some(n),
        };
        loop {
            let Some(c) = self.next() else {
                return Err(syntax_error("unbalanced \\,( in replacement text"));
            };
            if let Some(q) = quote {
                lua.push(c);
                if c == '\\' {
                    lua.extend(self.next());
                } else if c == q {
                    quote = None;
                }
                continue;
            }
            match c {
                '[' => {
                    let start = self.i - 1;
                    self.skip_long_string();
                    lua.extend(&self.src[start..self.i]);
                }
                '"' | '\'' => {
                    quote = Some(c);
                    lua.push(c);
                }
                '(' => {
                    depth += 1;
                    lua.push(c);
                }
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    lua.push(c);
                }
                '\\' => match self.reference(&group) {
                    Some(piece) => {
                        if !lua.is_empty() {
                            code.push(Code::Lua(std::mem::take(&mut lua)));
                        }
                        code.push(piece);
                    }
                    None => lua.push(c),
                },
                c => lua.push(c),
            }
        }
        if !lua.is_empty() {
            code.push(Code::Lua(lua));
        }
        let source: String = self.src[start - 3..self.i].iter().collect();
        self.part(Part::Expr(code, source));
        Ok(())
    }

    fn skip_long_string(&mut self) {
        let rest = &self.src[self.i..];
        let level = rest.iter().take_while(|&&c| c == '=').count();
        if rest.get(level) != Some(&'[') {
            return;
        }
        self.i += level + 1;
        let mut close = vec!['='; level + 2];
        close[0] = ']';
        close[level + 1] = ']';
        self.i = self.src[self.i..]
            .windows(close.len())
            .position(|w| w == close)
            .map_or(self.src.len(), |i| self.i + i + close.len());
    }

    /// Leave unknown escapes to Lua. A missing group gives an empty string or `nil` as a number.
    fn reference(&mut self, group: &impl Fn(usize) -> Option<usize>) -> Option<Code> {
        let digit = |c: Option<char>| c.and_then(|d| d.to_digit(10)).filter(|n| *n > 0);
        let piece = match self.peek()? {
            '&' => Code::Group(0),
            d if digit(Some(d)).is_some() => {
                let n = digit(Some(d)).map_or(0, |n| n as usize);
                group(n).map_or_else(|| Code::Lua("\"\"".to_owned()), Code::Group)
            }
            '#' => match digit(self.src.get(self.i + 1).copied()) {
                Some(n) => {
                    self.i += 1;
                    group(n as usize).map_or_else(|| Code::Lua("nil".to_owned()), Code::Number)
                }
                None => Code::Count,
            },
            _ => return None,
        };
        self.i += 1;
        Some(piece)
    }

    /// Python's `parse_template`.
    fn python_escape(&mut self, d: char, groups: &(impl GroupNames + ?Sized)) -> Result<(), TemplateError> {
        match d {
            'g' => self.named_group(groups)?,
            '0' => {
                let mut value = 0;
                for _ in 0..2 {
                    match self.peek().and_then(|c| c.to_digit(8)) {
                        Some(o) => {
                            value = value * 8 + o;
                            self.i += 1;
                        }
                        None => break,
                    }
                }
                self.text.push(char::from_u32(value).unwrap_or('\0'));
            }
            '1'..='9' => self.numbered_group(d, groups)?,
            _ => match python_escape(d) {
                Some(c) => self.text.push(c),
                None if d.is_ascii_alphabetic() => return Err(syntax_error(&format!("bad escape \\{d}"))),
                None => {
                    self.text.push('\\');
                    self.text.push(d);
                }
            },
        }
        Ok(())
    }

    /// `\N`, `\NN` or a three-digit octal escape, after the first digit `d`.
    fn numbered_group(&mut self, d: char, groups: &(impl GroupNames + ?Sized)) -> Result<(), TemplateError> {
        let mut digits = String::from(d);
        if let Some(second) = self.peek().filter(char::is_ascii_digit) {
            self.i += 1;
            digits.push(second);
            let octal = |c: char| c.is_digit(8);
            if let Some(third) = self.peek().filter(|&t| octal(d) && octal(second) && octal(t)) {
                self.i += 1;
                digits.push(third);
                let value = u32::from_str_radix(&digits, 8).unwrap_or(u32::MAX);
                if value > 0o377 {
                    return Err(syntax_error(&format!(
                        "octal escape value \\{digits} outside of range 0-0o377"
                    )));
                }
                self.text.push(char::from_u32(value).unwrap_or('\0'));
                return Ok(());
            }
        }
        let index = digits.parse().unwrap_or(usize::MAX);
        self.group(index, groups)
    }

    fn named_group(&mut self, groups: &(impl GroupNames + ?Sized)) -> Result<(), TemplateError> {
        if self.next() != Some('<') {
            return Err(syntax_error("missing <"));
        }
        let mut name = String::new();
        loop {
            match self.next() {
                Some('>') => break,
                Some(c) => name.push(c),
                None => return Err(syntax_error("missing >, unterminated name")),
            }
        }
        if name.is_empty() {
            return Err(syntax_error("missing group name"));
        }
        if name.chars().all(|c| c.is_ascii_digit()) {
            let index = name.parse().unwrap_or(usize::MAX);
            return self.group(index, groups);
        }
        if !is_identifier(&name) {
            return Err(syntax_error(&format!("bad character in group name {name:?}")));
        }
        match groups.group_index(&name) {
            Some(index) => self.group(index, groups),
            None => Err(TemplateError::UnknownName(name)),
        }
    }
}

fn python_escape(d: char) -> Option<char> {
    Some(match d {
        'a' => '\x07',
        'b' => '\x08',
        'f' => '\x0c',
        'n' => '\n',
        'r' => '\r',
        't' => '\t',
        'v' => '\x0b',
        '\\' => '\\',
        _ => return None,
    })
}

fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c == '_' || c.is_alphabetic())
        && chars.all(|c| c == '_' || c.is_alphanumeric())
}

fn syntax_error(message: &str) -> TemplateError {
    TemplateError::Syntax(message.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expand(
        src: &str,
        syntax: TemplateSyntax,
        groups: &[Option<&str>],
        texts: &[Option<&str>],
    ) -> Result<String, TemplateError> {
        let t = Template::parse(src, syntax, groups)?;
        let mut out = String::new();
        t.expand(|i| texts.get(i).copied().flatten(), 4, &mut out);
        Ok(out)
    }

    #[test]
    fn python_rules() {
        let groups = [None, None, Some("k")];
        let texts = [Some("x=1"), None, Some("x")];
        let py = |s| expand(s, TemplateSyntax::Python, &groups, &texts);
        assert_eq!(py(r"<\g<0>>").unwrap(), "<x=1>");
        assert_eq!(py(r"[\g<k>:\1]").unwrap(), "[x:]");
        assert_eq!(py(r"$1 \$ $$").unwrap(), r"$1 \$ $$");
        assert_eq!(py(r"\n\t\\").unwrap(), "\n\t\\");
        assert_eq!(py(r"x\&y").unwrap(), r"x\&y");
        assert_eq!(py(r"\101\0\012").unwrap(), "A\0\n");
        assert!(matches!(py(r"\3"), Err(TemplateError::Syntax(_))));
        assert!(matches!(py(r"\g<w>"), Err(TemplateError::UnknownName(_))));
        assert!(matches!(py(r"\q"), Err(TemplateError::Syntax(_))));
        assert!(matches!(py("\\"), Err(TemplateError::Syntax(_))));
    }

    #[test]
    fn emacs_and_ned_rules() {
        let groups = [None, None, None];
        let texts = [Some("foo_bar"), Some("foo"), Some("_bar")];
        let emacs = |s| expand(s, TemplateSyntax::Emacs, &groups, &texts);
        assert_eq!(emacs(r"\2-\1").unwrap(), "_bar-foo");
        assert_eq!(emacs(r"x\&y\#\\").unwrap(), r"xfoo_bary4\");
        assert_eq!(emacs(r"[\5]").unwrap(), "[]");
        assert!(emacs(r"\n").is_err());
        // `\(?2:a\)\(b\)`: groups g2 and g3; Emacs' `\1` names no group.
        let numbered = [None, Some("g2"), Some("g3")];
        let numbered_texts = [Some("ab"), Some("a"), Some("b")];
        let expand_numbered = |s| expand(s, TemplateSyntax::Emacs, &numbered, &numbered_texts);
        assert_eq!(expand_numbered(r"\3\2[\1]").unwrap(), "ba[]");
        let ned = |s| expand(s, TemplateSyntax::Ned, &groups, &texts);
        assert_eq!(ned(r"\&:\g<2>:\#\n").unwrap(), "foo_bar:_bar:4\n");
        assert!(
            Template::parse("plain", TemplateSyntax::Ned, &groups[..])
                .unwrap()
                .is_literal()
        );
    }

    #[test]
    fn expressions_give_lua_sources_with_the_match_written_in() {
        let groups = [None, None, None];
        let texts = [Some("ab12"), Some("ab"), Some("12")];
        let group = |i: usize| texts.get(i).copied().flatten();
        let t = Template::parse(
            r#"<\,(\1:upper() .. (\#2 + \#))>"#,
            TemplateSyntax::Ned,
            &groups[..],
        )
        .expect("a template");
        assert!(t.has_expressions());
        assert_eq!(
            t.expression_sources(group, 4),
            [r#"("ab"):upper() .. (tonumber("12") + 4)"#]
        );
        let mut out = String::new();
        t.expand_with(group, 4, &["AB16".to_owned()], &mut out);
        assert_eq!(out, "<AB16>");
        let mut preview = String::new();
        t.expand(group, 4, &mut preview);
        assert_eq!(
            preview, r#"<\,(\1:upper() .. (\#2 + \#))>"#,
            "a preview shows the source"
        );
    }

    #[test]
    fn lua_long_strings_keep_parentheses_and_references_literal() {
        let t = Template::parse(
            r"\,([[)\1]] .. [==[(]=]\&\#]==] .. \1)",
            TemplateSyntax::Ned,
            &[None, None][..],
        )
        .unwrap();
        assert_eq!(
            t.expression_sources(|_| Some("x"), 2),
            [r#"[[)\1]] .. [==[(]=]\&\#]==] .. ("x")"#]
        );
        assert!(Template::parse(r"\,([=[x]])", TemplateSyntax::Ned, &[None][..]).is_err());
    }

    #[test]
    fn an_expressions_strings_and_parentheses_stay_lua() {
        let groups = [None, None];
        let t = Template::parse(
            r#"\,(string.format("%s)\1", \&))!"#,
            TemplateSyntax::Emacs,
            &groups[..],
        )
        .expect("a template");
        let texts = [Some("q\"x"), Some("q")];
        assert_eq!(
            t.expression_sources(|i| texts.get(i).copied().flatten(), 0),
            [r#"string.format("%s)\1", ("q\"x"))"#]
        );
        assert!(Template::parse(r"\,(1 + (2)", TemplateSyntax::Ned, &groups[..]).is_err());
        assert!(Template::parse(r"\,x", TemplateSyntax::Emacs, &groups[..]).is_err());
        assert!(
            Template::parse(r"\,(1)", TemplateSyntax::Python, &groups[..])
                .is_ok_and(|t| !t.has_expressions())
        );
    }
}
