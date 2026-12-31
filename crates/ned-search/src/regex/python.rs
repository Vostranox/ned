// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Translate Python `re` patterns and implement `re.finditer` iteration.

use std::ops::Range;

use ned_base::CancelToken;

use super::{RegexError, syntax};

const CANCEL_EVERY: usize = 256;

/// Escape uppercase letters so the translation cannot trigger smart case.
const ASCII_WORD: &str = r"0-9\x41-\x5aa-z_";

/// Verbose mode ignores literal spaces even inside classes.
const ASCII_SPACE: &str = r"\x20\t\n\r\x0c\x0b";

/// Use a union for ASCII complements because PCRE2 lacks nested classes. Exclude U+017F and
/// U+212A so folding cannot add ASCII `s` and `k`. This leaves those two non-ASCII letters
/// out of `[\W]`, unlike Python in ASCII mode.
const NON_ASCII: &str = r"\x{80}-\x{17e}\x{180}-\x{2129}\x{212b}-\x{10ffff}";

pub fn translate(p: &str) -> Result<String, RegexError> {
    let mut t = Translator {
        c: p.chars().collect(),
        i: 0,
        out: String::with_capacity(p.len() + 8),
        ascii: false,
        verbose: false,
        groups: Vec::new(),
    };
    t.run()?;
    Ok(t.out)
}

struct Translator {
    c: Vec<char>,
    i: usize,
    out: String,
    /// fancy-regex cannot switch to ASCII mode inline, so rewrite classes and boundaries.
    ascii: bool,
    verbose: bool,
    /// The character and verbose modes outside each open group.
    groups: Vec<(bool, bool)>,
}

impl Translator {
    fn run(&mut self) -> Result<(), RegexError> {
        while let Some(&ch) = self.c.get(self.i) {
            match ch {
                '[' => self.class()?,
                '\\' => self.escape()?,
                '(' if self.c.get(self.i + 1) == Some(&'?') => self.extension()?,
                '#' if self.verbose => self.comment(),
                '(' | ')' => {
                    if ch == '(' {
                        self.open_group();
                    } else if let Some((ascii, verbose)) = self.groups.pop() {
                        self.ascii = ascii;
                        self.verbose = verbose;
                    }
                    self.out.push(ch);
                    self.i += 1;
                }
                '{' => self.interval(),
                '}' => {
                    self.out.push_str(r"\}");
                    self.i += 1;
                }
                _ => {
                    self.out.push(ch);
                    self.i += 1;
                }
            }
        }
        Ok(())
    }

    fn open_group(&mut self) {
        self.groups.push((self.ascii, self.verbose));
    }

    fn comment(&mut self) {
        while self.c.get(self.i).is_some_and(|&c| c != '\n') {
            self.i += 1;
        }
    }

    fn rest(&self) -> String {
        self.c[self.i..].iter().collect()
    }

