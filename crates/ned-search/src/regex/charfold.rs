// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Character folding is asymmetric. `e` matches `é`, but `é` matches only itself and its decomposed form.
//! `charfold.txt` comes from Emacs 32's `char-fold-table` via `dump-charfold.el`.
//! `T` lists variants and `M` maps a character plus suffix to a ligature. Code points are hexadecimal,
//! joined by `+` for strings.

use std::sync::LazyLock;

/// The table, as dumped from Emacs, sorted bytewise.
const TABLE: &str = include_str!("charfold.txt");

/// Omit ligature branches for longer strings to limit the size of the regexp.
const LIGATURE_LIMIT: usize = 50;

#[derive(Debug, Default)]
struct Entry {
    regex: Option<String>,
    /// `(suffix, ligature)`: the character followed by `suffix` also matches `ligature`.
    ligatures: Vec<(Vec<char>, char)>,
}

static LINES: LazyLock<Vec<&'static str>> = LazyLock::new(|| TABLE.lines().collect());

fn lines_of(kind: char, c: char) -> impl Iterator<Item = &'static str> {
    let key = format!("{kind} {:x} ", u32::from(c));
    let lines: &'static [&'static str] = &LINES;
    let first = lines.partition_point(|line| *line < key.as_str());
    lines[first..]
        .iter()
        .take_while(move |line| line.starts_with(key.as_str()))
        .map(|line| line.splitn(3, ' ').nth(2).unwrap_or(""))
}

fn entry(c: char) -> Entry {
    let regex = lines_of('T', c)
        .next()
        .map(|variants| variants_regex(c, variants.split(' ').filter_map(parse_string).collect()));
    let ligatures = lines_of('M', c)
        .filter_map(|fields| {
            let (suffix, lig) = fields.split_once(' ')?;
            Some((parse_string(suffix)?, parse_char(lig)?))
        })
        .collect();
    Entry { regex, ligatures }
}

fn parse_char(hex: &str) -> Option<char> {
    u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
}

fn parse_string(field: &str) -> Option<Vec<char>> {
    field.split('+').map(parse_char).collect()
}

/// Put longer variants first so a shorter one cannot win at the same position.
fn variants_regex(c: char, mut variants: Vec<Vec<char>>) -> String {
    variants.sort_by_key(|v| std::cmp::Reverse(v.len()));
    let mut singles = vec![c];
    let mut alternatives: Vec<String> = Vec::new();
    for v in variants {
        match v.as_slice() {
            [one] => {
                if !singles.contains(one) {
                    singles.push(*one);
                }
            }
            many => {
                let text: String = many.iter().collect();
                let escaped = regex_syntax::escape(&text);
                if !alternatives.contains(&escaped) {
                    alternatives.push(escaped);
                }
            }
        }
    }
    let class: String = singles.iter().copied().map(escape_char).collect();
    let class = if singles.len() == 1 {
        class
    } else {
        format!("[{class}]")
    };
    if alternatives.is_empty() {
        class
    } else {
        alternatives.push(class);
        format!("(?:{})", alternatives.join("|"))
    }
}

/// With `lax`, the last character can match a ligature it starts (`f` before `ﬁ` in isearch).
pub fn to_regex(s: &str, lax: bool) -> String {
    let chars: Vec<char> = s.chars().collect();
    fold_from(&chars, 0, lax)
}

fn fold_from(chars: &[char], from: usize, lax: bool) -> String {
    let end = chars.len();
    let mut out = String::new();
    let mut spaces = 0;
    let mut i = from;
    while i < end {
        let c = chars[i];
        if c == ' ' {
            spaces += 1;
            i += 1;
            continue;
        }
        if spaces > 0 {
            out.push_str(&space_regex(spaces));
            spaces = 0;
        }
        let entry = entry(c);
        let regex = entry.regex.unwrap_or_else(|| escape_char(c));
        let ligatures: &[(Vec<char>, char)] = if end <= LIGATURE_LIMIT {
            &entry.ligatures
        } else {
            &[]
        };
        if lax && !ligatures.is_empty() && i + 1 == end {
            let mut alts = vec![regex];
            alts.extend(ligatures.iter().map(|(_, lig)| escape_char(*lig)));
            out.push_str(&format!("(?:{})", alts.join("|")));
        } else {
            let matched: Vec<(usize, char)> = ligatures
                .iter()
                .filter(|(suffix, _)| chars[i + 1..].starts_with(suffix))
                .map(|(suffix, lig)| (suffix.len(), *lig))
                .collect();
            match matched.iter().map(|(len, _)| *len).max() {
                None => out.push_str(&regex),
                Some(longest) => {
                    // Consume the longest matched suffix as a unit. `fix` matches `ﬁx` but not `fⅸ`.
                    let sub = &chars[i + 1..i + 1 + longest];
                    let mut branches = vec![format!("{regex}{}", fold_from(sub, 0, false))];
                    branches.extend(
                        matched.iter().map(|(len, lig)| {
                            format!("{}{}", escape_char(*lig), fold_from(sub, *len, false))
                        }),
                    );
                    out.push_str(&format!("(?:{})", branches.join("|")));
                    i += longest;
                }
            }
        }
        i += 1;
    }
    if spaces > 0 {
        out.push_str(&space_regex(spaces));
    }
    out
}

fn space_regex(n: usize) -> String {
    let space = entry(' ').regex.unwrap_or_else(|| " ".to_owned());
    format!("(?:{}|{})", " ".repeat(n), space.repeat(n))
}

fn escape_char(c: char) -> String {
    regex_syntax::escape(c.encode_utf8(&mut [0; 4]))
}
