// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Translate Emacs regexps using the standard syntax table. `_` is a symbol constituent,
//! while `$` and `%` are word constituents.
//! One explicit group number makes every capture a named `gN` group. Backreferences and
//! replacement templates must use those names.

use std::fmt::Write as _;
use std::sync::LazyLock;

use super::{RegexError, standard};

static WORD: LazyLock<String> = LazyLock::new(|| class("0-9A-Za-z$%", &standard::WORD));

static SYMBOL: LazyLock<String> = LazyLock::new(|| class(r"_\-+*/&|<>=", &standard::SYMBOL));

/// Emacs counts non-whitespace ASCII control characters as punctuation.
static PUNCT: LazyLock<String> =
    LazyLock::new(|| class(r"\x00-\x08\x0b\x0e-\x1f!#',.:;?@\^`~\x7f", &standard::PUNCT));

static WHITESPACE: LazyLock<String> = LazyLock::new(|| class(r"\t\n\f\r ", &standard::WHITESPACE));

static OPEN: LazyLock<String> = LazyLock::new(|| class(r"(\[{", &standard::OPEN));

static CLOSE: LazyLock<String> = LazyLock::new(|| class(r")\]}", &standard::CLOSE));

fn class(ascii: &str, runs: &[(u32, u32)]) -> String {
    let mut inside = String::from(ascii);
    for &(first, last) in runs {
        let _ = write!(inside, r"\x{{{first:x}}}");
        if last != first {
            let _ = write!(inside, r"-\x{{{last:x}}}");
        }
    }
    inside
}

pub fn group_name(n: usize) -> String {
    format!("g{n}")
}

