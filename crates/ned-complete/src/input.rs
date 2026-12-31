// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Split asynchronous search input into a tool query, options and a local filter.

use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, ViewId};
use ned_core::Editor;
use ned_core::registry::{RegisterError, Registrar};
use ned_match::{Case, Dialect, ItemMatcher, PatternConfig, Translation};
use ned_search::regex::{self as search, CaseMode, Context, Syntax};

/// No key types the unit separator, so history, exports and pivots can recover the split.
pub const REFINE: char = '\u{1f}';

const REFINE_SHOWN: &str = " › ";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedInput {
    /// The part the asynchronous source runs on, without its options.
    pub async_part: Arc<str>,
    pub options: Vec<Arc<str>>,
    pub filter: Arc<str>,
}

/// For synchronous sources the whole input is the filter.
pub fn parse(input: &str, is_async: bool) -> ParsedInput {
    if !is_async {
        return ParsedInput {
            filter: Arc::from(input),
            ..ParsedInput::default()
        };
    }
    let (query, filter) = refined(input);
    let query = Query::of(query);
    let words: Vec<&str> = words(&query.pattern).collect();
    ParsedInput {
        async_part: Arc::from(words.join(" ")),
        options: query.options,
        filter: Arc::from(filter.unwrap_or_default()),
    }
}

pub fn refined(input: &str) -> (&str, Option<&str>) {
    match input.split_once(REFINE) {
        Some((query, filter)) => (query, Some(filter)),
        None => (input, None),
    }
}

pub fn joined(query: &str, filter: &str) -> String {
    format!("{query}{REFINE}{filter}")
}

pub fn shown(input: &str) -> Cow<'_, str> {
    if input.contains(REFINE) {
        Cow::Owned(input.replace(REFINE, REFINE_SHOWN))
    } else {
        Cow::Borrowed(input)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Query {
    pub(crate) pattern: String,
    pub(crate) options: Vec<Arc<str>>,
}

impl Query {
    pub(crate) fn of(text: &str) -> Query {
        let (pattern, options) = command_split(text);
        Query { pattern, options }
    }
}

pub(crate) fn options_span(text: &str) -> Option<Range<usize>> {
    let start = first_option(text)?.1;
    let options = &text[start..];
    let end = match split_double_dash(options) {
        Some((before, _)) => start + before.len(),
        None => text.len(),
    };
    (end > start).then_some(start..end)
}

/// Returns the pattern end and the first option's dash.
fn first_option(text: &str) -> Option<(usize, usize)> {
    if text.starts_with('-') {
        Some((0, 0))
    } else {
        text.match_indices(" -")
            .find(|(at, _)| text[..*at].bytes().rev().take_while(|b| *b == b'\\').count() % 2 == 0)
            .map(|(space, _)| (space, space + 1))
    }
}

/// An unescaped space before `-` starts options, as does a leading dash.
/// Text after `--` rejoins the pattern. Use `\-` for a literal leading dash.
fn command_split(text: &str) -> (String, Vec<Arc<str>>) {
    let (mut pattern, mut options) = match first_option(text) {
        Some((end, dash)) => (unescape_dashes(&text[..end]), &text[dash..]),
        None => (unescape_dashes(text), ""),
    };
    if options == "-" {
        options = "";
    }
    if let Some((before, after)) = split_double_dash(options) {
        pattern.push(' ');
        pattern.push_str(after);
        options = before;
    }
    (pattern, shell_words(options.trim()))
}

fn unescape_dashes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at_word_start = true;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && at_word_start && chars.peek() == Some(&'-') {
            continue;
        }
        at_word_start = c == ' ';
        out.push(c);
    }
    out
}

fn split_double_dash(options: &str) -> Option<(&str, &str)> {
    let mut start = true;
    let mut quote = None;
    let mut chars = options.char_indices();
    while let Some((at, c)) = chars.next() {
        if start && c == '-' && (&options[at..] == "--" || options[at..].starts_with("-- ")) {
            return Some((options[..at].trim_end(), options.get(at + 3..).unwrap_or("")));
        }
        start = false;
        match (quote, c) {
            (Some(q), c) if q == c => quote = None,
            (Some('"') | None, '\\') => {
                chars.next();
            }
            (None, '"' | '\'') => quote = Some(c),
            (None, ' ') => start = true,
            _ => {}
        }
    }
    None
}

