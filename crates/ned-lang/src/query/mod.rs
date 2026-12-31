// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Pin queries with their grammars. Highlights come from Helix and nvim-treesitter.
//! Markdown textobjects follow Zed. Reject unsupported predicates.
//! Compiling a language's queries can take over 100 ms, so the editor uses the CPU pool.

pub mod compat;
pub mod faces;
mod files;
pub mod predicates;
mod set;

use std::collections::HashSet;
use std::fmt;
use std::io;
use std::ops::{ControlFlow, Range};
use std::sync::Arc;

use ned_base::{ErrorKind, Kinded};
use ned_text::Text;
use streaming_iterator::StreamingIterator;
use tree_sitter::{Language, Node, Query, QueryCursor, QueryMatch, TextProvider};

pub use faces::Face;
pub use files::QueryFiles;
pub use set::{PrepareError, Queries, QuerySet};

use crate::def::PatternRef;
use predicates::{Ancestry, Compiled, Directive, Predicate, PredicateError};

/// Cap matches in progress on every cursor. Repetitions like runs of comments
/// can otherwise cause cubic growth in the number of states.
/// At the limit, Tree-sitter can drop older matches.
pub const MATCH_LIMIT: u32 = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum QueryKind {
    Highlights,
    Injections,
    Locals,
    Textobjects,
    /// Definitions and references. The xref fallback uses the definitions.
    Tags,
    Folds,
    Rainbows,
}

impl QueryKind {
    pub const COUNT: usize = 7;

    /// Keep declaration order so `ALL[kind.index()] == kind`.
    pub const ALL: [QueryKind; Self::COUNT] = [
        Self::Highlights,
        Self::Injections,
        Self::Locals,
        Self::Textobjects,
        Self::Tags,
        Self::Folds,
        Self::Rainbows,
    ];

    pub const fn index(self) -> usize {
        self as usize
    }

    /// File stem and manifest key.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Highlights => "highlights",
            Self::Injections => "injections",
            Self::Locals => "locals",
            Self::Textobjects => "textobjects",
            Self::Tags => "tags",
            Self::Folds => "folds",
            Self::Rainbows => "rainbows",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.name() == name)
    }
}

/// Used when a pattern omits `(#set! priority N)`.
pub const DEFAULT_PRIORITY: u8 = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Paint {
    Face(Face),
    /// No face, hiding the faces of the captures around it (`@none`).
    Clear,
}

impl Paint {
    pub fn of_capture(name: &str) -> Option<Self> {
        match name {
            "none" => Some(Self::Clear),
            _ => Face::for_capture(name).map(Self::Face),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum QueryError {
    #[error("query file {0} does not exist")]
    NotFound(Arc<str>),
    #[error("{path}: {message}")]
    Inherits { path: Arc<str>, message: String },
    #[error("{path}:{line}:{column}: {message}")]
    Compile {
        path: Arc<str>,
        /// 1-based line.
        line: usize,
        /// 0-based column.
        column: usize,
        message: String,
    },
    #[error("{path}:{line}: #{operator} is not a predicate ned implements")]
    UnknownPredicate {
        path: Arc<str>,
        line: usize,
        operator: String,
    },
    #[error("{path}:{line}: #{operator}: {message}")]
    BadPredicate {
        path: Arc<str>,
        line: usize,
        operator: String,
        message: String,
    },
    #[error("{path}:{line}: no pattern starts on this line to switch off")]
    NoPattern { path: Arc<str>, line: usize },
    #[error("{path}: {source}")]
    Io {
        path: Arc<str>,
        #[source]
        source: io::Error,
    },
}

impl Kinded for QueryError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::NotFound(_) => ErrorKind::NotFound,
            Self::Io { source, .. } => ErrorKind::of_io(source),
            Self::Inherits { .. }
            | Self::Compile { .. }
            | Self::UnknownPredicate { .. }
            | Self::BadPredicate { .. }
            | Self::NoPattern { .. } => ErrorKind::InvalidArgument,
        }
    }
}

pub struct LangQuery {
    kind: QueryKind,
    path: Arc<str>,
    query: Query,
    patterns: Box<[PatternInfo]>,
    paints: Box<[Option<Paint>]>,
}

#[derive(Debug)]
struct PatternInfo {
    predicates: Box<[Predicate]>,
    directives: Box<[Directive]>,
    priority: u8,
}

