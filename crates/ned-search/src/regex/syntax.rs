// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use fancy_regex::{Assertion, Expr, LookAround};
use ned_base::case;
use regex_syntax::hir::{Class, Hir, HirKind, Look};
use regex_syntax::{Parser, ParserBuilder};

pub fn parse(
    pattern: &str,
    case_insensitive: bool,
    multi_line: bool,
) -> Result<Hir, Box<regex_syntax::Error>> {
    ParserBuilder::new()
        .case_insensitive(case_insensitive)
        .multi_line(multi_line)
        .build()
        .parse(pattern)
        .map_err(Box::new)
}

/// A pattern for rg with LF as the line terminator. Its CR LF option takes the CR away
/// from whitespace and literal CR matches. Set the mode on the regexp alone instead.
pub fn line_ends_before_cr(pattern: &str) -> String {
    if let Ok(hir) = parse(pattern, false, true) {
        return if hir.properties().look_set().contains(Look::EndLF) {
            format!("(?mR){pattern}")
        } else {
            pattern.to_owned()
        };
    }
    // PCRE2 has no inline R flag. Widen each line end with a look-ahead,
    // skipping literal dollars in escapes, quotes, classes and comments.
    let mut out = String::with_capacity(pattern.len());
    let mut copied = 0;
    let mut at = 0;
    let after = |from: usize, end: &str| {
        let rest = pattern.get(from..).unwrap_or_default();
        rest.find(end).map_or(pattern.len(), |i| from + i + end.len())
    };
    while let Some(c) = pattern.get(at..).and_then(|rest| rest.chars().next()) {
        let rest = &pattern[at..];
        at = if rest.starts_with(r"\Q") {
            after(at, r"\E")
        } else if c == '\\' {
            at + 1 + rest[1..].chars().next().map_or(0, char::len_utf8)
        } else if rest.starts_with("(?#") {
            after(at, ")")
        } else if c == '[' {
            pcre_class_end(pattern, at)
        } else {
            if c == '$' {
                out.push_str(&pattern[copied..at]);
                out.push_str(r"(?=\r?$)");
                copied = at + 1;
            }
            at + c.len_utf8()
        };
    }
    out.push_str(&pattern[copied..]);
    out
}

/// The end of the PCRE class that opens at `open`. A `]` in the first place is one of its characters.
fn pcre_class_end(pattern: &str, open: usize) -> usize {
    let mut at = open + 1;
    at += usize::from(pattern[at..].starts_with('^'));
    at += usize::from(pattern[at..].starts_with(']'));
    while let Some(c) = pattern[at..].chars().next() {
        let rest = &pattern[at..];
        if c == ']' {
            return at + 1;
        }
        at += match c {
            '\\' => 1 + rest[1..].chars().next().map_or(0, char::len_utf8),
            '[' if rest.starts_with("[:") => rest.find(":]").map_or(1, |i| i + 2),
            _ => c.len_utf8(),
        };
    }
    pattern.len()
}

/// Rust parses possessive quantifiers as nested greedy repetitions, so `a++a` matches `aaaa`
/// where PCRE2 would fail. The braces in `\p{L}+` and `\x{41}+` are not quantifiers.
pub fn has_possessive(pattern: &str) -> bool {
    let mut chars = pattern.char_indices().peekable();
    let mut class_depth = 0usize;
    let mut after_quantifier = false;
    let mut after_open = false;
    while let Some((i, c)) = chars.next() {
        if c == '\\' {
            if let Some((_, letter)) = chars.next()
                && takes_braces(letter)
                && matches!(chars.peek(), Some((_, '{')))
            {
                chars.by_ref().find(|&(_, b)| b == '}');
            }
            after_quantifier = false;
            after_open = false;
            continue;
        }
        if class_depth > 0 {
            match c {
                '[' => class_depth += 1,
                ']' => class_depth -= 1,
                _ => {}
            }
            continue;
        }
        match c {
            '[' => {
                class_depth = 1;
                chars.next_if(|&(_, c)| c == '^');
                chars.next_if(|&(_, c)| c == ']');
                after_quantifier = false;
            }
            '+' if after_quantifier => return true,
            '?' if after_quantifier => after_quantifier = false,
            '*' | '+' => after_quantifier = true,
            '}' => after_quantifier = closes_interval(&pattern[..=i]),
            '?' => after_quantifier = !after_open,
            _ => after_quantifier = false,
        }
        after_open = c == '(';
    }
    false
}

