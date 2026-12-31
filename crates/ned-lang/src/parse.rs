// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Whole-file and chunk parsing runs on the CPU pool. The core keeps immutable snapshots.
//! Replay pending edits on a worker's copy so readers can keep using the last parse.

use std::borrow::Borrow;
use std::ops::{ControlFlow, Range, RangeInclusive};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ned_base::budget::{self, SpanId};
use ned_base::{CancelToken, ColumnUnit, ErrorKind, Kinded, LanguageId, Version};
use ned_text::{Text, TxEdit, TxMap};
use tree_sitter::{InputEdit, Node, ParseOptions, ParseState, Parser, Point, Tree};

use crate::def::Fontify;
use crate::grammar::Grammar;
use crate::highlight::Recording;
use crate::inject::{self, InjectionResolver, Injections};
use crate::query::QuerySet;
use crate::syntax::Overrides;
use crate::syntax::overrides::OverrideKind;

/// Beyond this point replaying edits costs more than parsing from scratch.
pub const FULL_REPARSE_EDITS: usize = 20_000;

pub fn reparses_fully(edits: &[Arc<TxMap>]) -> bool {
    edits.iter().map(|m| m.edits().len()).sum::<usize>() > FULL_REPARSE_EDITS
        || !edits.iter().all(|map| map.can_replay())
}

/// Tree-sitter's input callback and edits address bytes with 32 bits.
pub const MAX_TREE_BYTES: usize = u32::MAX as usize;

/// Node offsets index the parsed version. Map them through later transactions before use.
#[derive(Clone, Debug)]
pub struct SyntaxTree {
    tree: Arc<Tree>,
    language: LanguageId,
    version: Version,
    text: Text,
    grammar: u64,
    /// Unique in the process; clones share it.
    serial: u64,
}

/// The highlighter keys recordings by tree and injection serials.
pub(crate) fn next_serial() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl SyntaxTree {
    pub(crate) fn new(
        tree: Tree,
        language: LanguageId,
        version: Version,
        text: Text,
        grammar: &Grammar,
    ) -> Self {
        Self {
            tree: Arc::new(tree),
            language,
            version,
            text,
            grammar: grammar.serial(),
            serial: next_serial(),
        }
    }

    #[inline]
    pub fn language(&self) -> LanguageId {
        self.language
    }

    #[inline]
    pub fn version(&self) -> Version {
        self.version
    }

    #[inline]
    pub fn root(&self) -> Node<'_> {
        self.tree.root_node()
    }

    #[inline]
    pub fn text(&self) -> &Text {
        &self.text
    }

    #[inline]
    pub fn tree(&self) -> &Tree {
        &self.tree
    }

    #[inline]
    pub fn grammar_serial(&self) -> u64 {
        self.grammar
    }

    #[inline]
    pub(crate) fn serial(&self) -> u64 {
        self.serial
    }

    /// Appends preserve node offsets, so the parse keeps its serial.
    #[must_use]
    pub fn extended(&self, text: &Text, version: Version) -> Self {
        debug_assert!(text.len() >= self.text.len(), "an extension only appends");
        Self {
            text: text.clone(),
            version,
            ..self.clone()
        }
    }

    pub(crate) fn shared(&self) -> Arc<Tree> {
        self.tree.clone()
    }

    /// Shift an untouched injection by replacing the prefix before its first byte.
    /// Only valid when the layer's own text and gaps are unchanged.
    pub(crate) fn moved(
        tree: &Arc<Tree>,
        language: LanguageId,
        grammar: u64,
        old: (usize, Point),
        new: (usize, Point),
        text: &Text,
        version: Version,
    ) -> Self {
        let tree = if old == new {
            tree.clone()
        } else {
            let mut tree = Tree::clone(tree);
            tree.edit(&InputEdit {
                start_byte: 0,
                old_end_byte: old.0,
                new_end_byte: new.0,
                start_position: Point::new(0, 0),
                old_end_position: old.1,
                new_end_position: new.1,
            });
            Arc::new(tree)
        };
        Self {
            tree,
            language,
            version,
            text: text.clone(),
            grammar,
            serial: next_serial(),
        }
    }
}