impl LangQuery {
    pub fn compile(
        language: &Language,
        kind: QueryKind,
        path: &str,
        files: &QueryFiles,
    ) -> Result<Self, QueryError> {
        Self::compile_without(language, kind, path, files, &[])
    }

    /// Each skipped line in a query file must start a pattern or compilation fails.
    pub fn compile_without(
        language: &Language,
        kind: QueryKind,
        path: &str,
        files: &QueryFiles,
        skip: &[PatternRef],
    ) -> Result<Self, QueryError> {
        Self::compile_source(language, kind, path, files.resolve(path)?, skip)
    }

    fn compile_source(
        language: &Language,
        kind: QueryKind,
        path: &str,
        mut source: files::Source,
        skip: &[PatternRef],
    ) -> Result<Self, QueryError> {
        let mut query = new_query(language, &source)?;
        // The first compile locates patterns. Removing skipped ones here avoids work on every match.
        if let Some(text) = without(&query, &source, skip)? {
            source.text = text;
            query = new_query(language, &source)?;
        }
        let mut patterns = Vec::with_capacity(query.pattern_count());
        for i in 0..query.pattern_count() {
            let at = || source.locate(query.start_byte_for_pattern(i));
            patterns.push(pattern_info(&query, i, language, at)?);
        }
        let paints = match kind {
            QueryKind::Highlights => query
                .capture_names()
                .iter()
                .map(|name| Paint::of_capture(name))
                .collect(),
            _ => vec![None; query.capture_names().len()].into_boxed_slice(),
        };
        Ok(Self {
            kind,
            path: path.into(),
            query,
            patterns: patterns.into_boxed_slice(),
            paints,
        })
    }

    pub fn kind(&self) -> QueryKind {
        self.kind
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn query(&self) -> &Query {
        &self.query
    }

    #[inline]
    pub fn paint(&self, capture: u32) -> Option<Paint> {
        self.paints.get(capture as usize).copied().flatten()
    }

    #[inline]
    pub fn priority(&self, pattern: usize) -> u8 {
        self.patterns
            .get(pattern)
            .map_or(DEFAULT_PRIORITY, |p| p.priority)
    }

    /// Tree-sitter has already checked its own predicates. `scratch` holds node text
    /// that spans rope chunks.
    pub fn satisfies<'t>(
        &self,
        m: &QueryMatch<'_, 't>,
        root: Node<'t>,
        text: &Text,
        scratch: &mut String,
    ) -> bool {
        self.satisfies_in(m, &mut Ancestry::new(root), text, scratch)
    }

    #[inline]
    pub(crate) fn satisfies_in<'t>(
        &self,
        m: &QueryMatch<'_, 't>,
        ancestry: &mut Ancestry<'t>,
        text: &Text,
        scratch: &mut String,
    ) -> bool {
        match self.patterns.get(m.pattern_index) {
            Some(info) if !info.predicates.is_empty() => info
                .predicates
                .iter()
                .all(|p| p.holds(m.captures(), ancestry, text, scratch)),
            _ => true,
        }
    }

    /// Predicates cannot see ancestors above `node`. Returned captures include
    /// range adjustments and node filtering from directives.
    pub fn matches<'t>(
        &self,
        cursor: &mut QueryCursor,
        node: Node<'t>,
        text: &Text,
        range: Range<usize>,
    ) -> Vec<Match<'t>> {
        let mut found = Vec::new();
        let _ = self.for_each_match(cursor, node, text, range, |m| {
            found.push(m.clone());
            ControlFlow::Continue(())
        });
        found
    }

    pub fn for_each_match<'t>(
        &self,
        cursor: &mut QueryCursor,
        node: Node<'t>,
        text: &Text,
        range: Range<usize>,
        mut f: impl FnMut(&Match<'t>) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let mut scratch = String::new();
        let mut ancestry = Ancestry::new(node);
        cursor.set_match_limit(MATCH_LIMIT);
        cursor.set_byte_range(range);
        let mut matches = cursor.matches(&self.query, node, TextBytes::new(text));
        while let Some(m) = matches.next() {
            if !self.satisfies_in(m, &mut ancestry, text, &mut scratch) {
                continue;
            }
            let directives = self.patterns.get(m.pattern_index).map(|p| &*p.directives);
            f(&Match::new(m, directives.unwrap_or_default(), text, &mut scratch))?;
        }
        ControlFlow::Continue(())
    }

    /// The text of `capture` of match `m`, with the pattern's `#strip!` applied (tags' doc comments).
    pub fn capture_text(&self, m: &Match<'_>, capture: &MatchCapture<'_>, text: &Text) -> String {
        let mut scratch = String::new();
        let mut body = predicates::node_text(text, capture.range.clone(), &mut scratch).to_owned();
        let directives = self
            .patterns
            .get(m.pattern)
            .map(|p| &*p.directives)
            .unwrap_or_default();
        for directive in directives {
            if let Directive::Strip { capture: c, regex } = directive
                && *c == capture.index
            {
                body = regex.replace_all(&body, "").into_owned();
            }
        }
        body
    }
}