/// Unterminated quotes extend to the end of the input.
fn shell_words(text: &str) -> Vec<Arc<str>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quote = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"') | None, '\\') => {
                if let Some(next) = chars.next() {
                    word.push(next);
                }
                in_word = true;
            }
            (Some(_), c) => word.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                in_word = true;
            }
            (None, c) if c.is_whitespace() => {
                if in_word {
                    words.push(Arc::from(std::mem::take(&mut word)));
                    in_word = false;
                }
            }
            (None, c) => {
                word.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(Arc::from(word));
    }
    words
}

/// The words of a pattern: separated by unescaped blanks, escapes kept (`foo\ bar` is one word).
pub(crate) fn words(pattern: &str) -> impl Iterator<Item = &str> {
    let mut rest = pattern;
    std::iter::from_fn(move || {
        rest = rest.trim_start_matches([' ', '\t']);
        if rest.is_empty() {
            return None;
        }
        let mut escaped = false;
        let end = rest
            .char_indices()
            .find(|&(_, c)| {
                let blank = !escaped && (c == ' ' || c == '\t');
                escaped = !escaped && c == '\\';
                blank
            })
            .map_or(rest.len(), |(at, _)| at);
        let (word, tail) = rest.split_at(end);
        rest = tail;
        Some(word)
    })
}

/// Escape a region as one literal pattern word, even if it starts with a dash.
pub fn seed(text: &str) -> String {
    seed_for(text, Syntax::Pcre)
}

pub(crate) fn seed_for(text: &str, syntax: Syntax) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for (i, c) in text.chars().enumerate() {
        match c {
            '(' | ')' | '{' | '}' | '|' if syntax == Syntax::Emacs => out.push(c),
            '\\' | '.' | '^' | '$' | '|' | '?' | '*' | '+' | '(' | ')' | '[' | ']' | '{' | '}' | ' ' => {
                out.push('\\');
                out.push(c);
            }
            '-' if i == 0 => out.push_str("\\-"),
            c => out.push(c),
        }
    }
    out
}

/// Declared in `ned-edit`.
pub const REGEX_SYNTAX: &str = "regex.syntax";

/// Honour buffer and mode overrides so directory marking uses the same syntax as isearch.
pub fn regex_syntax_for(ed: &Editor, buffer: Option<BufferId>, view: Option<ViewId>) -> Syntax {
    ed.reg
        .options
        .id(REGEX_SYNTAX)
        .map(|id| ned_core::option::store::value(ed, id, buffer, view))
        .and_then(|value| value.as_str().and_then(Syntax::from_option_name))
        .unwrap_or(Syntax::TYPED_DEFAULT)
}

pub fn regex_syntax(ed: &Editor) -> Syntax {
    regex_syntax_for(ed, None, None)
}

/// Backtracking constructs retain PCRE syntax for rg's PCRE engine.
pub fn to_ned_regex(word: &str, syntax: Syntax) -> Result<String, search::RegexError> {
    match syntax {
        Syntax::Python => search::python::translate(word),
        Syntax::Emacs => search::emacs::translate(word, false).map(|t| t.pattern),
        Syntax::Ned | Syntax::Pcre => Ok(word.to_owned()),
    }
}

pub(crate) fn pattern_config(ed: &Editor) -> PatternConfig {
    let dialect: Arc<dyn Dialect> = match regex_syntax(ed) {
        Syntax::Python => Arc::new(PythonDialect),
        Syntax::Emacs => Arc::new(EmacsDialect),
        Syntax::Ned | Syntax::Pcre => Arc::new(NedDialect),
    };
    PatternConfig {
        dialect: Some(dialect),
        ..PatternConfig::default()
    }
}

fn case_mode(case: Case) -> CaseMode {
    match case {
        Case::Fold => CaseMode::Fold,
        Case::Exact => CaseMode::Exact,
    }
}