/// Freeing thousands of layer trees can take a frame. On the core, release the last clone
/// with [`ned_base::defer_drop`].
#[derive(Clone, Debug)]
pub struct Parsed {
    pub tree: SyntaxTree,
    pub injections: Injections,
    /// Visible captures prepared on the parse worker for trees with many root siblings.
    pub(crate) recordings: Option<Arc<[Recording]>>,
}

impl Parsed {
    /// Only valid when `text` extends the parsed text by appending bytes.
    #[must_use]
    pub fn extended(&self, text: &Text, version: Version) -> Self {
        Self {
            tree: self.tree.extended(text, version),
            injections: self.injections.extended(text, version),
            recordings: self.recordings.clone(),
        }
    }
}

#[derive(Clone)]
pub struct ParseJob {
    pub language: LanguageId,
    pub grammar: Grammar,
    pub text: Text,
    pub version: Version,
    pub previous: Option<Parsed>,
    /// Changes since `previous`, oldest first.
    /// The core composes successive changes into at most two maps.
    pub edits: Vec<Arc<TxMap>>,
    pub max_bytes: usize,
    pub injections: Option<InjectionSetup>,
    /// Visible ranges of this version for which the worker can prepare expensive highlights.
    pub viewports: Vec<Range<usize>>,
}

impl ParseJob {
    pub fn new(language: LanguageId, grammar: Grammar, text: Text, version: Version) -> Self {
        Self {
            language,
            grammar,
            text,
            version,
            previous: None,
            edits: Vec::new(),
            max_bytes: usize::MAX,
            injections: None,
            viewports: Vec::new(),
        }
    }
}

#[derive(Clone)]
pub struct InjectionSetup {
    pub queries: Arc<QuerySet>,
    pub resolver: Arc<dyn InjectionResolver>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseMode {
    Incremental,
    Full,
}

#[derive(Clone, Debug)]
pub struct ParseOutput {
    pub parsed: Parsed,
    pub mode: ParseMode,
    /// The job's wall time, for the parse-time prediction of the fresh-tree barrier.
    pub took: Duration,
    /// Load these languages and parse again using this result. Failed builds drop out of the list.
    pub pending: Vec<Arc<str>>,
    /// Combines edited text with tree-sitter's changed ranges. Empty after a full parse.
    /// Tree-sitter can omit edits that leave the syntax unchanged.
    pub changed: Vec<Range<usize>>,
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ParseError {
    #[error("the parse was cancelled")]
    Cancelled,
    #[error("{len} bytes is above the {max}-byte limit for tree-sitter")]
    TooLarge { len: usize, max: usize },
    /// A chunk's parse took twice its predicted CPU time and was stopped.
    #[error("the parse took twice its predicted CPU time")]
    Stopped,
    #[error("grammar {name}: {message}")]
    Language { name: String, message: String },
}

impl Kinded for ParseError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Cancelled => ErrorKind::Cancelled,
            Self::Stopped => ErrorKind::Timeout,
            Self::TooLarge { .. } => ErrorKind::TooLarge,
            Self::Language { .. } => ErrorKind::Unsupported,
        }
    }
}

pub fn run_parse(job: ParseJob, cancel: &CancelToken) -> Result<ParseOutput, ParseError> {
    let _span = budget::span(SpanId::ParseJob);
    let started = Instant::now();
    if cancel.is_cancelled() {
        return Err(ParseError::Cancelled);
    }
    let max = job.max_bytes.min(MAX_TREE_BYTES);
    if job.text.len() > max {
        return Err(ParseError::TooLarge {
            len: job.text.len(),
            max,
        });
    }
    let reusable = job.previous.as_ref().filter(|p| {
        p.tree.language == job.language
            && p.tree.grammar == job.grammar.serial()
            && !reparses_fully(&job.edits)
    });
    let old = reusable.map(|p| edited(p.tree.tree(), &job.edits));
    let mut parser = parser_for(&job.grammar)?;
    let tree = parse(&mut parser, &job.text, old.as_ref(), cancel, None)?;
    let host = SyntaxTree::new(tree, job.language, job.version, job.text.clone(), &job.grammar);
    let mode = if reusable.is_some() {
        ParseMode::Incremental
    } else {
        ParseMode::Full
    };
    let changed = old.as_ref().map_or_else(Vec::new, |old| {
        let mut changed: Vec<Range<usize>> = old
            .changed_ranges(host.tree())
            .map(|r| r.start_byte..r.end_byte)
            .collect();
        changed.extend(edited_text(&job.edits));
        merge(changed)
    });
    let (injections, pending) = match &job.injections {
        None => (Injections::default(), Vec::new()),
        Some(setup) => {
            let changes = reusable.map(|previous| (previous, Moves::through(&job.edits, Side::End, None)));
            let previous = changes.as_ref().map(|(previous, moves)| inject::Previous {
                injections: &previous.injections,
                edits: &job.edits,
                moves,
                changed: &changed,
            });
            inject::update(
                inject::Update {
                    host: &host,
                    host_queries: &setup.queries,
                    resolver: setup.resolver.as_ref(),
                    previous,
                    cancel,
                    deadline: None,
                    within: None,
                },
                &mut parser,
            )?
        }
    };
    let mut parsed = Parsed {
        tree: host,
        injections,
        recordings: None,
    };
    if let Some(setup) = &job.injections {
        parsed.prepare_highlights(&setup.queries, job.viewports, cancel);
        if cancel.is_cancelled() {
            return Err(ParseError::Cancelled);
        }
    }
    Ok(ParseOutput {
        parsed,
        mode,
        took: started.elapsed(),
        pending,
        changed,
    })
}