impl fmt::Debug for LangQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LangQuery")
            .field("kind", &self.kind)
            .field("path", &self.path)
            .field("patterns", &self.query.pattern_count())
            .finish()
    }
}

fn new_query(language: &Language, source: &files::Source) -> Result<Query, QueryError> {
    Query::new(language, &source.text).map_err(|e| {
        let (path, line) = source.locate(e.offset);
        QueryError::Compile {
            path,
            line,
            column: e.column,
            message: e.message.trim().to_owned(),
        }
    })
}

/// Blank skipped patterns with spaces, preserving newlines and byte offsets for
/// diagnostics. Return `None` to avoid recompiling when nothing was skipped.
fn without(query: &Query, source: &files::Source, skip: &[PatternRef]) -> Result<Option<String>, QueryError> {
    if skip.is_empty() {
        return Ok(None);
    }
    let mut text = source.text.clone().into_bytes();
    let mut skipped = HashSet::new();
    for i in 0..query.pattern_count() {
        let start = query.start_byte_for_pattern(i);
        let (file, line) = source.locate(start);
        if let Some(entry) = skip.iter().find(|s| *s.file == *file && s.line == line) {
            for byte in &mut text[start..query.end_byte_for_pattern(i)] {
                if *byte != b'\n' {
                    *byte = b' ';
                }
            }
            skipped.insert(entry);
        }
    }
    let files: HashSet<&str> = source.files().collect();
    if let Some(stale) = skip
        .iter()
        .find(|s| files.contains(&*s.file) && !skipped.contains(s))
    {
        return Err(QueryError::NoPattern {
            path: stale.file.clone(),
            line: stale.line,
        });
    }
    if skipped.is_empty() {
        return Ok(None);
    }
    // Pattern boundaries fall between characters, so blanking whole patterns preserves UTF-8.
    Ok(Some(String::from_utf8_lossy(&text).into_owned()))
}

fn pattern_info(
    query: &Query,
    i: usize,
    language: &Language,
    at: impl Fn() -> (Arc<str>, usize),
) -> Result<PatternInfo, QueryError> {
    if let Some((property, positive)) = query.property_predicates(i).first() {
        let (path, line) = at();
        // `#is?` and `#is-not?` test properties nothing evaluates; accepting them would over-match.
        return Err(QueryError::UnknownPredicate {
            path,
            line,
            operator: format!("{} {}", if *positive { "is?" } else { "is-not?" }, property.key),
        });
    }
    let (mut tests, mut directives) = (Vec::new(), Vec::new());
    for p in query.general_predicates(i) {
        match predicates::compile(p, language) {
            Ok(Compiled::Predicate(test)) => tests.push(test),
            Ok(Compiled::Directive(directive)) => directives.push(directive),
            Err(error) => {
                let (path, line) = at();
                let operator = p.operator.to_string();
                return Err(match error {
                    PredicateError::Unknown => QueryError::UnknownPredicate { path, line, operator },
                    PredicateError::Bad(message) => QueryError::BadPredicate {
                        path,
                        line,
                        operator,
                        message,
                    },
                });
            }
        }
    }
    let mut priority = DEFAULT_PRIORITY;
    for property in query.property_settings(i) {
        if &*property.key == "priority" {
            let value = property.value.as_deref().and_then(|v| v.parse().ok());
            priority = value.ok_or_else(|| {
                let (path, line) = at();
                QueryError::BadPredicate {
                    path,
                    line,
                    operator: "set! priority".to_owned(),
                    message: "takes a number from 0 to 255".to_owned(),
                }
            })?;
        }
    }
    Ok(PatternInfo {
        predicates: tests.into_boxed_slice(),
        directives: directives.into_boxed_slice(),
        priority,
    })
}