fn takes_braces(letter: char) -> bool {
    matches!(letter, 'p' | 'P' | 'x' | 'u' | 'U' | 'o' | 'N' | 'g' | 'k')
}

pub(super) fn escaped_after(prefix: &str) -> bool {
    prefix.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1
}

/// Scan back only over the interval so checking every closing brace stays linear.
pub(super) fn closes_interval(pattern: &str) -> bool {
    let Some(inner) = pattern.strip_suffix('}') else {
        return false;
    };
    let body_len = inner
        .bytes()
        .rev()
        .take_while(|&b| b.is_ascii_digit() || b == b',')
        .count();
    let (open, body) = inner.split_at(inner.len() - body_len);
    let Some(before) = open.strip_suffix('{') else {
        return false;
    };
    if !is_interval_body(body) || escaped_after(before) {
        return false;
    }
    !before.strip_suffix(takes_braces).is_some_and(escaped_after)
}

pub(super) fn is_interval_body(body: &str) -> bool {
    let (lo, hi) = body.split_once(',').unwrap_or((body, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    digits(lo) && digits(hi) && !(lo.is_empty() && hi.is_empty())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaseRule {
    /// Any character that `downcase` changes, for literal isearch and query-replace.
    Literal,
    /// Use grep-pcre2's unescaped uppercase check so Rust and PCRE2 words agree.
    Escaped,
    /// An unescaped character changed by `downcase` or a `[:upper:]` or `[:lower:]` class.
    EmacsRegexp,
}

pub fn has_uppercase(pattern: &str, rule: CaseRule) -> bool {
    match rule {
        CaseRule::Literal => case::has_upper_case(pattern, false),
        CaseRule::EmacsRegexp => case::has_upper_case(pattern, true),
        CaseRule::Escaped => {
            let mut chars = pattern.chars();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    chars.next();
                } else if c.is_uppercase() {
                    return true;
                }
            }
            false
        }
    }
}

/// File names use literals and class range endpoints. If Rust cannot parse the pattern,
/// fall back to grep's escape rule.
pub fn hir_has_uppercase(pattern: &str) -> bool {
    match Parser::new().parse(pattern) {
        Ok(hir) => hir_upper(&hir),
        Err(_) => has_uppercase(pattern, CaseRule::Escaped),
    }
}

fn hir_upper(hir: &Hir) -> bool {
    match hir.kind() {
        HirKind::Literal(lit) => match std::str::from_utf8(&lit.0) {
            Ok(s) => s.chars().any(char::is_uppercase),
            Err(_) => lit.0.iter().any(|b| char::from(*b).is_uppercase()),
        },
        HirKind::Class(Class::Unicode(class)) => class
            .ranges()
            .iter()
            .any(|r| r.start().is_uppercase() || r.end().is_uppercase()),
        HirKind::Class(Class::Bytes(class)) => class
            .ranges()
            .iter()
            .any(|r| char::from(r.start()).is_uppercase() || char::from(r.end()).is_uppercase()),
        HirKind::Capture(cap) => hir_upper(&cap.sub),
        HirKind::Repetition(rep) => hir_upper(&rep.sub),
        HirKind::Concat(subs) | HirKind::Alternation(subs) => subs.iter().any(hir_upper),
        HirKind::Empty | HirKind::Look(_) => false,
    }
}

pub fn max_newlines(hir: &Hir) -> Option<usize> {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => Some(0),
        HirKind::Literal(lit) => Some(lit.0.iter().filter(|&&b| b == b'\n').count()),
        HirKind::Class(class) => Some(usize::from(class_has_newline(class))),
        HirKind::Capture(cap) => max_newlines(&cap.sub),
        HirKind::Repetition(rep) => match (max_newlines(&rep.sub)?, rep.max) {
            (0, _) => Some(0),
            (n, Some(max)) => n.checked_mul(usize::try_from(max).ok()?),
            (_, None) => None,
        },
        HirKind::Concat(subs) => subs
            .iter()
            .try_fold(0usize, |acc, sub| acc.checked_add(max_newlines(sub)?)),
        HirKind::Alternation(subs) => subs
            .iter()
            .try_fold(0usize, |acc, sub| Some(acc.max(max_newlines(sub)?))),
    }
}