pub(crate) fn parser_for(grammar: &Grammar) -> Result<Parser, ParseError> {
    let mut parser = Parser::new();
    parser
        .set_language(grammar.language())
        .map_err(|e| ParseError::Language {
            name: grammar.name().to_owned(),
            message: e.to_string(),
        })?;
    Ok(parser)
}

/// Must measure CPU time on the calling thread. Return `None` if unavailable.
pub type CpuClock = fn() -> Option<Duration>;

/// Tree-sitter calls back every 100 operations. Sample less often to limit clock syscalls.
const CALLS_PER_READING: u32 = 8;

/// Use worker CPU time to exclude scheduling delays. Fall back to wall time if unavailable.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Deadline {
    clock: CpuClock,
    cpu: Option<Duration>,
    wall: Instant,
    calls: u32,
}

impl Deadline {
    pub(crate) fn after(clock: CpuClock, limit: Duration) -> Deadline {
        Deadline {
            clock,
            cpu: clock().map(|now| now.saturating_add(limit)),
            wall: Instant::now() + limit,
            calls: 0,
        }
    }

    pub(crate) fn passed(&mut self) -> bool {
        self.calls = self.calls.wrapping_add(1);
        if !self.calls.is_multiple_of(CALLS_PER_READING) {
            return false;
        }
        self.expired()
    }

    /// Short injection parses can finish without a progress callback.
    pub(crate) fn expired(&self) -> bool {
        self.cpu
            .and_then(|until| (self.clock)().map(|now| now > until))
            .unwrap_or_else(|| Instant::now() > self.wall)
    }
}