#[derive(Clone, Debug)]
pub struct Match<'t> {
    pub pattern: usize,
    pub captures: Vec<MatchCapture<'t>>,
}

#[derive(Clone, Debug)]
pub struct MatchCapture<'t> {
    /// Index into the query's capture names.
    pub index: u32,
    pub node: Node<'t>,
    /// The captured range: the node's, unless `#offset!` or `#trim!` moved it.
    pub range: Range<usize>,
}

impl<'t> Match<'t> {
    fn new(m: &QueryMatch<'_, 't>, directives: &[Directive], text: &Text, scratch: &mut String) -> Self {
        let mut captures: Vec<MatchCapture<'t>> = m
            .captures()
            .iter()
            .map(|c| MatchCapture {
                index: c.index,
                node: c.node,
                range: c.node.byte_range(),
            })
            .collect();
        for directive in directives {
            match directive {
                Directive::SelectAdjacent { items, anchor } => {
                    select_adjacent(&mut captures, *items, *anchor);
                }
                _ => {
                    for capture in captures.iter_mut().filter(|c| c.index == directive.capture()) {
                        capture.range = directive.range(capture.range.clone(), text, scratch);
                    }
                }
            }
        }
        Self {
            pattern: m.pattern_index,
            captures,
        }
    }

    pub fn nodes(&self, index: u32) -> impl Iterator<Item = &MatchCapture<'t>> {
        self.captures.iter().filter(move |c| c.index == index)
    }
}

/// Keeps the run of `items` that ends next to `anchor` (tree-sitter-tags' `select-adjacent!`).
fn select_adjacent(captures: &mut Vec<MatchCapture<'_>>, items: u32, anchor: u32) {
    let Some(anchor_row) = captures
        .iter()
        .find(|c| c.index == anchor)
        .map(|c| c.node.start_position().row)
    else {
        return;
    };
    let mut item_rows: Vec<(usize, usize)> = captures
        .iter()
        .filter(|c| c.index == items)
        .map(|c| (c.node.start_position().row, c.node.end_position().row))
        .collect();
    item_rows.sort_unstable();
    let mut start_row = anchor_row;
    let mut keep_from = item_rows.len();
    while keep_from > 0 {
        let (first, last) = item_rows[keep_from - 1];
        if last + 1 < start_row {
            break;
        }
        keep_from -= 1;
        start_row = first;
    }
    let kept_from_row = item_rows.get(keep_from).map(|(first, _)| *first);
    captures
        .retain(|c| c.index != items || kept_from_row.is_some_and(|row| c.node.start_position().row >= row));
}

/// Nearby captures often share a rope chunk. Cache the last chunk to avoid repeated
/// rope descents. Nodes outside the text (from a stale tree) read as empty.
#[derive(Clone, Copy)]
pub struct TextBytes<'a> {
    text: &'a Text,
    chunk: &'a str,
    chunk_start: usize,
}

impl<'a> TextBytes<'a> {
    pub fn new(text: &'a Text) -> Self {
        Self {
            text,
            chunk: "",
            chunk_start: 0,
        }
    }

    fn in_chunk(&mut self, range: &Range<usize>) -> Option<&'a [u8]> {
        let inside = |c: &Self| c.chunk_start <= range.start && range.end <= c.chunk_start + c.chunk.len();
        if !inside(self) && range.start < self.text.len() {
            let (chunk, start, _, _) = self.text.rope().chunk_at_byte(range.start);
            (self.chunk, self.chunk_start) = (chunk, start);
        }
        inside(self)
            .then(|| &self.chunk.as_bytes()[range.start - self.chunk_start..range.end - self.chunk_start])
    }
}

impl<'a> TextProvider<&'a [u8]> for TextBytes<'a> {
    type I = ChunkBytes<'a>;

    fn text(&mut self, node: Node<'_>) -> Self::I {
        let range = node.byte_range();
        match self.in_chunk(&range) {
            Some(bytes) => ChunkBytes::One(Some(bytes)),
            None => ChunkBytes::Many(self.text.get_slice(range).map(|s| s.chunks())),
        }
    }
}

pub enum ChunkBytes<'a> {
    One(Option<&'a [u8]>),
    Many(Option<ned_text::Chunks<'a>>),
}

impl<'a> Iterator for ChunkBytes<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        match self {
            Self::One(bytes) => bytes.take(),
            Self::Many(chunks) => chunks.as_mut()?.next().map(str::as_bytes),
        }
    }
}