    /// Escape Rust set operators that Python treats literally.
    fn class(&mut self) -> Result<(), RegexError> {
        self.out.push('[');
        self.i += 1;
        if self.c.get(self.i) == Some(&'^') {
            self.out.push('^');
            self.i += 1;
        }
        if self.c.get(self.i) == Some(&']') {
            self.out.push_str(r"\]");
            self.i += 1;
        }
        while let Some(&ch) = self.c.get(self.i) {
            self.i += 1;
            match ch {
                ']' => {
                    self.out.push(']');
                    return Ok(());
                }
                '\\' => {
                    let Some(&d) = self.c.get(self.i) else { break };
                    self.i += 1;
                    match (self.ascii, d) {
                        (_, 'u' | 'U') => {
                            let escape = self.hex_escape(d)?;
                            self.out.push_str(&escape);
                        }
                        (true, 'w') => self.out.push_str(ASCII_WORD),
                        (true, 'd') => self.out.push_str("0-9"),
                        (true, 's') => self.out.push_str(ASCII_SPACE),
                        (true, 'W' | 'D' | 'S') => {
                            self.out.push('\\');
                            self.out.push(d);
                            self.out.push_str(NON_ASCII);
                        }
                        _ => {
                            self.out.push('\\');
                            self.out.push(d);
                        }
                    }
                }
                '[' | '&' | '~' => {
                    self.out.push('\\');
                    self.out.push(ch);
                }
                '-' if self.c.get(self.i) == Some(&'-') => self.out.push_str(r"-\"),
                _ => self.out.push(ch),
            }
        }
        Err(RegexError::Syntax("unterminated character set".to_owned()))
    }

    fn escape(&mut self) -> Result<(), RegexError> {
        let Some(&d) = self.c.get(self.i + 1) else {
            return Err(RegexError::Syntax("bad escape (end of pattern)".to_owned()));
        };
        self.i += 2;
        let ascii_boundary = |negated: bool| {
            let w = format!("[{ASCII_WORD}]");
            if negated {
                format!("(?:(?<={w})(?={w})|(?<!{w})(?!{w}))")
            } else {
                format!("(?:(?<={w})(?!{w})|(?<!{w})(?={w}))")
            }
        };
        let text = match d {
            'Z' => r"\z".to_owned(),
            'w' if self.ascii => format!("[{ASCII_WORD}]"),
            'W' if self.ascii => format!("[^{ASCII_WORD}]"),
            'd' if self.ascii => "[0-9]".to_owned(),
            'D' if self.ascii => "[^0-9]".to_owned(),
            's' if self.ascii => format!("[{ASCII_SPACE}]"),
            'S' if self.ascii => format!("[^{ASCII_SPACE}]"),
            'b' if self.ascii => ascii_boundary(false),
            'B' if self.ascii => ascii_boundary(true),
            'u' | 'U' => self.hex_escape(d)?,
            '0' => self.octal_escape(),
            '1'..='9' => self.numeric_escape(d)?,
            'N' => return Err(RegexError::Unsupported(r"\N{name}".to_owned())),
            other => format!("\\{other}"),
        };
        self.out.push_str(&text);
        Ok(())
    }

    fn octal_escape(&mut self) -> String {
        let digits: String = self.c[self.i..]
            .iter()
            .take(2)
            .take_while(|c| c.is_digit(8))
            .collect();
        self.i += digits.len();
        let value = u32::from_str_radix(&digits, 8).unwrap_or(0);
        format!("\\x{{{value:x}}}")
    }

    /// Three octal digits encode a character. Otherwise group the one- or two-digit reference
    /// so any following digit stays literal.
    fn numeric_escape(&mut self, d: char) -> Result<String, RegexError> {
        let octal = |c: Option<&char>| c.is_some_and(|c| c.is_digit(8));
        let next = self.c.get(self.i);
        if d.is_digit(8) && octal(next) && octal(self.c.get(self.i + 1)) {
            let digits: String = std::iter::once(d)
                .chain(self.c[self.i..self.i + 2].iter().copied())
                .collect();
            self.i += 2;
            let value = u32::from_str_radix(&digits, 8).unwrap_or(u32::MAX);
            if value > 0o377 {
                return Err(RegexError::Syntax(format!(
                    "octal escape value \\{digits} outside of range 0-0o377"
                )));
            }
            return Ok(format!("\\x{{{value:x}}}"));
        }
        let mut group = String::from(d);
        if let Some(&second) = next.filter(|c| c.is_ascii_digit()) {
            group.push(second);
            self.i += 1;
        }
        Ok(if self.c.get(self.i).is_some_and(char::is_ascii_digit) {
            format!("(?:\\{group})")
        } else {
            format!("\\{group}")
        })
    }

    fn hex_escape(&mut self, kind: char) -> Result<String, RegexError> {
        let end = self.i + if kind == 'u' { 4 } else { 8 };
        let digits = self
            .c
            .get(self.i..end)
            .filter(|s| s.iter().all(char::is_ascii_hexdigit))
            .ok_or_else(|| RegexError::Syntax(format!("incomplete escape \\{kind}")))?;
        let hex: String = digits.iter().collect();
        self.i = end;
        Ok(format!("\\x{{{hex}}}"))
    }

    /// Drop `a` after rewriting and `u` because Unicode is the default.
    fn extension(&mut self) -> Result<(), RegexError> {
        let rest = self.rest();
        if rest.starts_with("(?#") {
            let end = rest
                .find(')')
                .ok_or_else(|| RegexError::Syntax("missing ), unterminated comment".into()))?;
            self.i += rest[..=end].chars().count();
            return Ok(());
        }
        if let Some(cond) = rest.strip_prefix("(?(") {
            self.open_group();
            let end = cond
                .find(')')
                .ok_or_else(|| RegexError::Syntax("missing ), unterminated name".into()))?;
            let name = &cond[..end];
            if name.chars().all(|x| x.is_ascii_digit()) {
                self.out.push_str(&format!("(?({name})"));
            } else {
                self.out.push_str(&format!("(?(<{name}>)"));
            }
            self.i += 3 + name.chars().count() + 1;
            return Ok(());
        }
        let flags: String = rest[2..]
            .chars()
            .take_while(|x| "aiLmsux-".contains(*x))
            .collect();
        let after = rest[2 + flags.len()..].chars().next();
        if flags.is_empty() || !matches!(after, Some(')' | ':')) {
            self.open_group();
            self.out.push('(');
            self.i += 1;
            return Ok(());
        }
        if flags.contains('L') {
            return Err(RegexError::Unsupported("the locale flag (?L)".to_owned()));
        }
        if after == Some(':') {
            self.open_group();
        }
        if flags.contains('a') {
            self.ascii = true;
        } else if flags.contains('u') {
            self.ascii = false;
        }
        // `x` before a `-` turns verbose mode on, after it off.
        match flags.split_once('-') {
            Some((_, off)) if off.contains('x') => self.verbose = false,
            Some((on, _)) if on.contains('x') => self.verbose = true,
            None if flags.contains('x') => self.verbose = true,
            _ => {}
        }
        let kept: String = flags.chars().filter(|x| *x != 'a' && *x != 'u').collect();
        let kept = kept.trim_end_matches('-');
        match after {
            Some(')') if !kept.is_empty() => self.out.push_str(&format!("(?{kept})")),
            Some(':') => self.out.push_str(&format!("(?{kept}:")),
            _ => {}
        }
        self.i += 2 + flags.chars().count() + 1;
        Ok(())
    }

    /// `{` starts a quantifier only as `{m}`, `{m,}`, `{m,n}` or `{,n}`; otherwise it is a literal.
    fn interval(&mut self) {
        let rest = self.rest();
        let quantifier = rest.find('}').and_then(|end| {
            let body = &rest[1..end];
            syntax::is_interval_body(body).then(|| (end, body.to_owned()))
        });
        match quantifier {
            Some((end, body)) => {
                let body = match body.strip_prefix(',') {
                    Some(hi) => format!("0,{hi}"),
                    None => body,
                };
                self.out.push_str(&format!("{{{body}}}"));
                self.i += rest[..=end].chars().count();
            }
            None => {
                self.out.push_str(r"\{");
                self.i += 1;
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FindError {
    #[error(transparent)]
    Regex(#[from] RegexError),
    #[error("search cancelled")]
    Cancelled,
}

/// Python 3.7+ allows only a non-empty match to follow an empty one at the same position.
/// Build `nonempty` with `find_not_empty`, or pass `None` if only empty matches are possible.
/// Reuse a later non-empty match across probes to avoid rescanning the same suffix.
pub fn finditer(
    re: &fancy_regex::Regex,
    nonempty: Option<&fancy_regex::Regex>,
    text: &str,
    cancel: &CancelToken,
) -> Result<Vec<Range<usize>>, FindError> {
    let fancy = |e| FindError::Regex(RegexError::from_fancy(e));
    let mut out = Vec::new();
    let mut pos = 0usize;
    let mut last_empty_at = None;
    // The leftmost non-empty match at or after the position of the last probe; `Some(None)`: none at all.
    let mut probe: Option<Option<Range<usize>>> = None;
    let mut steps = 0usize;
    while pos <= text.len() {
        steps += 1;
        if steps.is_multiple_of(CANCEL_EVERY) && cancel.is_cancelled() {
            return Err(FindError::Cancelled);
        }
        let Some(m) = re.find_from_pos(text, pos).map_err(fancy)? else {
            break;
        };
        if m.start() == m.end() && last_empty_at == Some(m.start()) {
            if let Some(ne) = nonempty {
                let stale = match &probe {
                    None => true,
                    Some(Some(found)) => found.start < pos,
                    Some(None) => false,
                };
                if stale {
                    probe = Some(ne.find_from_pos(text, pos).map_err(fancy)?.map(|m| m.range()));
                }
                if let Some(Some(found)) = &probe
                    && found.start == pos
                {
                    out.push(found.clone());
                    pos = found.end;
                    last_empty_at = None;
                    continue;
                }
            }
            match text[pos..].chars().next() {
                Some(ch) => pos += ch.len_utf8(),
                None => break,
            }
            continue;
        }
        last_empty_at = (m.start() == m.end()).then_some(m.start());
        out.push(m.start()..m.end());
        pos = m.end();
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_escapes_require_all_their_hex_digits() {
        for pattern in [r"\u41", r"\U000041", r"\u00é9", r"\U0000x041", r"[\u41]"] {
            assert!(
                matches!(translate(pattern), Err(RegexError::Syntax(_))),
                "{pattern}"
            );
        }
        assert_eq!(translate(r"\u0041\U00000041").unwrap(), r"\x{0041}\x{00000041}");
        assert_eq!(translate(r"[\u0041]").unwrap(), r"[\x{0041}]");
    }

    #[test]
    fn ascii_classes_mean_the_same_on_every_engine() {
        use crate::grep::{GrepOptions, GrepQuery};
        use crate::regex::{CaseMode, Context, Pattern, Syntax};

        let python = |kind: char, c: char| match kind.to_ascii_lowercase() {
            'w' => c.is_ascii_alphanumeric() || c == '_',
            'd' => c.is_ascii_digit(),
            _ => " \t\n\r\x0c\x0b".contains(c),
        } != kind.is_ascii_uppercase();
        let chars = "akKsS_5 \t!é\u{663}\u{2003}\u{a0}";
        for kind in ['w', 'W', 'd', 'D', 's', 'S'] {
            for negated in [false, true] {
                let class = format!("[{}\\{kind}]", if negated { "^" } else { "" });
                for case in [CaseMode::Exact, CaseMode::Fold] {
                    for c in chars.chars() {
                        let want = python(kind, c) != negated;
                        let text = format!("{c}x");
                        let buffer = format!("(?ax)^{class}x");
                        let p = Pattern::compile(&buffer, Syntax::Python, case, Context::Buffer).unwrap();
                        assert_eq!(
                            p.matcher().unwrap().is_match(text.as_bytes()).unwrap(),
                            want,
                            "{buffer} on {c:?}"
                        );
                        let options = GrepOptions {
                            case,
                            ..GrepOptions::default()
                        };
                        for word in [format!("(?ax)^{class}x"), format!("(?ax)^{class}(?=x)")] {
                            let q = GrepQuery::new(&[translate(&word).unwrap().as_str()], &options).unwrap();
                            assert_eq!(
                                !q.highlight(text.as_bytes()).is_empty(),
                                want,
                                "grep {word} on {c:?}"
                            );
                        }
                        // fd and external rg read the translation directly in Rust syntax.
                        let word = format!("(?ax)^{class}x");
                        let external = regex::RegexBuilder::new(&translate(&word).unwrap())
                            .case_insensitive(case == CaseMode::Fold)
                            .build()
                            .unwrap();
                        assert_eq!(external.is_match(&text), want, "external {word} on {c:?}");
                    }
                }
            }
        }
        let smart = GrepQuery::new(
            &[translate(r"(?a)foo[\W]").unwrap().as_str()],
            &GrepOptions::default(),
        )
        .unwrap();
        assert!(
            !smart.highlight(b"FOO!").is_empty(),
            "the class adds no uppercase letter"
        );
        let smart = GrepQuery::new(
            &[translate(r"(?a)foo\w").unwrap().as_str()],
            &GrepOptions::default(),
        )
        .unwrap();
        assert!(
            !smart.highlight(b"FOOD").is_empty(),
            "the class adds no uppercase letter"
        );
    }

    #[test]
    fn verbose_comments_hold_no_groups_or_escapes() {
        for (pattern, yes, no) in [
            ("(?x)(?a:\\w # )\n\\w)", "ab", "aé"),
            ("(?x)a # \\u12\nb", "ab", "a"),
            ("(?x:a # )\n)(?a:\\w)", "aa", "aé"),
            ("(?x)(?-x:a #)b", "a #b", "ab"),
        ] {
            let translated = translate(pattern).unwrap();
            let re = fancy_regex::Regex::new(&translated).unwrap();
            assert!(re.is_match(yes).unwrap(), "{pattern} as {translated} on {yes}");
            assert!(!re.is_match(no).unwrap(), "{pattern} as {translated} on {no}");
        }
    }

    #[test]
    fn empty_matches_cost_no_rescans() {
        let re = fancy_regex::Regex::new("x*").unwrap();
        let ne = fancy_regex::RegexBuilder::new("x*")
            .find_not_empty(true)
            .build()
            .ok();
        let text = format!("{}xx", "a".repeat(50_000));
        for input in ["axx", text.as_str()] {
            let end = input.len();
            let spans = finditer(&re, ne.as_ref(), input, &CancelToken::never()).unwrap();
            assert_eq!(spans.len(), end, "input length {end}");
            assert_eq!(spans[0], 0..0, "input length {end}");
            assert_eq!(spans[end - 2], end - 2..end, "input length {end}");
            assert_eq!(spans[end - 1], end..end, "input length {end}");
        }
        let cancelled = CancelToken::detached();
        cancelled.cancel();
        assert_eq!(
            finditer(&re, ne.as_ref(), &text, &cancelled),
            Err(FindError::Cancelled)
        );
    }
}