/// Word and symbol classes are closed under case folding. Folding them again costs
/// milliseconds per keystroke.
fn unfolded_class(inside: &str, negated: bool) -> String {
    format!("(?-i:[{}{inside}])", if negated { "^" } else { "" })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Translated {
    pub pattern: String,
    pub needs_fancy: bool,
}

/// In item mode, `` \` `` and `\'` anchor to each picker candidate's line.
pub fn translate(re: &str, item_mode: bool) -> Result<Translated, RegexError> {
    let chars: Vec<char> = re.chars().collect();
    let mut t = Translator {
        numbered: numbers_groups(&chars),
        chars,
        i: 0,
        out: String::with_capacity(re.len() * 2),
        needs_fancy: false,
        at_start: true,
        atom: None,
        quantified: false,
        groups: Vec::new(),
        max_group: 0,
        defined: Vec::new(),
        item_mode,
    };
    t.run()?;
    Ok(Translated {
        pattern: t.out,
        needs_fancy: t.needs_fancy,
    })
}

struct Translator {
    chars: Vec<char>,
    i: usize,
    out: String,
    needs_fancy: bool,
    /// `^` anchors only at the start of a branch.
    at_start: bool,
    /// After an anchor there is no repeatable atom, so a repetition operator is literal.
    atom: Option<usize>,
    quantified: bool,
    /// Where each open group starts in `out`, with its Emacs number when it captures.
    groups: Vec<(usize, Option<usize>)>,
    max_group: usize,
    defined: Vec<usize>,
    numbered: bool,
    item_mode: bool,
}

fn numbers_groups(chars: &[char]) -> bool {
    let mut i = 0;
    while i + 3 < chars.len() {
        if chars[i] == '\\' {
            if chars[i + 1] == '(' && chars[i + 2] == '?' && chars[i + 3].is_ascii_digit() {
                return true;
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    false
}

impl Translator {
    fn run(&mut self) -> Result<(), RegexError> {
        while let Some(&c) = self.chars.get(self.i) {
            self.i += 1;
            match c {
                '^' if self.at_start => self.anchor("(?m:^)"),
                '$' if self.dollar_anchors() => self.anchor("(?m:$)"),
                '*' | '+' | '?' if self.atom.is_some() && !self.at_start => self.repetition(c),
                '.' => self.atom_text("."),
                '[' => {
                    let class = self.bracket()?;
                    self.atom_text(&class);
                }
                '\\' => self.escape()?,
                other => self.literal(other),
            }
        }
        Ok(())
    }

    /// `$` anchors at the end of the regexp and before `\)` or `\|`.
    fn dollar_anchors(&self) -> bool {
        match self.chars.get(self.i) {
            None => true,
            Some('\\') => matches!(self.chars.get(self.i + 1), Some(')' | '|')),
            Some(_) => false,
        }
    }

    fn anchor(&mut self, text: &str) {
        self.out.push_str(text);
        self.atom = None;
        self.at_start = false;
    }

    fn atom_text(&mut self, text: &str) {
        self.atom = Some(self.out.len());
        self.quantified = false;
        self.out.push_str(text);
        self.at_start = false;
    }

    fn literal(&mut self, c: char) {
        let mut buf = [0u8; 4];
        self.atom_text(&regex_syntax::escape(c.encode_utf8(&mut buf)));
    }

    /// A run of `*`, `+` and `?` is one operator. A leading `?` or any `*` allows zero
    /// repetitions. Any `*` or `+` allows many. A `?` after an operator makes it lazy.
    fn repetition(&mut self, first: char) {
        let (mut zero, mut many, mut lazy) = (first != '+', first != '?', false);
        while let Some(&c @ ('*' | '+' | '?')) = self.chars.get(self.i) {
            if c == '?' {
                lazy = true;
            } else {
                zero |= c == '*';
                many = true;
            }
            self.i += 1;
        }
        self.wrap_if_quantified();
        self.out.push(match (zero, many) {
            (true, true) => '*',
            (false, true) => '+',
            _ => '?',
        });
        if lazy {
            self.out.push('?');
        }
        self.quantified = true;
    }

    /// An operator after an interval or another operator repeats the whole repetition in Emacs, so the
    /// atom with its operator becomes a group (`a\{2\}?` → `(?:a{2})?`).
    fn wrap_if_quantified(&mut self) {
        if let (true, Some(start)) = (self.quantified, self.atom) {
            self.out.insert_str(start, "(?:");
            self.out.push(')');
        }
    }

    fn escape(&mut self) -> Result<(), RegexError> {
        let Some(&d) = self.chars.get(self.i) else {
            return Err(RegexError::Syntax("Trailing backslash".to_owned()));
        };
        self.i += 1;
        match d {
            '(' => self.open_group()?,
            ')' => {
                self.out.push(')');
                self.atom = Some(self.groups.pop().map_or(0, |(start, _)| start));
                self.quantified = false;
                self.at_start = false;
            }
            '|' => {
                self.out.push('|');
                self.at_start = true;
                self.atom = None;
            }
            '{' => self.interval()?,
            '1'..='9' => self.backreference(d as usize - '0' as usize)?,
            'w' => self.atom_text(&unfolded_class(&WORD, false)),
            'W' => self.atom_text(&unfolded_class(&WORD, true)),
            's' | 'S' => self.syntax_class(d == 's')?,
            '`' => self.anchor(if self.item_mode { "^" } else { r"\A" }),
            '\'' => self.anchor(if self.item_mode { "$" } else { r"\z" }),
            '<' | '>' | 'b' | 'B' => {
                self.anchor(&boundary(d, &unfolded_class(&WORD, false)));
                self.needs_fancy = true;
            }
            '_' => {
                let side = self.chars.get(self.i).copied();
                self.i += 1;
                let symbol = unfolded_class(&format!("{}{}", *WORD, *SYMBOL), false);
                match side {
                    Some(side @ ('<' | '>')) => self.anchor(&boundary(side, &symbol)),
                    _ => return Err(RegexError::Syntax(r"Invalid \_ construct".to_owned())),
                }
                self.needs_fancy = true;
            }
            '=' => return Err(RegexError::Unsupported(r"\= (point)".to_owned())),
            'c' | 'C' => return Err(RegexError::Unsupported(format!(r"the category \{d}"))),
            // Any other escaped character is itself: `\.`, `\[`, and also `\n`, which is the letter n.
            other => self.literal(other),
        }
        Ok(())
    }

    /// Implicit numbers follow the largest group number so far.
    fn open_group(&mut self) -> Result<(), RegexError> {
        let start = self.out.len();
        let number = if self.chars.get(self.i) == Some(&'?') {
            let digits: String = self.chars[self.i + 1..]
                .iter()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            let colon = self.i + 1 + digits.len();
            if self.chars.get(colon) != Some(&':') {
                return Err(RegexError::Syntax(r"Invalid \(? group".to_owned()));
            }
            self.i = colon + 1;
            if digits.is_empty() {
                self.out.push_str("(?:");
                None
            } else {
                let n = digits
                    .parse::<usize>()
                    .ok()
                    .filter(|&n| n > 0)
                    .ok_or_else(|| RegexError::Syntax(r"Invalid \(? group".to_owned()))?;
                Some(n)
            }
        } else {
            Some(
                self.max_group
                    .checked_add(1)
                    .ok_or_else(|| RegexError::Syntax(r"Invalid \(? group".to_owned()))?,
            )
        };
        if let Some(n) = number {
            if self.defined.contains(&n) {
                // Emacs lets the later group win; the Rust syntax has no two groups of one name.
                return Err(RegexError::Unsupported(format!("group number {n} used twice")));
            }
            self.defined.push(n);
            self.max_group = self.max_group.max(n);
            if self.numbered {
                self.out.push_str(&format!("(?P<{}>", group_name(n)));
            } else {
                self.out.push('(');
            }
        }
        self.groups.push((start, number));
        self.at_start = true;
        self.atom = None;
        Ok(())
    }

    /// `\N`: Emacs refuses a group past the largest number so far or one still open; a group under that
    /// number that never opened never matches.
    fn backreference(&mut self, n: usize) -> Result<(), RegexError> {
        if n > self.max_group || self.groups.iter().any(|&(_, open)| open == Some(n)) {
            return Err(RegexError::Syntax("Invalid back reference".to_owned()));
        }
        let text = match (self.numbered, self.defined.contains(&n)) {
            (false, _) => format!("\\{n}"),
            (true, true) => format!("\\k<{}>", group_name(n)),
            (true, false) => "(?!)".to_owned(),
        };
        self.atom_text(&text);
        self.needs_fancy = true;
        Ok(())
    }

    fn interval(&mut self) -> Result<(), RegexError> {
        let close = (self.i..self.chars.len().saturating_sub(1))
            .find(|&j| self.chars[j] == '\\' && self.chars[j + 1] == '}')
            .ok_or_else(|| RegexError::Syntax(r"Unmatched \{".to_owned()))?;
        if self.atom.is_none() || self.at_start {
            return Err(RegexError::Syntax(
                "Invalid preceding regular expression".to_owned(),
            ));
        }
        let body: String = self.chars[self.i..close].iter().collect();
        if !body.chars().all(|c| c.is_ascii_digit() || c == ',') || body.matches(',').count() > 1 {
            return Err(RegexError::Syntax(r"Invalid content of \{\}".to_owned()));
        }
        let body = match body.strip_prefix(',') {
            Some(max) => format!("0,{max}"),
            None if body.is_empty() => "0".to_owned(),
            None => body,
        };
        self.wrap_if_quantified();
        self.out.push_str(&format!("{{{body}}}"));
        self.quantified = true;
        self.i = close + 2;
        Ok(())
    }

    /// Syntax classes ignore case folding.
    fn syntax_class(&mut self, positive: bool) -> Result<(), RegexError> {
        let Some(&k) = self.chars.get(self.i) else {
            return Err(RegexError::Syntax("Invalid syntax designator".to_owned()));
        };
        self.i += 1;
        let inside = match k {
            '-' | ' ' => WHITESPACE.as_str(),
            'w' => WORD.as_str(),
            '_' => SYMBOL.as_str(),
            '.' => PUNCT.as_str(),
            '(' => OPEN.as_str(),
            ')' => CLOSE.as_str(),
            '"' => "\"",
            '\\' => r"\\",
            other => return Err(RegexError::Unsupported(format!(r"the syntax class \s{other}"))),
        };
        self.atom_text(&unfolded_class(inside, !positive));
        Ok(())
    }

    /// An Emacs bracket expression from just after its `[`: `]` first is literal, `\` is literal, `-`
    /// first or last is literal, `[:class:]` names a class.
    fn bracket(&mut self) -> Result<String, RegexError> {
        let mut out = String::from("[");
        if self.chars.get(self.i) == Some(&'^') {
            out.push('^');
            self.i += 1;
        }
        let mut first = true;
        let mut after_char = false;
        loop {
            let Some(&c) = self.chars.get(self.i) else {
                return Err(RegexError::Syntax("Unmatched [ or [^".to_owned()));
            };
            if c == ']' && !first {
                self.i += 1;
                break;
            }
            first = false;
            if c == '['
                && self.chars.get(self.i + 1) == Some(&':')
                && let Some(class) = self.named_class()?
            {
                out.push_str(class);
                after_char = false;
                continue;
            }
            let range = c == '-' && after_char && self.chars.get(self.i + 1).is_some_and(|&n| n != ']');
            if range {
                out.push('-');
                after_char = false;
            } else {
                if matches!(c, '\\' | '[' | ']' | '^' | '&' | '~' | '-') {
                    out.push('\\');
                }
                out.push(c);
                after_char = true;
            }
            self.i += 1;
        }
        out.push(']');
        Ok(out)
    }

    /// Without a closing `:]`, Emacs treats the opening `[` as literal.
    fn named_class(&mut self) -> Result<Option<&'static str>, RegexError> {
        let rest = &self.chars[self.i + 2..];
        let Some(end) = rest.windows(2).position(|w| w == [':', ']']) else {
            return Ok(None);
        };
        let name: String = rest[..end].iter().collect();
        let class = match name.as_str() {
            "alpha" => r"\p{Alphabetic}",
            "alnum" => r"\p{Alphabetic}\p{Nd}",
            "digit" => "0-9",
            "xdigit" => "0-9A-Fa-f",
            "space" => r"\t\n\r\f ",
            "blank" => r"\t\p{Zs}",
            "upper" => r"\p{Lu}",
            "lower" => r"\p{Ll}",
            "punct" => r"!-/:-@\[-`{-~\p{P}\p{S}",
            "cntrl" => r"\x00-\x1f",
            "graph" => r"!-~\x{a1}-\x{10ffff}",
            "print" => r" -~\x{a0}-\x{10ffff}",
            "word" => WORD.as_str(),
            "ascii" | "unibyte" => r"\x00-\x7f",
            "nonascii" | "multibyte" => r"\x{80}-\x{10ffff}",
            _ => {
                return Err(RegexError::Syntax(format!(
                    "Invalid character class name [:{name}:]"
                )));
            }
        };
        self.i += 2 + end + 2;
        Ok(Some(class))
    }
}

fn boundary(kind: char, class: &str) -> String {
    match kind {
        '<' => format!("(?<!{class})(?={class})"),
        '>' => format!("(?<={class})(?!{class})"),
        'b' => format!("(?:(?<!{class})(?={class})|(?<={class})(?!{class}))"),
        _ => format!("(?:(?<={class})(?={class})|(?<!{class})(?!{class}))"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ned(re: &str) -> String {
        translate(re, false).unwrap().pattern
    }

    #[test]
    fn groups_keep_their_emacs_numbers() {
        assert_eq!(ned(r"\(a\)\(b\)\2"), r"(a)(b)\2");
        assert_eq!(ned(r"\(?2:a\)\(b\)\2"), r"(?P<g2>a)(?P<g3>b)\k<g2>");
        assert_eq!(ned(r"\(?3:a\)\1"), r"(?P<g3>a)(?!)");
        let error = |re| translate(re, false).err();
        assert!(matches!(error(r"\(a\2\)"), Some(RegexError::Syntax(_))));
        assert!(matches!(error(r"\(a\1\)"), Some(RegexError::Syntax(_))));
        assert!(matches!(
            error(r"\(?1:a\)\|\(?1:b\)"),
            Some(RegexError::Unsupported(_))
        ));
    }
}
