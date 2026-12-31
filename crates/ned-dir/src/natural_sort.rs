// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Compare digit runs numerically unless either starts with zero. Then compare digit by digit
//! so `1.010` sorts before `1.02`. Byte order breaks ties after case folding.

use std::cmp::Ordering;

use ned_core::registry::{RegisterError, Registrar};

pub fn compare(a: &str, b: &str) -> Ordering {
    natural(a, b).then_with(|| a.as_bytes().cmp(b.as_bytes()))
}

struct Reader<I: Iterator<Item = char>> {
    chars: I,
    at: Option<char>,
}

impl<I: Iterator<Item = char>> Reader<I> {
    fn new(mut chars: I) -> Self {
        let at = chars.next();
        Reader { chars, at }
    }

    fn next(&mut self) {
        self.at = self.chars.next();
    }

    fn digit(&self) -> Option<u32> {
        self.at.and_then(|c| c.to_digit(10))
    }

    fn skip_space(&mut self) {
        while self.at.is_some_and(char::is_whitespace) {
            self.next();
        }
    }
}

/// Using `char::to_lowercase` even for ASCII made a 10 000-entry sort four times slower.
struct Lower<'a> {
    chars: std::str::Chars<'a>,
    /// One character can lowercase to several.
    rest: Option<std::char::ToLowercase>,
}

impl<'a> Lower<'a> {
    fn new(name: &'a str) -> Self {
        Lower {
            chars: name.chars(),
            rest: None,
        }
    }
}

impl Iterator for Lower<'_> {
    type Item = char;

    fn next(&mut self) -> Option<char> {
        if let Some(c) = self.rest.as_mut().and_then(Iterator::next) {
            return Some(c);
        }
        self.rest = None;
        let c = self.chars.next()?;
        if c.is_ascii() {
            return Some(c.to_ascii_lowercase());
        }
        let mut lower = c.to_lowercase();
        let first = lower.next();
        self.rest = Some(lower);
        first
    }
}

fn natural(a: &str, b: &str) -> Ordering {
    let mut a = Reader::new(Lower::new(a));
    let mut b = Reader::new(Lower::new(b));
    loop {
        a.skip_space();
        b.skip_space();
        let (x, y) = match (a.at, b.at) {
            (None, None) => return Ordering::Equal,
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            (Some(x), Some(y)) => (x, y),
        };
        if let (Some(dx), Some(dy)) = (a.digit(), b.digit()) {
            let order = if dx == 0 || dy == 0 {
                fraction(&mut a, &mut b)
            } else {
                integer(&mut a, &mut b)
            };
            if order != Ordering::Equal {
                return order;
            }
            // Both readers already point past the digits. Advancing again would skip a character.
            continue;
        }
        if x != y {
            return x.cmp(&y);
        }
        a.next();
        b.next();
    }
}

fn integer<I: Iterator<Item = char>, J: Iterator<Item = char>>(
    a: &mut Reader<I>,
    b: &mut Reader<J>,
) -> Ordering {
    let mut first = Ordering::Equal;
    loop {
        match (a.digit(), b.digit()) {
            (Some(x), Some(y)) => {
                if first == Ordering::Equal {
                    first = x.cmp(&y);
                }
            }
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            (None, None) => return first,
        }
        a.next();
        b.next();
    }
}

fn fraction<I: Iterator<Item = char>, J: Iterator<Item = char>>(
    a: &mut Reader<I>,
    b: &mut Reader<J>,
) -> Ordering {
    loop {
        match (a.digit(), b.digit()) {
            (Some(x), Some(y)) if x != y => return x.cmp(&y),
            (Some(_), Some(_)) => {}
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            (None, None) => return Ordering::Equal,
        }
        a.next();
        b.next();
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_sort_in_natural_order() {
        let cases: &[(&str, &[&str])] = &[
            ("numbers", &["a", "a0", "a1", "a1a", "a1b", "a2", "a10", "a20"]),
            ("several numbers", &["x2-g8", "x2-y7", "x2-y8", "x8-y8"]),
            ("suffixes", &["file.1", "file.2", "file.10"]),
            ("fractions", &["1.001", "1.002", "1.010", "1.02", "1.1", "1.3"]),
            ("case", &["a", "a9", "A10", "B", "big"]),
            ("byte order breaks ties", &["A", "a"]),
            ("mixed case", &["Dir2", "dir10", "dirA"]),
            ("accents", &["Äb", "äc", "Ö"]),
            ("i with a combining dot", &["ib", "İa"]),
            ("spaces", &["a 1", "a2"]),
            ("spaces between parts", &["pic 4 else", "pic4  last", "pic5"]),
            ("dot entries", &["-x", ".", "..", ".hidden", "0", "_under"]),
        ];
        for (rule, names) in cases {
            for (i, a) in names.iter().enumerate() {
                for (j, b) in names.iter().enumerate() {
                    assert_eq!(compare(a, b), i.cmp(&j), "{rule} {a:?} against {b:?}");
                }
            }
        }
    }
}