pub fn can_match_newline(hir: &Hir) -> bool {
    max_newlines(hir) != Some(0)
}

fn class_has_newline(class: &Class) -> bool {
    match class {
        Class::Unicode(c) => c.ranges().iter().any(|r| r.start() <= '\n' && '\n' <= r.end()),
        Class::Bytes(c) => c.ranges().iter().any(|r| r.start() <= b'\n' && b'\n' <= r.end()),
    }
}

/// Count look-around too. Assume unparseable patterns can cross lines.
pub fn fancy_can_match_newline(pattern: &str) -> bool {
    Expr::parse_tree(pattern).map_or(true, |tree| expr_crosses_lines(&tree.expr, &mut Vec::new()))
}

/// Cache delegated expressions because each Emacs boundary repeats the same large classes.
fn expr_crosses_lines<'e>(expr: &'e Expr, parsed: &mut Vec<(&'e str, bool)>) -> bool {
    match expr {
        Expr::Any { newline, .. } => *newline,
        Expr::GeneralNewline { .. } => true,
        Expr::Literal { val, .. } => val.contains('\n'),
        Expr::Delegate { inner, .. } => {
            if let Some(&(_, crosses)) = parsed.iter().find(|(seen, _)| *seen == inner.as_str()) {
                return crosses;
            }
            let crosses = regex_syntax::parse(inner).map_or(true, |hir| can_match_newline(&hir));
            parsed.push((inner.as_str(), crosses));
            crosses
        }
        Expr::LookAround(inner, _) => expr_crosses_lines(inner, parsed),
        other => other
            .children_iter()
            .any(|child| expr_crosses_lines(child, parsed)),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FancyFacts {
    /// Distances are in characters, even though search windows use byte offsets.
    /// Nested look-behind distances add up. `None` means unbounded.
    pub(crate) behind: Option<usize>,
    /// How far assertions and atomic groups can see past a match. A shorter haystack can change
    /// which branch matches. `None` means unbounded.
    pub(crate) ahead: Option<usize>,
    pub(crate) literal: Option<(String, bool)>,
    /// Searching a line alone would misplace `\A` and `\z`.
    pub(crate) anchors_text_ends: bool,
}

pub(crate) fn fancy_facts(pattern: &str) -> FancyFacts {
    let Ok(tree) = Expr::parse_tree(pattern) else {
        return FancyFacts {
            behind: None,
            ahead: None,
            literal: None,
            anchors_text_ends: true,
        };
    };
    let mut literal = None;
    required_in(&tree.expr, &mut literal);
    FancyFacts {
        behind: behind(&tree.expr),
        ahead: ahead(&tree.expr),
        literal,
        anchors_text_ends: expr_anchors_text_ends(&tree.expr),
    }
}

fn expr_anchors_text_ends(expr: &Expr) -> bool {
    match expr {
        Expr::Assertion(a) => matches!(
            a,
            Assertion::StartText | Assertion::EndText | Assertion::EndTextIgnoreTrailingNewlines { .. }
        ),
        other => other.children_iter().any(expr_anchors_text_ends),
    }
}

fn ahead(expr: &Expr) -> Option<usize> {
    match expr {
        Expr::Assertion(Assertion::StartText | Assertion::LeftWordHalfBoundary) => Some(0),
        Expr::Assertion(Assertion::EndTextIgnoreTrailingNewlines { .. }) | Expr::Absent(_) => None,
        // `^` too: a line does not start between CR and LF.
        Expr::Assertion(_) | Expr::GeneralNewline { .. } => Some(1),
        // An atomic group can commit to a longer branch past the end of the match.
        Expr::AtomicGroup(inner)
        | Expr::LookAround(inner, LookAround::LookAhead | LookAround::LookAheadNeg) => {
            max_chars(inner)?.checked_add(ahead(inner)?)
        }
        other => other
            .children_iter()
            .try_fold(0, |most, child| Some(ahead(child)?.max(most))),
    }
}

/// The characters before a match of `expr` that decide it, at most, less the one an assertion sees.
fn behind(expr: &Expr) -> Option<usize> {
    let nested = expr
        .children_iter()
        .try_fold(0usize, |sum, child| sum.checked_add(behind(child)?))?;
    match expr {
        Expr::LookAround(inner, LookAround::LookBehind | LookAround::LookBehindNeg) => {
            max_chars(inner)?.checked_add(nested)
        }
        _ => Some(nested),
    }
}

fn max_chars(expr: &Expr) -> Option<usize> {
    match expr {
        Expr::Empty | Expr::Assertion(_) | Expr::LookAround(..) | Expr::KeepOut => Some(0),
        Expr::Any { .. } | Expr::Delegate { .. } => Some(1),
        Expr::GeneralNewline { .. } => Some(2),
        Expr::Literal { val, .. } => Some(val.chars().count()),
        Expr::Concat(parts) => parts
            .iter()
            .try_fold(0usize, |acc, part| acc.checked_add(max_chars(part)?)),
        Expr::Alt(parts) => parts
            .iter()
            .try_fold(0usize, |acc, part| Some(acc.max(max_chars(part)?))),
        Expr::Group(inner) => max_chars(inner),
        Expr::AtomicGroup(inner) => max_chars(inner),
        Expr::Repeat { child, hi, .. } if *hi != usize::MAX => max_chars(child)?.checked_mul(*hi),
        _ => None,
    }
}

/// A byte bound lets search windows stop before the end of a long line.
pub(crate) fn max_len(hir: &Hir) -> Option<usize> {
    hir.properties().maximum_len()
}

/// Includes literals in positive look-around. The flag marks case-insensitive literals.
pub fn required_literal(pattern: &str) -> Option<(String, bool)> {
    let tree = Expr::parse_tree(pattern).ok()?;
    let mut best = None;
    required_in(&tree.expr, &mut best);
    best
}

fn required_in(expr: &Expr, best: &mut Option<(String, bool)>) {
    match expr {
        Expr::Concat(parts) => {
            let mut run = String::new();
            let mut run_casei = false;
            for part in parts {
                match part {
                    Expr::Literal { val, casei } if run.is_empty() || *casei == run_casei => {
                        run.push_str(val);
                        run_casei = *casei;
                    }
                    Expr::Literal { val, casei } => {
                        offer(best, std::mem::replace(&mut run, val.clone()), run_casei);
                        run_casei = *casei;
                    }
                    other => {
                        offer(best, std::mem::take(&mut run), run_casei);
                        required_in(other, best);
                    }
                }
            }
            offer(best, run, run_casei);
        }
        Expr::Literal { val, casei } => offer(best, val.clone(), *casei),
        Expr::Group(inner) => required_in(inner, best),
        Expr::LookAround(inner, LookAround::LookAhead | LookAround::LookBehind) => required_in(inner, best),
        Expr::Repeat { child, lo, .. } if *lo > 0 => required_in(child, best),
        Expr::AtomicGroup(inner) => required_in(inner, best),
        _ => {}
    }
}

fn offer(best: &mut Option<(String, bool)>, run: String, casei: bool) {
    if !run.is_empty() && best.as_ref().is_none_or(|(b, _)| run.len() > b.len()) {
        *best = Some((run, casei));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn possessive_quantifiers_are_found_outside_classes_only() {
        for p in ["a++b", "a*+", "a?+", "a{1,3}+", "(?:ab)++"] {
            assert!(has_possessive(p), "{p}");
        }
        for p in [
            "a+b",
            "a+?",
            "[a++]",
            r"a\++",
            "(?:a)?",
            "a{2}",
            "(?+",
            r"\p{L}+",
            r"\x{41}+b",
            r"\P{Greek}+",
            r"x}+",
            r"\{2}+",
            r"\x{41}+",
            r"\g{2}+",
        ] {
            assert!(!has_possessive(p), "{p}");
        }
        assert!(has_possessive(r"\d{2}+") && has_possessive(r"\p{L}{2}+"));
        assert!(has_possessive(r"\\{2}+") && has_possessive(r"\\x{2}+"));
        // Each literal brace looks back only over interval characters: no quadratic scan.
        let braces = "}".repeat(1_000_000);
        assert!(!has_possessive(&braces));
        assert!(!has_possessive(&format!("a{{2}}{braces}")));
    }

    #[test]
    fn fancy_analysis_finds_look_ahead_and_look_behind_reach() {
        for (pattern, reach) in [
            (r"(?<=a)x", Some(0)),
            (r"\A(\w)\1", Some(0)),
            (r"(?<=a)x$", Some(1)),
            (r"x\b", Some(1)),
            (r"\R", Some(1)),
            ("x(?=yz)", Some(2)),
            (r"x(?!yz{2,5}\b)|a(?=b)", Some(7)),
            ("x(?=y(?=abc))", Some(4)),
            ("a(?!b+z)", None),
            (r"(\w)x(?=\1)", None),
            (r"x\Z", None),
        ] {
            assert_eq!(fancy_facts(pattern).ahead, reach, "{pattern}");
        }
        for (pattern, reach) in [
            (r"(?<=foo\n)bar", Some(4)),
            (r"(?<=\s)foo(?<!ab)", Some(3)),
            (r"(\w)\1", Some(0)),
            (r"(?<!zb+)a", None),
        ] {
            assert_eq!(fancy_facts(pattern).behind, reach, "{pattern}");
        }
        let unparsed = fancy_facts(r"(?<=x");
        assert!(unparsed.behind.is_none() && unparsed.ahead.is_none() && unparsed.literal.is_none());
        assert!(unparsed.anchors_text_ends);
        assert!(fancy_facts(r"\Afoo(?=x)").anchors_text_ends && fancy_facts(r"(\w)\1\z").anchors_text_ends);
        assert!(!fancy_facts(r"(?m)^(\w)\1$").anchors_text_ends);
        assert_eq!(
            fancy_facts(r"(?<=\(defun )[\w-]+").literal,
            required_literal(r"(?<=\(defun )[\w-]+")
        );
    }

    #[test]
    fn smart_case_rules_differ_on_escapes_and_classes() {
        assert!(has_uppercase("Foo", CaseRule::Literal));
        assert!(has_uppercase(r"\W", CaseRule::Literal));
        assert!(!has_uppercase(r"\W+", CaseRule::Escaped));
        assert!(has_uppercase(r"\\W", CaseRule::Escaped));
        assert!(!has_uppercase("[[:upper:]]", CaseRule::Escaped));
        assert!(has_uppercase("[[:upper:]]", CaseRule::EmacsRegexp));
        assert!(!has_uppercase("[:upper:]", CaseRule::EmacsRegexp));
        assert!(has_uppercase("ǅ", CaseRule::Literal));
        // These follow Emacs and must agree with smart case in the pickers.
        assert!(!has_uppercase(r"\[[:upper:]", CaseRule::EmacsRegexp));
        assert!(!has_uppercase("\u{212A}iwi", CaseRule::EmacsRegexp));
        assert!(!has_uppercase("\u{130}stanbul", CaseRule::Literal));
        assert!(has_uppercase("[]x[:upper:]", CaseRule::EmacsRegexp));
        assert!(hir_has_uppercase("[A-Z]x") && !hir_has_uppercase(r"\Dfoo") && hir_has_uppercase("C"));
        assert!(hir_has_uppercase("(?=Foo)Foo") && !hir_has_uppercase(r"(?<=\D)foo"));
    }
}