pub(crate) fn parse(
    parser: &mut Parser,
    text: &Text,
    old: Option<&Tree>,
    cancel: &CancelToken,
    mut deadline: Option<Deadline>,
) -> Result<Tree, ParseError> {
    let rope = text.rope();
    let len = rope.len_bytes();
    let mut read = |byte: usize, _: Point| -> &[u8] {
        if byte >= len {
            return &[];
        }
        let (chunk, start, _, _) = rope.chunk_at_byte(byte);
        &chunk.as_bytes()[byte - start..]
    };
    let mut stopped = false;
    let mut progress = |_: &ParseState| {
        if cancel.is_cancelled() {
            return ControlFlow::Break(());
        }
        if deadline.as_mut().is_some_and(Deadline::passed) {
            stopped = true;
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    };
    let options = ParseOptions::new().progress_callback(&mut progress);
    let tree = parser.parse_with_options(&mut read, old, Some(options));
    // A stopped parse leaves the parser mid-way; it is not reused after an error.
    tree.ok_or(if stopped {
        ParseError::Stopped
    } else {
        ParseError::Cancelled
    })
}

pub(crate) fn edited(tree: &Tree, maps: &[Arc<TxMap>]) -> Tree {
    let mut tree = tree.clone();
    for map in maps {
        for edit in map.edits() {
            tree.edit(&input_edit(edit));
        }
    }
    tree
}

fn edited_text(maps: &[Arc<TxMap>]) -> Vec<Range<usize>> {
    let mut written: Vec<Range<usize>> = Vec::new();
    for map in maps {
        for r in &mut written {
            let start = map.forward(r.start);
            r.end = map.forward(r.end).max(start);
            r.start = start;
        }
        written.extend(map.edits().iter().map(|e| e.start..e.new_end));
        written = merge(written);
    }
    written
}

pub(crate) fn merge(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.sort_unstable_by_key(|r| (r.start, r.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for r in ranges {
        match merged.last_mut() {
            Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
            _ => merged.push(r),
        }
    }
    merged
}

pub(crate) fn input_edit(e: &TxEdit) -> InputEdit {
    let point = |p: ned_text::Point| Point::new(p.row as usize, p.column as usize);
    InputEdit {
        start_byte: e.start,
        old_end_byte: e.old_end,
        new_end_byte: e.new_end,
        start_position: point(e.start_point),
        old_end_position: point(e.old_end_point),
        new_end_position: point(e.new_end_point),
    }
}

pub(crate) fn point_at(text: &Text, byte: usize) -> Point {
    let (row, column) = text.to_line_col(byte, ColumnUnit::Byte);
    Point::new(row as usize, column as usize)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Side {
    /// Insertions at a token's start precede it so they don't inherit its face.
    Start,
    /// Insertions at the end follow the token, as for [`TxMap::forward`].
    End,
}

impl Side {
    pub(crate) fn through(self, map: &TxMap, p: usize) -> usize {
        let q = map.forward(p);
        match self {
            Self::End => q,
            // Edit starts are in final coordinates, so search for `q`.
            Self::Start => match map.edits().binary_search_by_key(&q, |e| e.start) {
                Ok(i) => map.edits()[i].new_end,
                Err(_) => q,
            },
        }
    }
}

/// Compose the transactions once so each position lookup takes logarithmic time.
/// Unchanged stretches shift by a constant. Replaced positions collapse to a point.
#[derive(Clone, Debug)]
pub(crate) struct Moves {
    /// Sorted by `from`. Each piece ends where the next starts.
    pieces: Vec<Piece>,
    last: usize,
}

/// End of the domain for an unbounded map.
const FAR: usize = usize::MAX / 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Piece {
    from: usize,
    map: Map,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Map {
    Shift(isize),
    To(usize),
}

impl Map {
    fn apply(self, p: usize) -> usize {
        match self {
            Self::Shift(d) => p.saturating_add_signed(d),
            Self::To(q) => q,
        }
    }
}

impl Moves {
    /// Pass maps oldest first. `within` uses positions in the oldest text.
    /// Restricting the map to a highlight window skips edits far from it.
    pub(crate) fn through<B: Borrow<TxMap>>(
        maps: &[B],
        side: Side,
        within: Option<RangeInclusive<usize>>,
    ) -> Self {
        let (first, last) = within.map_or((0, FAR), |r| (*r.start(), *r.end()));
        let mut moves = Self {
            pieces: vec![Piece {
                from: first,
                map: Map::Shift(0),
            }],
            last,
        };
        for map in maps {
            let (lo, hi) = (moves.apply(first), moves.apply(last));
            let step = pieces_of(map.borrow(), side, lo, hi);
            moves.pieces = compose(&moves.pieces, last, &step);
        }
        moves
    }

    #[inline]
    pub(crate) fn get(&self, p: usize) -> Option<usize> {
        let first = self.pieces.first()?.from;
        if p < first || p > self.last {
            return None;
        }
        Some(self.apply(p))
    }

    /// `p` must lie in the domain.
    #[inline]
    pub(crate) fn apply(&self, p: usize) -> usize {
        let i = self
            .pieces
            .partition_point(|piece| piece.from <= p)
            .saturating_sub(1);
        self.pieces[i].map.apply(p)
    }

    pub(crate) fn apply_range(&self, range: &Range<usize>) -> Range<usize> {
        let start = self.apply(range.start);
        start..self.apply(range.end).max(start)
    }
}

/// Include the shift from edits before `lo` so the pieces cover positions from zero.
fn pieces_of(map: &TxMap, side: Side, lo: usize, hi: usize) -> Vec<Piece> {
    let edits = map.edits();
    // Edit starts are in final coordinates.
    let old_start = |i: usize| map.backward(edits[i].start);
    let old_end = |i: usize| old_start(i) + (edits[i].old_end - edits[i].start);
    let first = partition(edits.len(), |i| old_end(i) + 1 < lo);
    let end = partition(edits.len(), |i| old_start(i) <= hi.saturating_add(1));
    let shift_after = |i: usize| edits[i].new_end as isize - old_end(i) as isize;
    let before = first.checked_sub(1).map_or(0, shift_after);
    let mut pieces = vec![Piece {
        from: 0,
        map: Map::Shift(before),
    }];
    for (i, edit) in edits.iter().enumerate().take(end).skip(first) {
        let (from, to) = (old_start(i), old_end(i));
        let new_end = edit.new_end;
        if side == Side::Start {
            // A node starting here follows the insertion. A node ending here stays before it.
            push(&mut pieces, from, Map::To(new_end));
        }
        if to > from {
            push(&mut pieces, from + 1, Map::To(new_end));
        }
        push(&mut pieces, to + 1, Map::Shift(shift_after(i)));
    }
    pieces
}

/// `g ∘ f` for `f` over its pieces up to `last` and `g` covering every position f maps to.
fn compose(f: &[Piece], last: usize, g: &[Piece]) -> Vec<Piece> {
    let mut out = Vec::with_capacity(f.len() + g.len());
    let at = |y: usize| g.partition_point(|piece| piece.from <= y).saturating_sub(1);
    for (k, piece) in f.iter().enumerate() {
        let end = f.get(k + 1).map_or(last, |next| next.from.saturating_sub(1));
        match piece.map {
            Map::To(q) => push(&mut out, piece.from, Map::To(g[at(q)].map.apply(q))),
            Map::Shift(d) => {
                let mut x = piece.from;
                let mut j = at(x.saturating_add_signed(d));
                loop {
                    let map = match g[j].map {
                        Map::Shift(e) => Map::Shift(d + e),
                        to @ Map::To(_) => to,
                    };
                    push(&mut out, x, map);
                    // The first position of this piece whose image is in g's next piece.
                    let Some(next) = g.get(j + 1) else { break };
                    let next_x = next.from as isize - d;
                    if next_x > end as isize {
                        break;
                    }
                    x = next_x.max(0) as usize;
                    j += 1;
                }
            }
        }
    }
    out
}

fn push(pieces: &mut Vec<Piece>, from: usize, map: Map) {
    if pieces.last().is_some_and(|last| last.from >= from) {
        pieces.pop();
    }
    if pieces.last().is_some_and(|last| last.map == map) {
        return;
    }
    pieces.push(Piece { from, map });
}

fn partition(n: usize, pred: impl Fn(usize) -> bool) -> usize {
    let (mut lo, mut hi) = (0, n);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if pred(mid) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

#[derive(Clone)]
pub struct ChunkJob {
    pub language: LanguageId,
    pub grammar: Grammar,
    pub text: Text,
    pub version: Version,
    /// The window the chunk tree parses: between line starts outside comments and strings.
    pub window: Range<usize>,
    /// Include enclosing bracket heads and closing lines to preserve the window's parse context.
    pub context: Vec<Range<usize>>,
    /// Only this part of the window can supply highlights, including injections.
    pub trusted: Range<usize>,
    pub check: ChunkCheck,
    pub injections: Option<InjectionSetup>,
    pub overrides: Option<OverrideKind>,
    pub fontify: Arc<Fontify>,
    /// What the parse is predicted to take: it stops at twice that, in CPU time.
    pub predicted: Duration,
    pub clock: CpuClock,
}

#[derive(Clone, Default)]
pub struct ChunkCheck {
    /// The tree the window was cut from, if one covered its start, and the maps of the change from that
    /// tree's text to the job's, oldest first.
    pub context: Option<(Parsed, Vec<Arc<TxMap>>)>,
    /// Whether the trusted range's start lies inside a comment or a string by that tree, or by the
    /// fontification checkpoints without one.
    pub inside: bool,
    /// The lines edited since that tree, in the job's text: an ERROR there is the edit's own.
    pub edited: Vec<Range<usize>>,
    /// Whether an edit in the window may have written or removed a comment or string delimiter,
    /// which can legitimately change the verdict.
    pub delimiter_edited: bool,
    /// Accept a guessed window despite errors until checkpoints can place a better one.
    pub guessed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkReject {
    /// The chunk and its context disagree on whether the trusted range starts inside a construct.
    Verdict,
    /// With a context tree, reject new ERROR or MISSING nodes outside edited lines.
    /// Without a context tree, only an error at a closing delimiter in the first 4 KiB
    /// suggests that the chunk lost its surrounding context.
    Error,
}

pub struct ChunkOutput {
    pub parsed: Parsed,
    pub overrides: Overrides,
    pub trusted: Range<usize>,
    pub took: Duration,
    pub rejected: Option<ChunkReject>,
    pub pending: Vec<Arc<str>>,
}

pub fn run_chunk(job: ChunkJob, cancel: &CancelToken) -> Result<ChunkOutput, ParseError> {
    let _span = budget::span(SpanId::ParseJob);
    let started = Instant::now();
    if cancel.is_cancelled() {
        return Err(ParseError::Cancelled);
    }
    let mut ranges = job.context.clone();
    ranges.push(job.window.clone());
    let ranges = merge(ranges);
    // Tree-sitter addresses the whole text, not the window, with 32 bits.
    if let Some(end) = ranges.iter().map(|r| r.end).max()
        && end > MAX_TREE_BYTES
    {
        return Err(ParseError::TooLarge {
            len: end,
            max: MAX_TREE_BYTES,
        });
    }
    let mut parser = parser_for(&job.grammar)?;
    parser
        .set_included_ranges(&inject::ts_ranges(&job.text, &ranges))
        .map_err(|e| ParseError::Language {
            name: job.grammar.name().to_owned(),
            message: format!("included ranges: {e:?}"),
        })?;
    let deadline = Deadline::after(job.clock, job.predicted.saturating_mul(2));
    let tree = parse(&mut parser, &job.text, None, cancel, Some(deadline))?;
    let host = SyntaxTree::new(tree, job.language, job.version, job.text.clone(), &job.grammar);
    let rejected = validate(&host, &job);
    let (injections, pending) = match (&job.injections, rejected) {
        (Some(setup), None) => inject::update(
            inject::Update {
                host: &host,
                host_queries: &setup.queries,
                resolver: setup.resolver.as_ref(),
                previous: None,
                cancel,
                deadline: Some(deadline),
                within: Some(job.trusted.clone()),
            },
            &mut parser,
        )?,
        _ => (Injections::default(), Vec::new()),
    };
    let overrides = job
        .overrides
        .filter(|_| rejected.is_none())
        .map_or_else(Overrides::new, |kind| {
            kind.compute_range(host.root(), &job.text, job.window.clone())
        });
    Ok(ChunkOutput {
        parsed: Parsed {
            tree: host,
            injections,
            recordings: None,
        },
        overrides,
        trusted: job.trusted,
        took: started.elapsed(),
        rejected,
        pending,
    })
}

fn validate(tree: &SyntaxTree, job: &ChunkJob) -> Option<ChunkReject> {
    let check = &job.check;
    if check.guessed {
        return None;
    }
    let trusted = &job.trusted;
    let root = tree.root();
    let inside = construct_around(root, trusted.start, &job.fontify).is_some();
    if inside != check.inside && !check.delimiter_edited {
        return Some(ChunkReject::Verdict);
    }
    if !root.has_error() {
        return None;
    }
    const CLOSER_CHECK_BYTES: usize = 4096;
    let on_edited_line = |p: usize| check.edited.iter().any(|e| e.start <= p && p <= e.end);
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        let start = node.start_byte();
        if (node.is_error() || node.is_missing()) && trusted.contains(&start) && !on_edited_line(start) {
            let excused = match &check.context {
                Some((context, maps)) => crate::syntax::overrides::old_position_through(maps, start)
                    .is_some_and(|old| error_around(context.tree.root(), old)),
                None => start >= job.window.start + CLOSER_CHECK_BYTES || !at_closer(&job.text, start),
            };
            if !excused {
                return Some(ChunkReject::Error);
            }
        }
        let descend = node.has_error() && node.end_byte() > trusted.start && start < trusted.end;
        if descend && cursor.goto_first_child() {
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return None;
            }
        }
    }
}

fn error_around(root: Node<'_>, pos: usize) -> bool {
    descend(root, pos, |n| n.is_error() || n.is_missing()).is_some()
}

/// Read bytes because `pos` need not be a character boundary.
fn at_closer(text: &Text, pos: usize) -> bool {
    let mut bytes = text.rope().bytes_at(pos.min(text.len()));
    let head = [bytes.next(), bytes.next(), bytes.next()];
    matches!(
        head,
        [Some(b'*'), Some(b'/'), _]
            | [Some(b')'), Some(b'"'), _]
            | [Some(b'`'), Some(b'`'), Some(b'`')]
            | [Some(b'}'), _, _]
    )
}

/// Walk down once. Each `Node::parent` would start again at the root.
fn descend<'t>(root: Node<'t>, pos: usize, mut found: impl FnMut(Node<'t>) -> bool) -> Option<Node<'t>> {
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        if found(node) {
            return Some(node);
        }
        if cursor.goto_first_child_for_byte(pos).is_none() || cursor.node().start_byte() > pos {
            return None;
        }
    }
}

/// Innermost comment or string strictly containing `pos`, excluding both boundaries.
pub fn construct_around<'t>(root: Node<'t>, pos: usize, fontify: &Fontify) -> Option<Node<'t>> {
    let mut innermost = None;
    descend(root, pos, |n| {
        if n.start_byte() < pos && pos < n.end_byte() && fontify.is_construct(n.kind()) {
            innermost = Some(n);
        }
        false
    });
    innermost
}

/// Outermost comment or string starting at `pos`.
pub fn construct_at<'t>(root: Node<'t>, pos: usize, fontify: &Fontify) -> Option<Node<'t>> {
    descend(root, pos, |n| {
        n.start_byte() == pos && fontify.is_construct(n.kind())
    })
}

#[cfg(test)]
mod tests {
    use ned_text::ChangeSet;

    use super::*;

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n.max(1) as u64) as usize
        }
    }

    fn transactions(rng: &mut Rng, len: usize, count: usize) -> Vec<TxMap> {
        let mut text = Text::from("x\n".repeat(len / 2).as_str());
        let mut maps = Vec::new();
        for _ in 0..count {
            let mut b = ChangeSet::builder(text.len());
            let mut at = 0;
            for _ in 0..1 + rng.below(4) {
                let start = at + rng.below(text.len().saturating_sub(at).min(40) + 1);
                if start > text.len() {
                    break;
                }
                let end = (start + rng.below(4)).min(text.len());
                let insert = ["", "a", "bc", "\n", "d\ne"][rng.below(5)];
                b.replace(start..end, insert);
                at = end + 1;
            }
            let changes = b.build();
            maps.push(TxMap::new(&text, &changes));
            changes.apply(&mut text);
        }
        maps
    }

    fn fold(maps: &[TxMap], side: Side, p: usize) -> usize {
        maps.iter().fold(p, |p, m| side.through(m, p))
    }

    #[test]
    fn composed_moves_map_every_position_as_the_transactions_do_one_by_one() {
        let mut rng = Rng(0x5eed_1234_abcd);
        for round in 0..300 {
            let len = 20 + rng.below(120);
            let count = 1 + rng.below(12);
            let maps = transactions(&mut rng, len, count);
            for side in [Side::Start, Side::End] {
                let moves = Moves::through(&maps, side, None);
                for p in 0..=len {
                    assert_eq!(
                        moves.apply(p),
                        fold(&maps, side, p),
                        "round {round} {side:?} position {p}"
                    );
                }
                let lo = rng.below(len);
                let hi = (lo + rng.below(30)).min(len);
                let window = Moves::through(&maps, side, Some(lo..=hi));
                for p in lo..=hi {
                    assert_eq!(
                        window.get(p),
                        Some(fold(&maps, side, p)),
                        "round {round} {side:?} window {lo}..={hi} position {p}"
                    );
                }
                assert_eq!(window.get(hi + 1), None);
            }
        }
    }

    #[test]
    fn the_first_parser_progress_poll_observes_cancellation() {
        let mut parser = Parser::new();
        parser
            .set_language(&crate::grammar::builtin::language("c").expect("static C"))
            .expect("language");
        let text = Text::from("int x;\n".repeat(1000).as_str());
        let cancel = CancelToken::detached();
        cancel.cancel();
        // Enter the parser directly to bypass run_parse's preflight check.
        assert!(matches!(
            parse(&mut parser, &text, None, &cancel, None),
            Err(ParseError::Cancelled)
        ));
    }
}