/// With `%`'s char-fold, every letter matches its accented forms.
fn char_fold(text: &str) -> Option<Translation> {
    Some(Translation::Regex(search::charfold::to_regex(text, false)))
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NedDialect;

impl Dialect for NedDialect {
    fn regexp(&self, pattern: &str, _case: Case) -> Option<Translation> {
        Some(Translation::Regex(pattern.to_owned()))
    }

    fn char_fold(&self, text: &str, _case: Case) -> Option<Translation> {
        char_fold(text)
    }
}

/// Rust regexes scan the whole arena. Lookarounds and backreferences need per-item matching.
#[derive(Clone, Copy, Debug, Default)]
pub struct PythonDialect;

impl Dialect for PythonDialect {
    fn regexp(&self, pattern: &str, case: Case) -> Option<Translation> {
        let compiled =
            search::Pattern::compile(pattern, Syntax::Python, case_mode(case), Context::Picker).ok()?;
        if compiled.engine() == search::Engine::Rust {
            return Some(Translation::Regex(compiled.as_str().to_owned()));
        }
        Some(Translation::Item(Arc::new(Backtracking(
            compiled.matcher().ok()?,
        ))))
    }

    fn char_fold(&self, text: &str, _case: Case) -> Option<Translation> {
        char_fold(text)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct EmacsDialect;

impl Dialect for EmacsDialect {
    fn regexp(&self, pattern: &str, case: Case) -> Option<Translation> {
        let translated = search::emacs::translate(pattern, true).ok()?;
        if !translated.needs_fancy {
            return Some(Translation::Regex(translated.pattern));
        }
        let pattern =
            search::Pattern::compile(pattern, Syntax::Emacs, case_mode(case), Context::Picker).ok()?;
        Some(Translation::Item(Arc::new(Backtracking(pattern.matcher().ok()?))))
    }

    fn char_fold(&self, text: &str, _case: Case) -> Option<Translation> {
        char_fold(text)
    }
}

/// A translation that needs the backtracking engine, run on one item at a time.
struct Backtracking(search::Matcher);

impl ItemMatcher for Backtracking {
    fn is_match(&self, item: &str) -> bool {
        // If backtracking gives up, skip only this candidate.
        self.0.is_match(item.as_bytes()).unwrap_or(false)
    }

    fn spans(&self, item: &str, out: &mut Vec<Range<usize>>) -> bool {
        match self.0.find_at(item.as_bytes(), 0) {
            Ok(Some(span)) => {
                out.push(span);
                true
            }
            Ok(None) | Err(_) => false,
        }
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(words: &[&str]) -> Vec<Arc<str>> {
        words.iter().map(|w| Arc::from(*w)).collect()
    }

    #[test]
    fn options_start_at_the_first_dash_and_end_at_a_double_dash() {
        let parsed = parse(&joined("foo -tlisp -C3", "x"), true);
        assert_eq!(&*parsed.async_part, "foo");
        assert_eq!(parsed.options, opts(&["-tlisp", "-C3"]));
        assert_eq!(&*parsed.filter, "x");
        let parsed = parse("foo bar -- -i -g *.el", true);
        assert_eq!(&*parsed.async_part, "foo bar -i -g *.el");
        assert!(parsed.options.is_empty());
        let parsed = parse("foo -tlisp -- bar", true);
        assert_eq!(&*parsed.async_part, "foo bar");
        assert_eq!(parsed.options, opts(&["-tlisp"]));
        let parsed = parse("\\-x a", true);
        assert_eq!(&*parsed.async_part, "-x a", "an escaped dash is a literal");
        assert_eq!(
            parse("-g 'a b' \"c d\"", true).options,
            opts(&["-g", "a b", "c d"])
        );
    }

    #[test]
    fn typed_regexps_read_in_the_buffer_searches_syntax() {
        assert_eq!(
            to_ned_regex(r"(?P<w>ab)\Z", Syntax::Python).as_deref(),
            Ok(r"(?P<w>ab)\z")
        );
        assert_eq!(to_ned_regex(r"\(ab\)", Syntax::Emacs).as_deref(), Ok("(ab)"));
        assert_eq!(to_ned_regex("a+b", Syntax::Ned).as_deref(), Ok("a+b"));
        let python = PatternConfig {
            dialect: Some(Arc::new(PythonDialect)),
            ..PatternConfig::default()
        };
        let pattern = ned_match::Pattern::compile(r"ab\Z", &python);
        assert!(
            pattern.is_match("abc ab") && !pattern.is_match("ab x"),
            "Python's \\Z ends the item"
        );
        let ahead = ned_match::Pattern::compile(r"foo(?=bar)", &python);
        assert!(
            ahead.is_match("foobar") && !ahead.is_match("foobaz"),
            "lookarounds backtrack"
        );
    }

    #[test]
    fn regions_seed_escaped() {
        assert_eq!(seed("-x a.b"), "\\-x\\ a\\.b");
        for syntax in [Syntax::Python, Syntax::Ned, Syntax::Pcre, Syntax::Emacs] {
            assert_eq!(
                to_ned_regex(&seed_for("f(x)", syntax), syntax).expect("literal"),
                r"f\(x\)"
            );
        }
        assert_eq!(seed("f(x)"), "f\\(x\\)");
    }
}
