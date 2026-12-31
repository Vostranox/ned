// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Translate regex flavours and choose an engine once per pattern.
//! Only grep and file name searches can use PCRE2.

pub mod casing;
pub mod charfold;
pub mod emacs;
pub mod pcre;
pub mod python;
mod standard;
pub mod syntax;
pub mod template;

use std::ops::Range;
use std::sync::Arc;

use ned_base::{ErrorKind, Kinded};
use regex_syntax::hir::Hir;

use self::syntax::CaseRule;

/// How many bytes one character can grow to under case folding (`k` matches the Kelvin sign's three).
const FOLD_GROWTH: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Syntax {
    Ned,
    Emacs,
    Python,
    Pcre,
}

impl Syntax {
    pub const TYPED_DEFAULT: Syntax = Syntax::Python;

    pub fn from_option_name(name: &str) -> Option<Syntax> {
        match name {
            "python" => Some(Syntax::Python),
            "ned" => Some(Syntax::Ned),
            "emacs" => Some(Syntax::Emacs),
            _ => None,
        }
    }

    pub fn case_rule(self, ctx: Context) -> CaseRule {
        match self {
            Syntax::Emacs => CaseRule::EmacsRegexp,
            Syntax::Ned if matches!(ctx, Context::Buffer | Context::Picker) => CaseRule::EmacsRegexp,
            Syntax::Ned | Syntax::Python | Syntax::Pcre => CaseRule::Escaped,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CaseMode {
    /// Case-insensitive unless the pattern holds an uppercase character, by its syntax's rule.
    Smart,
    Fold,
    Exact,
}

impl CaseMode {
    pub fn ignores_case(self, source: &str, rule: CaseRule) -> bool {
        match self {
            Self::Smart => !syntax::has_uppercase(source, rule),
            Self::Fold => true,
            Self::Exact => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Context {
    Buffer,
    Picker,
    Grep,
    Names,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Engine {
    Rust,
    Fancy,
    Pcre2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Origin {
    Regexp,
    /// A literal string. With `lax`, each run of spaces matches any text on the line (`.*?`).
    Literal {
        lax: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RegexError {
    #[error("invalid regexp: {0}")]
    Syntax(String),
    #[error("unsupported in regexps: {0}")]
    Unsupported(String),
    /// Backtracking and size limits are errors even if some matches were already found.
    #[error("the regexp is too complex here: {0}")]
    TooComplex(String),
}

impl RegexError {
    pub(crate) fn from_fancy(e: fancy_regex::Error) -> Self {
        match e {
            fancy_regex::Error::RuntimeError(r) => RegexError::TooComplex(r.to_string()),
            other => RegexError::Syntax(other.to_string()),
        }
    }
}

impl Kinded for RegexError {
    fn kind(&self) -> ErrorKind {
        match self {
            RegexError::Syntax(_) => ErrorKind::InvalidArgument,
            RegexError::Unsupported(_) => ErrorKind::Unsupported,
            RegexError::TooComplex(_) => ErrorKind::TooLarge,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pattern {
    source: Arc<str>,
    syntax: Syntax,
    origin: Origin,
    text: Arc<str>,
    engine: Engine,
    case_insensitive: bool,
    newlines: Option<usize>,
    max_len: Option<usize>,
}

impl Pattern {
    /// Grep and file name searches decide smart case across all words before compilation.
    pub fn compile(src: &str, syntax: Syntax, case: CaseMode, ctx: Context) -> Result<Pattern, RegexError> {
        let (text, engine, parsed) = match syntax {
            Syntax::Ned => {
                let (engine, parsed) = escalate(src, ctx)?;
                (src.to_owned(), engine, parsed)
            }
            Syntax::Pcre => {
                let word = pcre::classify(src)?;
                let engine = in_context(word.engine, &word.pattern, ctx)?;
                (word.pattern, engine, None)
            }
            Syntax::Emacs => {
                let t = emacs::translate(src, ctx == Context::Picker)?;
                let engine = if t.needs_fancy {
                    Engine::Fancy
                } else {
                    Engine::Rust
                };
                (t.pattern, engine, None)
            }
            Syntax::Python => {
                // fancy-regex delegates simple patterns to Rust anyway. Using Rust directly keeps
                // counts and highlights within the core budget.
                let translated = python::translate(src)?;
                let (engine, parsed) = escalate(&translated, ctx)?;
                (translated, engine, parsed)
            }
        };
        let case_insensitive = case.ignores_case(src, syntax.case_rule(ctx));
        let (newlines, max_len) = analyze(&text, engine, case_insensitive, parsed)?;
        Ok(Pattern {
            source: src.into(),
            syntax,
            origin: Origin::Regexp,
            text: text.into(),
            engine,
            case_insensitive,
            newlines,
            max_len,
        })
    }

    pub fn literal(literal: &str, case: CaseMode) -> Pattern {
        Self::from_literal(
            literal,
            regex_syntax::escape(literal),
            Origin::Literal { lax: false },
            case,
        )
    }

    pub fn isearch(typed: &str, lax: bool, case: CaseMode) -> Pattern {
        let text = if lax {
            lax_spaces(typed)
        } else {
            regex_syntax::escape(typed)
        };
        Self::from_literal(typed, text, Origin::Literal { lax }, case)
    }

    fn from_literal(source: &str, text: String, origin: Origin, case: CaseMode) -> Pattern {
        let case_insensitive = case.ignores_case(source, CaseRule::Literal);
        // Lax gaps stay on their line, so a literal reaches over its own line feeds only.
        let newlines = Some(source.matches('\n').count());
        let gaps = matches!(origin, Origin::Literal { lax: true }) && source.contains(' ');
        let growth = if case_insensitive { FOLD_GROWTH } else { 1 };
        let max_len = (!gaps).then(|| source.len().saturating_mul(growth));
        Pattern {
            source: source.into(),
            syntax: Syntax::Ned,
            origin,
            text: text.into(),
            engine: Engine::Rust,
            case_insensitive,
            newlines,
            max_len,
        }
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn syntax(&self) -> Syntax {
        self.syntax
    }

    pub fn origin(&self) -> Origin {
        self.origin
    }

    /// The translated pattern excludes the case and line-anchor flags.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn engine(&self) -> Engine {
        self.engine
    }

    pub fn case_insensitive(&self) -> bool {
        self.case_insensitive
    }

    /// `None` means unbounded or a fancy-regex pattern that can match or inspect a line break.
    pub fn newline_reach(&self) -> Option<usize> {
        self.newlines
    }

    /// Upper bound in bytes, available only for bounded Rust patterns.
    pub fn max_len(&self) -> Option<usize> {
        self.max_len
    }

    pub fn matcher(&self) -> Result<Matcher, RegexError> {
        Matcher::new(self)
    }
}

fn escalate(src: &str, ctx: Context) -> Result<(Engine, Option<Hir>), RegexError> {
    let rust = syntax::parse(src, false, true);
    // File name searches accept Rust's reading of possessive-looking quantifiers.
    let trusted = ctx == Context::Names || !syntax::has_possessive(src);
    let rust = match rust {
        Ok(hir) if trusted => return Ok((Engine::Rust, Some(hir))),
        other => other.err(),
    };
    if matches!(ctx, Context::Grep | Context::Names) && pcre::pcre2_accepts(src) {
        return Ok((Engine::Pcre2, None));
    }
    match fancy_regex::Expr::parse_tree(src) {
        Ok(_) => Ok((Engine::Fancy, None)),
        Err(fancy) => Err(RegexError::Syntax(match rust {
            Some(e) => e.to_string(),
            None => fancy.to_string(),
        })),
    }
}

fn in_context(engine: Engine, pattern: &str, ctx: Context) -> Result<Engine, RegexError> {
    match (engine, ctx) {
        (Engine::Pcre2, Context::Buffer | Context::Picker) => fancy_regex::Expr::parse_tree(pattern)
            .map(|_| Engine::Fancy)
            .map_err(|e| RegexError::Unsupported(format!("PCRE2 only runs in grep and file names: {e}"))),
        (engine, _) => Ok(engine),
    }
}

fn analyze(
    text: &str,
    engine: Engine,
    case_insensitive: bool,
    parsed: Option<Hir>,
) -> Result<(Option<usize>, Option<usize>), RegexError> {
    let syntax_error = |e: &dyn std::fmt::Display| RegexError::Syntax(e.to_string());
    match engine {
        Engine::Rust => {
            let hir = match parsed {
                Some(hir) => hir,
                None => syntax::parse(text, false, true).map_err(|e| syntax_error(&e))?,
            };
            // Folding never adds a line break; it can lengthen a character (parsing folded is slow).
            let growth = if case_insensitive { FOLD_GROWTH } else { 1 };
            let max_len = syntax::max_len(&hir).map(|len| len.saturating_mul(growth));
            Ok((syntax::max_newlines(&hir), max_len))
        }
        Engine::Fancy => {
            fancy_regex::Expr::parse_tree(text).map_err(|e| syntax_error(&e))?;
            Ok(((!syntax::fancy_can_match_newline(text)).then_some(0), None))
        }
        // PCRE2 searches individual grep lines or file names, so it needs no buffer window.
        Engine::Pcre2 => Ok((Some(0), None)),
    }
}

fn lax_spaces(typed: &str) -> String {
    let mut out = String::with_capacity(typed.len() + 8);
    let mut rest = typed;
    while let Some(space) = rest.find(' ') {
        out.push_str(&regex_syntax::escape(&rest[..space]));
        out.push_str(".*?");
        rest = rest[space..].trim_start_matches(' ');
    }
    out.push_str(&regex_syntax::escape(rest));
    out
}

#[derive(Clone, Debug)]
pub enum Matcher {
    Rust(::regex::bytes::Regex),
    /// fancy-regex; text that is not UTF-8 never matches.
    Fancy(fancy_regex::Regex),
    #[cfg(feature = "pcre2")]
    Pcre2(pcre2::bytes::Regex),
}

impl Matcher {
    pub fn new(p: &Pattern) -> Result<Matcher, RegexError> {
        match p.engine {
            Engine::Rust => ::regex::bytes::RegexBuilder::new(&p.text)
                .case_insensitive(p.case_insensitive)
                .multi_line(true)
                .build()
                .map(Matcher::Rust)
                .map_err(|e| match e {
                    ::regex::Error::CompiledTooBig(_) => RegexError::TooComplex(e.to_string()),
                    _ => RegexError::Syntax(e.to_string()),
                }),
            Engine::Fancy => fancy_regex::RegexBuilder::new(&p.text)
                .case_insensitive(p.case_insensitive)
                .multi_line(true)
                .build()
                .map(Matcher::Fancy)
                .map_err(RegexError::from_fancy),
            Engine::Pcre2 => pcre::build_pcre2(&p.text, p.case_insensitive),
        }
    }

    /// Look-behind can see text before `at`.
    pub fn find_at(&self, hay: &[u8], at: usize) -> Result<Option<Range<usize>>, RegexError> {
        match self {
            Matcher::Rust(re) => Ok(re.find_at(hay, at).map(|m| m.range())),
            Matcher::Fancy(re) => {
                let Ok(hay) = std::str::from_utf8(hay) else {
                    return Ok(None);
                };
                re.find_from_pos(hay, at)
                    .map(|m| m.map(|m| m.range()))
                    .map_err(RegexError::from_fancy)
            }
            #[cfg(feature = "pcre2")]
            Matcher::Pcre2(re) => re
                .find_at(hay, at)
                .map(|m| m.map(|m| m.start()..m.end()))
                .map_err(|e| RegexError::TooComplex(e.to_string())),
        }
    }

    pub fn is_match(&self, hay: &[u8]) -> Result<bool, RegexError> {
        match self {
            Matcher::Rust(re) => Ok(re.is_match(hay)),
            _ => self.find_at(hay, 0).map(|m| m.is_some()),
        }
    }

    /// Advance one character after an empty match so no position yields two matches.
    pub fn find_all(&self, hay: &[u8]) -> Result<Vec<Range<usize>>, RegexError> {
        let mut out = Vec::new();
        let mut at = 0;
        while at <= hay.len() {
            let Some(m) = self.find_at(hay, at)? else { break };
            at = if m.is_empty() {
                next_char(hay, m.end)
            } else {
                m.end
            };
            out.push(m);
        }
        Ok(out)
    }
}

/// Advances one UTF-8 character, or a single byte at a malformed sequence.
/// At the end, returns one byte past it.
pub(crate) fn next_char(hay: &[u8], at: usize) -> usize {
    let width = hay.get(at).copied().map_or(1, utf8_width);
    if width > 1
        && hay
            .get(at..at + width)
            .is_some_and(|s| std::str::from_utf8(s).is_ok())
    {
        at + width
    } else {
        at + 1
    }
}

pub(crate) fn utf8_width(lead: u8) -> usize {
    match lead {
        0xf0.. => 4,
        0xe0.. => 3,
        0xc0.. => 2,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_matches_advance_over_malformed_bytes_one_at_a_time() {
        let matcher = Pattern::compile("a|^", Syntax::Ned, CaseMode::Exact, Context::Grep)
            .unwrap()
            .matcher()
            .unwrap();
        for bytes in [b"\xffa", b"\xc2a", b"\xe2a", b"\xf0a"] {
            assert_eq!(matcher.find_all(bytes).unwrap(), [0..0, 1..2]);
        }
    }

    #[test]
    fn implicit_emacs_capture_after_the_largest_number_is_invalid() {
        let src = format!(r"\(?{}:a\)\(b\)", usize::MAX);
        assert!(matches!(
            Pattern::compile(&src, Syntax::Emacs, CaseMode::Exact, Context::Buffer),
            Err(RegexError::Syntax(_))
        ));
    }

    #[test]
    fn patterns_escalate_only_when_needed() {
        use Context::{Buffer, Grep, Names, Picker};
        use Engine::{Fancy, Rust};
        use Syntax::{Ned, Pcre, Python};

        for (syntax, re, context, expected) in [
            (Ned, r"\bfoo\b", Buffer, Rust),
            (Ned, r"(?<=x)y", Buffer, Fancy),
            (Ned, r"(\w)\1", Picker, Fancy),
            (Ned, "a++b", Buffer, Fancy),
            (Ned, r"\p{L}+", Buffer, Rust),
            (Ned, "x}+", Buffer, Rust),
            (Ned, "a++a", Names, Rust),
            #[cfg(feature = "pcre2")]
            (Ned, r"(?<=x)y", Grep, Engine::Pcre2),
            (Pcre, r"(?<=x)y", Buffer, Fancy),
            (Pcre, r"\p{Greek}+", Grep, Rust),
            (Python, r"(make|defun)\s+(?P<name>\w+)", Buffer, Rust),
            (Python, r"(a)\1", Buffer, Fancy),
            (Python, r"foo(?=bar)", Buffer, Fancy),
        ] {
            let engine = Pattern::compile(re, syntax, CaseMode::Smart, context).map(|p| p.engine());
            assert_eq!(engine, Ok(expected), "{syntax:?} {re:?} in {context:?}");
        }
    }

    #[test]
    fn translations_are_validated_when_compiled() {
        for (syntax, re) in [
            (Syntax::Ned, "("),
            (Syntax::Emacs, r"\(foo"),
            (Syntax::Emacs, "[abc"),
            (Syntax::Emacs, "[z-a]"),
            (Syntax::Emacs, r"\(a\)\2"),
            (Syntax::Python, "(?P<n>a"),
        ] {
            assert!(
                matches!(
                    Pattern::compile(re, syntax, CaseMode::Smart, Context::Buffer),
                    Err(RegexError::Syntax(_))
                ),
                "{syntax:?} {re:?}"
            );
        }
    }

    #[test]
    fn newline_reach_is_known_per_engine() {
        let reach = |p: &str| {
            Pattern::compile(p, Syntax::Ned, CaseMode::Exact, Context::Buffer)
                .unwrap()
                .newline_reach()
        };
        assert_eq!(reach("foo.*bar"), Some(0));
        assert_eq!(reach(r"foo\nbar"), Some(1));
        assert_eq!(reach(r"\s+"), None);
        assert_eq!(reach(r"(?<=x)y"), Some(0));
        assert_eq!(reach(r"(?<=x)\s+"), None);
        let len = |p: &str, case| {
            Pattern::compile(p, Syntax::Ned, case, Context::Buffer)
                .unwrap()
                .max_len()
        };
        assert_eq!(len(r"foo[0-9]{2}", CaseMode::Exact), Some(5));
        assert_eq!(len(r"foo\d", CaseMode::Exact), Some(7));
        assert_eq!(len("foo", CaseMode::Fold), Some(9));
        assert_eq!(len("foo.*", CaseMode::Exact), None);
        assert_eq!(Pattern::isearch("ab c", true, CaseMode::Exact).max_len(), None);
        assert_eq!(Pattern::isearch("abc", true, CaseMode::Exact).max_len(), Some(3));
    }
}
