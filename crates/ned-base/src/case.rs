// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Picker and buffer searches share the Emacs `case-table` oracle's single-character mappings.

/// U+212A KELVIN SIGN stays distinct from ASCII `k`.
const KELVIN: char = '\u{212A}';

/// Leave multi-character mappings such as `İ` unchanged.
pub fn downcase(c: char) -> char {
    if c.is_ascii() {
        c.to_ascii_lowercase()
    } else if c == KELVIN {
        c
    } else {
        single(c.to_lowercase()).unwrap_or(c)
    }
}

/// Dotless i (U+0131) and long s (U+017F) stay unchanged.
pub fn upcase(c: char) -> char {
    if c.is_ascii() {
        c.to_ascii_uppercase()
    } else if matches!(c, '\u{131}' | '\u{17F}') {
        c
    } else {
        single(c.to_uppercase()).unwrap_or(c)
    }
}

fn single(mut chars: impl Iterator<Item = char>) -> Option<char> {
    let c = chars.next()?;
    chars.next().is_none().then_some(c)
}

pub fn is_upper(c: char) -> bool {
    downcase(c) != c
}

pub fn is_lower(c: char) -> bool {
    !is_upper(c) && upcase(c) != c
}

/// Regexp smart case ignores quoted capitals. Only the first `[:upper:]` or `[:lower:]`
/// counts, and only inside a bracket expression.
pub fn has_upper_case(input: &str, regexp: bool) -> bool {
    let mut quoted = false;
    for c in input.chars() {
        if regexp && c == '\\' {
            quoted = !quoted;
            continue;
        }
        if !quoted && is_upper(c) {
            return true;
        }
        quoted = false;
    }
    let class = [input.find("[:upper:]"), input.find("[:lower:]")]
        .into_iter()
        .flatten()
        .min();
    regexp && class.is_some_and(|at| open_bracket(&input[..at]))
}

/// Whether the Emacs regexp `prefix` ends inside a bracket expression. A backslash escapes outside
/// brackets only. A `]` right after `[` or `[^` is a member. A `[:name:]` class counts as one member.
fn open_bracket(prefix: &str) -> bool {
    let mut chars = prefix.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '[' => {
                chars.next_if_eq(&'^');
                chars.next_if_eq(&']');
                loop {
                    match chars.next() {
                        None => return true,
                        Some(']') => break,
                        Some('[') if chars.next_if_eq(&':').is_some() => {
                            let mut colon = false;
                            loop {
                                match chars.next() {
                                    None => return true,
                                    Some(']') if colon => break,
                                    Some(member) => colon = member == ':',
                                }
                            }
                        }
                        Some(_) => {}
                    }
                }
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smart_case_follows_isearch_no_upper_case_p() {
        assert!(!has_upper_case("foo bar", true));
        assert!(has_upper_case("foo Bar", true));
        assert!(!has_upper_case(r"\Wfoo \S", true));
        assert!(has_upper_case(r"\\Foo", true));
        assert!(
            has_upper_case(r"\W", false),
            "a backslash quotes in a regexp only"
        );
        assert!(!has_upper_case("café", true));
        assert!(has_upper_case("CAFÉ", true));
        assert!(!has_upper_case("[:upper:]", true));
        assert!(has_upper_case("[[:upper:]]", true));
        assert!(!has_upper_case("[[:upper:]]", false));
        assert!(has_upper_case("[a-z[:lower:]]", true));
        assert!(!has_upper_case("[a][:upper:]", true));
        assert!(has_upper_case("[]x[:upper:]", true));
        assert!(!has_upper_case(r"\[[:upper:]", true));
    }

    #[test]
    fn upper_case_is_what_emacs_downcases() {
        assert!(!has_upper_case("\u{212A}iwi lib", true), "the Kelvin sign");
        assert!(!has_upper_case("\u{130}stanbul", true), "a dotted capital I");
        assert!(has_upper_case("\u{1E9E}", true));
        assert!(has_upper_case("\u{3A3}", true));
        assert!(is_upper('ǅ') && !is_lower('ǅ'));
        assert!(is_lower('a') && !is_lower('1'));
        assert_eq!(upcase('\u{131}'), '\u{131}');
        assert_eq!(downcase('\u{130}'), '\u{130}');
    }
}
