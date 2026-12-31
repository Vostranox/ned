// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use super::{Engine, Matcher, RegexError, syntax};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Word {
    /// The word for its engine: `\Q…\E` already quoted for the Rust syntax.
    pub pattern: String,
    pub engine: Engine,
}

/// A successful Rust parse is insufficient for possessive quantifiers. Rust reads them
/// as nested greedy repetitions.
pub fn classify(word: &str) -> Result<Word, RegexError> {
    let pattern = quote_literal_runs(word);
    let possessive = syntax::has_possessive(&pattern);
    let rust = syntax::parse(&pattern, false, true);
    if rust.is_ok() && !possessive {
        return Ok(Word {
            pattern,
            engine: Engine::Rust,
        });
    }
    let engine = match pcre2_check(&pattern) {
        Some(Ok(())) => Engine::Pcre2,
        Some(Err(message)) => return Err(RegexError::Syntax(message)),
        None if fancy_regex::Expr::parse_tree(&pattern).is_ok() => Engine::Fancy,
        None => {
            let message = rust
                .err()
                .map_or_else(|| "possessive quantifier".to_owned(), |e| e.to_string());
            return Err(RegexError::Syntax(message));
        }
    };
    Ok(Word { pattern, engine })
}

/// Whether PCRE2 accepts `pattern` (always `false` without the `pcre2` feature).
pub fn pcre2_accepts(pattern: &str) -> bool {
    matches!(pcre2_check(pattern), Some(Ok(())))
}

fn pcre2_check(pattern: &str) -> Option<Result<(), String>> {
    #[cfg(feature = "pcre2")]
    {
        Some(
            pcre2_builder(false)
                .build(pattern)
                .map(drop)
                .map_err(|e| e.to_string()),
        )
    }
    #[cfg(not(feature = "pcre2"))]
    {
        let _ = pattern;
        None
    }
}

#[cfg(feature = "pcre2")]
fn pcre2_builder(case_insensitive: bool) -> pcre2::bytes::RegexBuilder {
    let mut b = pcre2::bytes::RegexBuilder::new();
    b.caseless(case_insensitive)
        .utf(true)
        .ucp(true)
        .jit_if_available(true)
        .multi_line(true);
    b
}

pub(crate) fn build_pcre2(pattern: &str, case_insensitive: bool) -> Result<Matcher, RegexError> {
    #[cfg(feature = "pcre2")]
    {
        pcre2_builder(case_insensitive)
            .build(pattern)
            .map(Matcher::Pcre2)
            .map_err(|e| RegexError::Syntax(e.to_string()))
    }
    #[cfg(not(feature = "pcre2"))]
    {
        let _ = (pattern, case_insensitive);
        Err(RegexError::Unsupported(
            "PCRE2 (this build has no `pcre2` feature)".to_owned(),
        ))
    }
}

fn quote_literal_runs(word: &str) -> String {
    let mut out = String::with_capacity(word.len());
    let mut rest = word;
    while let Some(at) = find_unescaped(rest, r"\Q") {
        out.push_str(&rest[..at]);
        let quoted = &rest[at + 2..];
        let (literal, after) = quoted.split_once(r"\E").unwrap_or((quoted, ""));
        out.push_str(&regex_syntax::escape(literal));
        rest = after;
    }
    out.push_str(rest);
    out
}

