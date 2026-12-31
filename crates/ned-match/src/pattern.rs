// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! All query components share one case rule. Text steps must all pass, and annotation steps
//! are checked separately.

use std::borrow::Cow;
use std::fmt;
use std::ops::Range;
use std::sync::{Arc, OnceLock};

use regex_syntax::hir::{self, Hir, HirKind, Look};

use crate::arena::{Chunk, clip, name_start};
use crate::matchers::flex::Flex;
use crate::matchers::initialism::Initialism;
use crate::matchers::literal::{Literal, Prefix};
use crate::matchers::regex::{self as rx, Regex};
use crate::matchers::{Matcher, Step, literal_hir};

const AFFIXES: [char; 7] = ['%', '!', '&', ',', '=', '^', '~'];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Case {
    Fold,
    Exact,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Style {
    /// Match the text as a literal or a regexp.
    Default,
    Literal,
    Prefix,
    /// `~`: the letters in order, anywhere.
    Flex,
    /// `,`: every letter at a word start, in order.
    Initialism,
    /// `%` folds diacritics when a [`Dialect`] supplies the fold. Otherwise it matches literally.
    CharFold,
    RegexpEnd,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Component {
    pub style: Style,
    /// The text without its affixes.
    pub text: String,
    pub negated: bool,
    /// Under `!` or `&`: a predicate, which filters but is never highlighted.
    /// Even `!!foo` filters without highlighting.
    pub predicate: bool,
    /// The coordinator applies `&` only when the store has annotations.
    pub annotation: bool,
}

impl Component {
    fn new(style: Style, text: &str) -> Self {
        Self {
            style,
            text: text.to_owned(),
            negated: false,
            predicate: false,
            annotation: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Query {
    components: Vec<Component>,
    case: Case,
}

impl Query {
    /// Parses `input` (the part after the completion boundary: for a file prompt, the last component).
    pub fn parse(input: &str) -> Self {
        Self {
            components: split(input).iter().filter_map(|c| dispatch(c)).collect(),
            case: smart_case(input),
        }
    }

    pub fn components(&self) -> &[Component] {
        &self.components
    }

    pub fn case(&self) -> Case {
        self.case
    }
}

/// Unescape spaces but keep paired backslashes for regexps.
fn split(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'\\') => {
                chars.next();
                current.push_str("\\\\");
            }
            '\\' if chars.peek() == Some(&' ') => {
                chars.next();
                current.push(' ');
            }
            ' ' => {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(c),
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// `$` takes precedence over style affixes. `!` and `&` dispatch the remainder again.
fn dispatch(mut component: &str) -> Option<Component> {
    let mut negated = false;
    let mut annotation = false;
    let mut predicate = false;
    let (style, text) = loop {
        let first = component.chars().next()?;
        let last = component.chars().next_back()?;
        let lone = component.len() == first.len_utf8();
        if !lone
            && first != '!'
            && first != '&'
            && last == '$'
            && !component[first.len_utf8()..component.len() - 1].contains('\n')
        {
            break (Style::RegexpEnd, &component[..component.len() - 1]);
        }
        let (affix, rest) = if AFFIXES.contains(&first) {
            if lone {
                return None;
            }
            (first, &component[first.len_utf8()..])
        } else if AFFIXES.contains(&last) {
            (last, &component[..component.len() - last.len_utf8()])
        } else {
            break (Style::Default, component);
        };
        match affix {
            '!' => negated = !negated,
            '&' => annotation = true,
            ',' => break (Style::Initialism, rest),
            '=' => break (Style::Literal, rest),
            '^' => break (Style::Prefix, rest),
            '~' => break (Style::Flex, rest),
            _ => break (Style::CharFold, rest),
        }
        predicate = true;
        component = rest;
    };
    Some(Component {
        negated,
        annotation,
        predicate,
        ..Component::new(style, text)
    })
}

fn smart_case(input: &str) -> Case {
    if ned_base::case::has_upper_case(input, true) {
        Case::Exact
    } else {
        Case::Fold
    }
}

pub trait Dialect: Send + Sync {
    /// Translates `pattern` from the dialect's syntax. The `$` dispatcher passes the whole `X$`.
    /// Returning `None` leaves only the literal for the default style and skips a `$` component.
    fn regexp(&self, pattern: &str, case: Case) -> Option<Translation>;

    fn char_fold(&self, _text: &str, _case: Case) -> Option<Translation> {
        None
    }
}

pub enum Translation {
    /// A pattern in ned's syntax (Rust `regex`), scanned over the arena; `^` and `$` hold at item bounds.
    Regex(String),
    /// Lookaround and backreferences need a dialect matcher on individual items.
    Item(Arc<dyn ItemMatcher>),
}

pub trait ItemMatcher: Send + Sync {
    fn is_match(&self, item: &str) -> bool;

    /// Use capture groups when available, otherwise the whole match.
    fn spans(&self, item: &str, out: &mut Vec<Range<usize>>) -> bool;
}

#[derive(Clone, Default)]
pub struct PatternConfig {
    pub dialect: Option<Arc<dyn Dialect>>,
    /// Limit highlights to the name when it matches.
    pub paths: bool,
    /// Put name matches before path-only matches across all buckets instead of within each bucket.
    pub ranked_buckets: bool,
}

impl fmt::Debug for PatternConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PatternConfig")
            .field("dialect", &self.dialect.as_ref().map(|_| "…"))
            .field("paths", &self.paths)
            .field("ranked_buckets", &self.ranked_buckets)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathMatch {
    Name,
    Path,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Highlight {
    /// Byte offsets into the item.
    pub range: Range<usize>,
    /// The component's position in the highlight face cycle.
    pub component: usize,
}

pub struct Pattern {
    query: Query,
    steps: Vec<Step>,
    /// Maps each component to its sorted text step. Annotation and skipped components have none.
    of_component: Vec<Option<usize>>,
    plain: Vec<bool>,
    highlights: Vec<Highlighter>,
    on_annotation: Vec<Step>,
    paths: bool,
    ranked_buckets: bool,
}

impl fmt::Debug for Pattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pattern")
            .field("query", &self.query)
            .finish_non_exhaustive()
    }
}

impl Pattern {
    pub fn new(query: Query, config: &PatternConfig) -> Self {
        let case = query.case;
        let mut compiled = Vec::new();
        let mut plain = vec![false; query.components.len()];
        let mut highlights = Vec::new();
        let mut on_annotation = Vec::new();
        for (k, component) in query.components.iter().enumerate() {
            let Some(c) = compile(component, case, config.dialect.as_deref()) else {
                continue;
            };
            plain[k] = c.plain;
            let step = Step {
                matcher: c.matcher,
                negated: component.negated,
            };
            if component.annotation {
                on_annotation.push(step);
                continue;
            }
            if !component.predicate {
                highlights.push(Highlighter {
                    face: highlights.len(),
                    component: k,
                    source: c.highlight,
                });
            }
            compiled.push((step, k));
        }
        compiled.sort_by_key(|(step, _)| step.cost());
        let mut of_component = vec![None; query.components.len()];
        for (at, (_, k)) in compiled.iter().enumerate() {
            of_component[*k] = Some(at);
        }
        Self {
            steps: compiled.into_iter().map(|(step, _)| step).collect(),
            query,
            of_component,
            plain,
            highlights,
            on_annotation,
            paths: config.paths,
            ranked_buckets: config.ranked_buckets,
        }
    }

    pub fn compile(input: &str, config: &PatternConfig) -> Self {
        Self::new(Query::parse(input), config)
    }

    pub fn empty() -> Self {
        Self::new(Query::parse(""), &PatternConfig::default())
    }

    pub fn query(&self) -> &Query {
        &self.query
    }

    pub(crate) fn ranked_buckets(&self) -> bool {
        self.ranked_buckets
    }

    /// Whether there are no text steps. Annotation steps may still filter candidates.
    pub fn matches_everything(&self) -> bool {
        self.steps.is_empty()
    }

    /// Check annotations separately with [`Pattern::matches_annotation`]. Text is clipped
    /// and line feeds become spaces, as in the store.
    pub fn is_match(&self, item: &str) -> bool {
        let item = one_line(item);
        let lower = self.lower(&item);
        self.steps
            .iter()
            .all(|step| step.matcher.is_match(&item, &lower) != step.negated)
    }

    /// Negations always apply to the full path, even when the name matches.
    pub fn match_path(&self, path: &str) -> Option<PathMatch> {
        let path = one_line(path);
        let lower = self.lower(&path);
        self.match_split(&path, &lower, name_start(&path))
    }

    fn match_split(&self, path: &str, lower: &[u8], name: usize) -> Option<PathMatch> {
        let positive = || self.steps.iter().filter(|step| !step.negated);
        let mut negated = self.steps.iter().filter(|step| step.negated);
        if negated.any(|step| step.matcher.is_match(path, lower)) {
            return None;
        }
        if positive().all(|step| step.matcher.is_match(&path[name..], &lower[name..])) {
            Some(PathMatch::Name)
        } else if positive().all(|step| step.matcher.is_match(path, lower)) {
            Some(PathMatch::Path)
        } else {
            None
        }
    }

    pub fn has_annotation_components(&self) -> bool {
        !self.on_annotation.is_empty()
    }

    /// Whether the annotation satisfies all compiled `&` steps. A missing annotation is empty.
    pub fn matches_annotation(&self, annotation: Option<&str>) -> bool {
        let text = one_line(annotation.unwrap_or_default());
        let lower = self.lower(&text);
        self.on_annotation
            .iter()
            .all(|step| step.matcher.is_match(&text, &lower) != step.negated)
    }

    /// Highlight the first match per component, skipping predicates. For regexps, use the
    /// participating capture groups or the whole match if none participated.
    pub fn highlight(&self, item: &str, out: &mut Vec<Highlight>) {
        let item = one_line(item);
        let lower = self.lower(&item);
        let name = if self.paths { name_start(&item) } else { 0 };
        if name > 0 && self.match_split(&item, &lower, name) == Some(PathMatch::Name) {
            let from = out.len();
            self.highlight_in(&item[name..], &lower[name..], out);
            for highlight in &mut out[from..] {
                highlight.range = highlight.range.start + name..highlight.range.end + name;
            }
        } else {
            self.highlight_in(&item, &lower, out);
        }
    }

    fn highlight_in(&self, item: &str, lower: &[u8], out: &mut Vec<Highlight>) {
        let mut spans = Vec::new();
        for highlighter in &self.highlights {
            spans.clear();
            let found = match &highlighter.source {
                HighlightSource::Matcher => self.of_component[highlighter.component]
                    .is_some_and(|step| self.steps[step].matcher.spans(item, lower, &mut spans)),
                HighlightSource::Regex { pattern, regex } => regex
                    .get_or_init(|| rx::highlighter(pattern, self.query.case))
                    .as_ref()
                    .is_some_and(|regex| group_spans(regex, item, &mut spans)),
            };
            if found {
                out.extend(spans.drain(..).map(|range| Highlight {
                    range,
                    component: highlighter.face,
                }));
            }
        }
    }

    /// Prepare before publication to avoid compiling regexps on the core thread.
    pub fn prepare_highlights(&self) {
        for highlighter in &self.highlights {
            if let HighlightSource::Regex { pattern, regex } = &highlighter.source {
                regex.get_or_init(|| rx::highlighter(pattern, self.query.case));
            }
        }
    }

    pub(crate) fn highlights_pending(&self) -> bool {
        self.highlights.iter().any(|h| match &h.source {
            HighlightSource::Matcher => false,
            HighlightSource::Regex { regex, .. } => regex.get().is_none(),
        })
    }

    /// Whether every positive text step preserves a name match in the full path.
    /// If so, the coordinator can defer checking names until the snapshot needs them.
    pub(crate) fn name_implies_path(&self, chunk: &Chunk) -> bool {
        self.steps
            .iter()
            .all(|step| step.negated || step.matcher.name_implies_path(chunk))
    }

    pub(crate) fn steps(&self) -> &[Step] {
        &self.steps
    }

    pub(crate) fn step_of(&self, k: usize) -> Option<usize> {
        self.of_component[k]
    }

    pub(crate) fn is_plain(&self, k: usize) -> bool {
        self.plain[k]
    }

    fn lower<'a>(&self, item: &'a str) -> Cow<'a, [u8]> {
        if self.query.case == Case::Fold && item.bytes().any(|b| b.is_ascii_uppercase()) {
            Cow::Owned(item.to_ascii_lowercase().into_bytes())
        } else {
            Cow::Borrowed(item.as_bytes())
        }
    }
}

fn one_line(item: &str) -> Cow<'_, str> {
    let item = clip(item);
    if item.contains('\n') {
        Cow::Owned(item.replace('\n', " "))
    } else {
        Cow::Borrowed(item)
    }
}

fn group_spans(regex: &regex::Regex, item: &str, out: &mut Vec<Range<usize>>) -> bool {
    let Some(captures) = regex.captures(item) else {
        return false;
    };
    let before = out.len();
    out.extend(captures.iter().skip(1).flatten().map(|group| group.range()));
    if out.len() == before
        && let Some(whole) = captures.get(0)
    {
        out.push(whole.range());
    }
    true
}

struct Compiled {
    matcher: Matcher,
    plain: bool,
    highlight: HighlightSource,
}

impl Compiled {
    fn by_matcher(matcher: Matcher) -> Self {
        Self {
            matcher,
            plain: false,
            highlight: HighlightSource::Matcher,
        }
    }
}

fn compile(component: &Component, case: Case, dialect: Option<&dyn Dialect>) -> Option<Compiled> {
    let text = component.text.as_str();
    match component.style {
        Style::Default => Some(literal_or_regexp(text, case, dialect)),
        Style::Literal => Some(literal(text, case)),
        Style::CharFold => match dialect.and_then(|d| d.char_fold(text, case)) {
            Some(translation) => translated(translation, case),
            None => Some(literal(text, case)),
        },
        Style::Prefix => Some(Compiled::by_matcher(Prefix::compile(text, case))),
        Style::Flex => Some(Compiled::by_matcher(Flex::compile(text, case))),
        Style::Initialism => Some(Compiled::by_matcher(Initialism::compile(text, case))),
        Style::RegexpEnd => match dialect {
            Some(dialect) => translated(dialect.regexp(&format!("{text}$"), case)?, case),
            None => anchored_at_end(text, case),
        },
    }
}

fn literal(text: &str, case: Case) -> Compiled {
    Compiled {
        plain: true,
        ..Compiled::by_matcher(Literal::compile(text, case))
    }
}

fn translated(translation: Translation, case: Case) -> Option<Compiled> {
    match translation {
        Translation::Regex(pattern) => {
            let regex = rx::build(&rx::parse(&pattern, case)?)?;
            Some(Compiled {
                matcher: Matcher::Regex(Regex::new(regex)),
                plain: false,
                highlight: HighlightSource::regex(pattern),
            })
        }
        Translation::Item(item) => Some(Compiled::by_matcher(Matcher::Item(item))),
    }
}

/// The `$` dispatcher in ned's syntax: `text` must be a regexp of its own before it is anchored.
fn anchored_at_end(text: &str, case: Case) -> Option<Compiled> {
    let hir = rx::parse(text, case)?;
    let regex = rx::build(&Hir::concat(vec![hir, Hir::look(Look::EndLF)]))?;
    Some(Compiled {
        matcher: Matcher::Regex(Regex::new(regex)),
        plain: false,
        highlight: HighlightSource::regex(format!("(?:{text})$")),
    })
}

fn literal_or_regexp(text: &str, case: Case, dialect: Option<&dyn Dialect>) -> Compiled {
    let translation = match dialect {
        Some(dialect) => dialect.regexp(text, case),
        None => Some(Translation::Regex(text.to_owned())),
    };
    match translation {
        None => literal(text, case),
        Some(Translation::Regex(pattern)) => {
            union(text, &pattern, case).unwrap_or_else(|| literal(text, case))
        }
        Some(Translation::Item(item)) => Compiled::by_matcher(Matcher::Any(Box::new([
            Literal::compile(text, case),
            Matcher::Item(item),
        ]))),
    }
}

/// Return `None` to fall back to the literal. A regexp matching `text` can cover the literal
/// alone only if it has no boundary, anchor or inline flag.
fn union(text: &str, pattern: &str, case: Case) -> Option<Compiled> {
    let exact = rx::parse(pattern, Case::Exact)?;
    if let HirKind::Literal(hir::Literal(bytes)) = exact.kind()
        && **bytes == *text.as_bytes()
    {
        return Some(literal(text, case));
    }
    let hir = match case {
        Case::Exact => exact,
        Case::Fold => rx::parse(pattern, case)?,
    };
    let alone = rx::build(&hir)?;
    // The literal already encodes the case table. Folding it again would admit e.g. K for k.
    // A leftmost-first alternation prefers the literal on ties and keeps the regexp's captures.
    let literal = literal_hir(text, case);
    let highlight = HighlightSource::regex(format!("(?-i:{literal})|(?:{pattern})"));
    if hir.properties().look_set().is_empty() && !sets_flags(pattern) && alone.is_match(text) {
        return Some(Compiled {
            matcher: Matcher::Regex(Regex::new(alone)),
            plain: false,
            highlight,
        });
    }
    let both = rx::build(&Hir::alternation(vec![literal, hir]))?;
    Some(Compiled {
        matcher: Matcher::Regex(Regex::new(both)),
        plain: false,
        highlight,
    })
}

/// An inline flag can change case sensitivity and make the regexp miss a literal match.
fn sets_flags(pattern: &str) -> bool {
    pattern
        .match_indices("(?")
        .any(|(at, _)| pattern[at + 2..].starts_with(['i', 'm', 's', 'u', 'x', 'R', 'U', '-']))
}

struct Highlighter {
    /// Index in the face cycle, counting only components with a highlighter.
    face: usize,
    /// Index in the parsed query, including predicates and skipped components.
    component: usize,
    source: HighlightSource,
}

enum HighlightSource {
    Matcher,
    Regex {
        pattern: String,
        regex: OnceLock<Option<regex::Regex>>,
    },
}

impl HighlightSource {
    fn regex(pattern: String) -> Self {
        Self::Regex {
            pattern,
            regex: OnceLock::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn component(style: Style, text: &str) -> Component {
        Component::new(style, text)
    }

    fn parsed(input: &str) -> Vec<Component> {
        Query::parse(input).components
    }

    #[test]
    fn input_splits_on_unescaped_spaces() {
        assert_eq!(split("foo  bar "), ["foo", "bar"]);
        assert_eq!(split(r"path\ with x"), ["path with", "x"]);
        assert_eq!(split(r"a\\ b"), [r"a\\", "b"]);
        assert_eq!(split(r"a\\\ b"), [r"a\\ b"]);
        assert!(split("   ").is_empty());
    }

    #[test]
    fn lone_affixes_are_ignored_and_negation_dispatches_again() {
        assert!(parsed("! = ^ ~ , % &").is_empty());
        assert!(parsed("!!").is_empty());
        assert_eq!(
            parsed("!!foo"),
            [Component {
                predicate: true,
                ..component(Style::Default, "foo")
            }]
        );
        let not_flex = Component {
            negated: true,
            predicate: true,
            ..component(Style::Flex, "fb")
        };
        assert_eq!(parsed("!~fb"), std::slice::from_ref(&not_flex));
        assert_eq!(parsed("~fb!"), [component(Style::Flex, "fb!")]);
        assert_eq!(parsed("fb~!"), [not_flex]);
        let annotation = parsed("&doc");
        assert!(annotation[0].annotation && annotation[0].predicate && !annotation[0].negated);
    }

    #[test]
    fn a_long_paste_of_mixed_affixes_preserves_the_inner_dispatch() {
        let affixes = "!&".repeat(25_000);
        assert_eq!(parsed(&format!("{affixes}a${affixes}!")), parsed("!&a$"));
        assert_eq!(parsed(&format!("{affixes}a{affixes}")), parsed("&a"));
        assert!(parsed(&affixes).is_empty());
    }

    #[test]
    fn the_dollar_dispatcher_runs_first() {
        assert_eq!(parsed("py$"), [component(Style::RegexpEnd, "py")]);
        assert_eq!(parsed("$$"), [component(Style::RegexpEnd, "$")]);
        assert_eq!(parsed("=a.b$"), [component(Style::RegexpEnd, "=a.b")]);
        assert_eq!(parsed("$"), [component(Style::Default, "$")]);
        let not_end = parsed("!x$");
        assert_eq!(not_end[0].style, Style::RegexpEnd);
        assert!(not_end[0].negated);
        assert_eq!(parsed("&x$")[0].style, Style::RegexpEnd);
    }

    #[test]
    fn smart_case_follows_isearch_no_upper_case_p() {
        assert_eq!(Query::parse("foo bar").case(), Case::Fold);
        assert_eq!(Query::parse("foo Bar").case(), Case::Exact);
        assert_eq!(Query::parse(r"\Wfoo \S").case(), Case::Fold);
        assert_eq!(Query::parse(r"\\Foo").case(), Case::Exact);
        assert_eq!(Query::parse("café").case(), Case::Fold);
        assert_eq!(Query::parse("CAFÉ").case(), Case::Exact);
        assert_eq!(Query::parse("[:upper:]").case(), Case::Fold);
        assert_eq!(Query::parse("[[:upper:]]").case(), Case::Exact);
        assert_eq!(Query::parse("[a-z[:lower:]]").case(), Case::Exact);
        assert_eq!(Query::parse("[a][:upper:]").case(), Case::Fold);
        assert_eq!(Query::parse("[]x[:upper:]").case(), Case::Exact);
        assert_eq!(Query::parse(r"\[[:upper:]").case(), Case::Fold);
    }

    #[test]
    fn paths_match_and_highlight_by_name_first() {
        let paths = PatternConfig {
            paths: true,
            ..PatternConfig::default()
        };
        let ranges = |pattern: &Pattern, item: &str| {
            let mut out = Vec::new();
            pattern.highlight(item, &mut out);
            out.into_iter().map(|h| h.range).collect::<Vec<_>>()
        };
        let lib = Pattern::compile("lib", &paths);
        assert_eq!(lib.match_path("lib/python/libfoo.so"), Some(PathMatch::Name));
        assert_eq!(ranges(&lib, "lib/python/libfoo.so"), vec![11..14], "in the name");
        let plain = Pattern::compile("lib", &PatternConfig::default());
        assert_eq!(ranges(&plain, "lib/python/libfoo.so"), vec![0..3]);
        let file_a = Pattern::compile("file a", &paths);
        assert_eq!(file_a.match_path("a/b/c/d/file"), Some(PathMatch::Path));
        assert_eq!(ranges(&file_a, "a/b/c/d/file"), [8..12, 0..1], "over the path");
        assert_eq!(file_a.match_path("a/b/fil"), None);
        assert_eq!(
            Pattern::compile("b", &paths).match_path("a/b/"),
            Some(PathMatch::Name)
        );
        assert_eq!(Pattern::compile("file !d", &paths).match_path("a/d/file"), None);
    }

    #[test]
    fn highlights_cover_the_first_match_or_the_letters() {
        let pattern = Pattern::compile("lib ~py !test", &PatternConfig::default());
        let mut out = Vec::new();
        pattern.highlight("usr/lib/python", &mut out);
        assert_eq!(
            out,
            [
                Highlight {
                    range: 4..7,
                    component: 0
                },
                Highlight {
                    range: 8..9,
                    component: 1
                },
                Highlight {
                    range: 9..10,
                    component: 1
                },
            ]
        );
        out.clear();
        Pattern::compile(",ul", &PatternConfig::default()).highlight("usr/lib", &mut out);
        assert_eq!(
            out.iter().map(|h| h.range.clone()).collect::<Vec<_>>(),
            [0..1, 4..5]
        );
    }

    fn ranges(input: &str, item: &str) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        Pattern::compile(input, &PatternConfig::default()).highlight(item, &mut out);
        out.into_iter().map(|h| (h.range.start, h.range.end)).collect()
    }

    #[test]
    fn regexps_highlight_like_orderless_union() {
        assert_eq!(ranges("a.*", "a.*foo"), [(0, 3)]);
        assert_eq!(ranges("(foo|bar)x", "(foo|bar)x"), [(0, 10)]);
        assert_eq!(ranges("(foo|bar)x", "a barx"), [(2, 5)]);
        assert_eq!(ranges("py$", "a.py"), [(2, 4)]);
        assert_eq!(ranges("^usr", "Usr/usr"), [(0, 3)]);
        assert_eq!(ranges("é", "xÉ"), [(1, 3)]);
    }

    #[test]
    fn literal_highlights_use_the_same_case_classes_as_matching() {
        assert_eq!(ranges("k[0]", "K[0] k0"), [(7, 9)]);
        assert_eq!(ranges("s(0)", "ſ(0) s0"), [(7, 8)]);
        assert_eq!(ranges("k.*", "K.*xyz"), [(0, 3)]);
    }

    #[test]
    fn long_unicode_components_keep_filtering_and_highlighting() {
        for (style, count) in [("=", 100_000), ("^", 100_000), ("~", 24_000)] {
            // ẞ folds to ß, changing the byte length of the match.
            let input = format!("{style}ß{}", "é".repeat(count));
            let item = format!("ẞ{}", "É".repeat(count));
            let pattern = Pattern::compile(&input, &PatternConfig::default());
            assert_eq!(crate::filter(&pattern, ["other", &item]), [1], "{style}");
            assert!(pattern.is_match(&item));
            let mut highlights = Vec::new();
            pattern.highlight(&item, &mut highlights);
            assert_eq!(highlights.first().expect("start").range.start, 0);
            assert_eq!(highlights.last().expect("end").range.end, item.len());
        }
    }
}