fn find_unescaped(s: &str, needle: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            if s[i..].starts_with(needle) {
                return Some(i);
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    None
}

/// Picker pivots drop look-arounds, backreferences, `\K`, `\G` and verbs. Atomic groups lose
/// atomicity and possessive quantifiers become greedy.
pub fn approximate(word: &str) -> String {
    let src: Vec<char> = quote_literal_runs(word).chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    let mut in_class = false;
    while i < src.len() {
        let c = src[i];
        if c == '\\' {
            i += approximate_escape(&src[i..], in_class, &mut out);
            continue;
        }
        if in_class {
            in_class = c != ']';
            out.push(c);
            i += 1;
            continue;
        }
        match c {
            '[' => {
                in_class = true;
                out.push('[');
                i += 1;
                for lead in ['^', ']'] {
                    if src.get(i) == Some(&lead) {
                        out.push(lead);
                        i += 1;
                    }
                }
            }
            '(' => i += approximate_group(&src[i..], &mut out),
            '+' if is_quantifier_end(&out) => i += 1,
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

fn is_quantifier_end(out: &str) -> bool {
    match out.strip_suffix(['*', '+', '?']) {
        Some(prefix) => !syntax::escaped_after(prefix),
        None => syntax::closes_interval(out),
    }
}

fn approximate_group(src: &[char], out: &mut String) -> usize {
    let starts = |prefix: &str| prefix.chars().enumerate().all(|(k, p)| src.get(k) == Some(&p));
    if ["(?=", "(?!", "(?<=", "(?<!", "(*"].iter().any(|p| starts(p)) {
        return group_len(src);
    }
    if starts("(?>") {
        out.push_str("(?:");
        return 3;
    }
    if starts("(?<") || starts("(?'") {
        out.push_str("(?P<");
        let close = if src[2] == '\'' { '\'' } else { '>' };
        let name: String = src[3..].iter().take_while(|&&c| c != close).collect();
        out.push_str(&name);
        out.push('>');
        return 3 + name.chars().count() + 1;
    }
    out.push('(');
    1
}

fn group_len(src: &[char]) -> usize {
    let mut depth = 0usize;
    let mut i = 0;
    let mut in_class = false;
    while i < src.len() {
        match src[i] {
            '\\' => i += 1,
            '[' if !in_class => in_class = true,
            ']' if in_class => in_class = false,
            '(' if !in_class => depth += 1,
            ')' if !in_class => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    src.len()
}

fn approximate_escape(src: &[char], in_class: bool, out: &mut String) -> usize {
    let Some(&d) = src.get(1) else {
        out.push_str(r"\\");
        return 1;
    };
    match d {
        'h' if in_class => out.push_str(r"\t\p{Zs}"),
        'h' => out.push_str(r"[\t\p{Zs}]"),
        'R' if !in_class => out.push_str(r"(?:\r\n|\n|\r)"),
        'N' if !in_class => out.push_str(r"[^\n]"),
        'K' | 'G' if !in_class => {}
        '1'..='9' if !in_class => {
            return 1 + src[1..].iter().take_while(|c| c.is_ascii_digit()).count();
        }
        'k' | 'g' if !in_class && matches!(src.get(2), Some('<' | '{' | '\'')) => {
            let close = match src[2] {
                '<' => '>',
                '{' => '}',
                _ => '\'',
            };
            return 3 + src[3..].iter().take_while(|&&c| c != close).count() + 1;
        }
        other => {
            out.push('\\');
            out.push(other);
        }
    }
    2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pivot_approximation_drops_what_ned_cannot_match() {
        for (pattern, expected) in [
            (r"\\++", r"\\+"),
            (r"\\\++", r"\\\++"),
            (r"\\?+\\*+", r"\\?\\*"),
            (r"\{2}+", r"\{2}+"),
            (r"\\{2}+", r"\\{2}"),
            (r"\\\{2}+", r"\\\{2}+"),
            (r"\x{41}+\\x{2}+", r"\x{41}+\\x{2}"),
            (r"(?<!x)make_string\d+", r"make_string\d+"),
            (r"foo(?=bar)baz", "foobaz"),
            (r"(?>a|b)c++", "(?:a|b)c+"),
            (r"(?<word>\w+) \k<word>", r"(?P<word>\w+) "),
            (r"\Qa.b\E\h\K", r"a\.b[\t\p{Zs}]"),
            (r"[(?=]x", "[(?=]x"),
            ("a|b (c)", "a|b (c)"),
            (r"foo\p{L}+bar", r"foo\p{L}+bar"),
            (r"a\x{41}+b", r"a\x{41}+b"),
            (r"a{2}+b\d{1,3}+", r"a{2}b\d{1,3}"),
        ] {
            assert_eq!(approximate(pattern), expected, "{pattern:?}");
        }
    }
}
