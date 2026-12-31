// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Chunk trees are tree-sitter parses of a window of the text, run on the CPU pool beside the
//! whole-file parse. They paint inside their trusted ranges until a whole-file tree of their
//! version or newer replaces them.
//! After a distant jump, guessing the window start lets us paint before checkpoints
//! arrive. Guessed windows skip validation and must be replaced once their context is known.

use std::cell::Cell;
use std::ops::Range;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::LocalBoxFuture;
use ned_base::cpu_pool::Prio;
use ned_base::{BufferId, CancelToken, Cancelled, Pos, Version, ViewId};
use ned_lang::Parsed;
use ned_lang::parse::{
    ChunkCheck, ChunkJob, ChunkOutput, ParseError, ParseMode, construct_around, run_chunk,
};
use ned_lang::syntax::node::goto_first_child_for_pos;
use ned_lang::syntax::ppss::SPARSE_SPAN;
use ned_lang::syntax::{Overrides, ScanState, Syntax};
use ned_text::Text;
use tree_sitter::Node;

use super::barrier::MAX_PREDICTED;
use super::composed::Composed;
use super::fontify::{self, FONTIFY_SCAN};
use super::languages;
use super::sched::{self, Schedule};
use super::state::{MAX_CHUNKS, NO_OVERRIDES, SyntaxState, state, state_mut};
use crate::cx::Cx;
use crate::editor::Editor;
use crate::runtime::task::TaskScope;

pub const VIEWPORT_MARGIN: usize = 8 * 1024;

/// Both margins share this byte limit, even when a boundary moves to a line start.
pub const VIEWPORT_EXTRA: usize = 32 * 1024;

/// Per view and scheduling pass, including the margins around disjoint rows.
const VIEWPORT_BUDGET: usize = 256 * 1024;

pub const EDIT_MARGIN: usize = 2 * 1024;

pub const CLUSTER_GAP: usize = 4 * 1024;

/// What the edit windows of one view may cover together.
pub const EDIT_BUDGET: usize = 16 * 1024;

/// How far a window boundary moves to find a line start outside comments and strings.
const SLACK: usize = 4 * 1024;

/// How far a head reaches back from its bracket to the start of the bracket's construct.
const HEAD_REACH: usize = 1024;

const MAX_CONTEXT: usize = 16;

/// Bound the pre-parse scan to leave time for highlighting within 50 ms of a jump.
/// A distant closer can leave a MISSING node beyond the trusted range.
const CLOSER_SCAN: usize = 256 * 1024;

const CONTEXT_LINE: usize = 1024;

/// The checkpoint builder scans about this far in the time it takes to parse a chunk.
const GUESS_BEYOND: Pos = 1024 * 1024;

/// Wait this long after the last edit before renewing an edited viewport chunk.
pub const RENEWAL: Duration = Duration::from_millis(300);

/// Wait until the third cancellation because a line can arrive in two turns after a newline.
const HOLD_AFTER: u8 = 3;

/// Injections and error recovery can multiply per-byte costs. A timeout stops
/// retries until the text or view changes.
const LEAST_PREDICTED: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChunkKind {
    Viewport(ViewId),
    Edit(ViewId),
}

/// The trusted range and overrides use the parsed text's offsets.
/// Use [`Self::trusted_now`] for comparisons with the current text.
#[derive(Debug)]
pub struct ChunkTree {
    pub(crate) parsed: Parsed,
    pub(crate) change: Composed,
    pub(crate) trusted: Range<Pos>,
    /// The request can start inside a long comment that the syntax table paints.
    pub(crate) covered_from: Pos,
    pub(crate) kind: ChunkKind,
    pub(crate) overrides: Arc<Overrides>,
    /// Evict the least recently painted of the older trees first.
    pub(crate) painted: Cell<u64>,
    /// Injected languages were not ready when it was parsed: it is parsed again once they are.
    pub(crate) pending: Option<u64>,
    /// Reparse guessed windows once checkpoints reach their start.
    pub(crate) guessed: bool,
}

impl ChunkTree {
    pub fn parsed(&self) -> &Parsed {
        &self.parsed
    }

    pub fn version(&self) -> Version {
        self.parsed.tree.version()
    }

    pub fn kind(&self) -> ChunkKind {
        self.kind
    }

    pub fn guessed(&self) -> bool {
        self.guessed
    }

    pub fn change(&self) -> &Composed {
        &self.change
    }

    pub fn overrides(&self) -> &Overrides {
        &self.overrides
    }

    pub fn trusted_now(&self) -> Range<Pos> {
        let start = self.change.end_to_new(self.trusted.start);
        start..self.change.end_to_new(self.trusted.end).max(start)
    }

    /// Count the prefix left to the syntax table only while the text is unchanged.
    pub(super) fn covers(&self, range: &Range<Pos>) -> bool {
        if self.change.is_identity() {
            self.covered_from <= range.start && range.end <= self.trusted.end
        } else {
            contains(&self.trusted_now(), range)
        }
    }

    /// Only appended text is safe. A window that reached the old end may have
    /// been cut short and needs a new parse.
    pub(crate) fn extended(mut self, text: &Text, version: Version) -> Option<Self> {
        if self.trusted.end >= self.parsed.tree.text().len() {
            ned_base::defer_drop(self.parsed);
            return None;
        }
        self.parsed = self.parsed.extended(text, version);
        self.change = Composed::new(text.clone(), version);
        Some(self)
    }
}

#[derive(Debug)]
pub(crate) struct InFlight {
    injection_epoch: u64,
    pub(crate) serial: u64,
    pub(crate) kind: ChunkKind,
    /// Visible run or edit cluster in the original text.
    pub(crate) core: Range<Pos>,
    pub(crate) window: Range<Pos>,
    /// Bytes in the window and its context before the worker adds closing lines.
    pub(crate) bytes: usize,
    pub(crate) predicted: Duration,
    pub(crate) change: Composed,
    pub(crate) cancel: CancelToken,
    pub(crate) guessed: bool,
}

impl InFlight {
    fn core_now(&self) -> Range<Pos> {
        let start = self.change.end_to_new(self.core.start);
        start..self.change.end_to_new(self.core.end).max(start)
    }
}

/// Skip matching requests within this range until the text changes.
#[derive(Debug)]
pub(crate) struct Failure {
    pub(crate) kind: ChunkKind,
    pub(crate) core: Range<Pos>,
}

fn failed(state: &SyntaxState, kind: ChunkKind, range: &Range<Pos>) -> bool {
    state
        .chunk_failures
        .iter()
        .any(|f| f.kind == kind && contains(&f.core, range))
}

#[derive(Clone, Debug)]
pub(crate) struct Shown {
    pub(crate) view: ViewId,
    pub(crate) range: Range<Pos>,
    pub(crate) head: Pos,
}

/// A visible run can keep its colours after its tree is evicted.
/// Retained colours need the same invalidation checks as resident trees.
pub(crate) struct Retained {
    pub(super) range: Range<Pos>,
    pub(super) spans: Vec<ned_lang::HighlightSpan>,
    guessed_at: Option<Pos>,
    pending: Option<u64>,
}

/// Folds and truncated lines can hide megabytes between adjacent rows.
pub(crate) fn shown(ed: &Editor, b: BufferId) -> Vec<Shown> {
    let Some(buffer) = ed.buffers.get(b) else {
        return Vec::new();
    };
    let mut shown: Vec<Shown> = Vec::new();
    for (view, v) in ed.views.iter() {
        if v.buffer != b || v.visible.is_none_or(|s| s.version != buffer.version()) {
            continue;
        }
        for part in v.shown.iter().filter(|r| !r.is_empty()) {
            if let Some(last) = shown.last_mut()
                && last.view == view
                && part.start.saturating_sub(last.range.end) <= VIEWPORT_MARGIN
                && part.end - last.range.start <= VIEWPORT_BUDGET - VIEWPORT_EXTRA
            {
                last.range.end = part.end;
                continue;
            }
            shown.push(Shown {
                view,
                range: part.clone(),
                head: v.sels.primary().head,
            });
        }
    }
    shown
}

pub(crate) fn schedule(cx: &mut Cx<'_>, b: BufferId, views: &[Shown]) {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let Some(buffer) = ed.buffers.get(b) else {
        return;
    };
    let Some(state) = state(ed, b) else {
        return;
    };
    if views.is_empty() || !state.chunks_allowed() || state.synced() != buffer.version() {
        return;
    }
    let held = held_until(state, now);
    let edit_chunks = needs_chunks(state) && held.is_none();
    let mut viewports = Vec::new();
    let mut edits = Vec::new();
    let mut wake = held;
    for shown in views {
        match viewport_wanted(state, shown, now) {
            Wanted::Now(core) => viewports.push((shown.view, core)),
            Wanted::After(deadline) => wake = Some(wake.map_or(deadline, |w| w.min(deadline))),
            Wanted::No => {}
        }
        if edit_chunks {
            edits.push((shown.view, clusters(state, shown)));
        }
    }
    if let Some(deadline) = wake {
        sched::wake_at(cx, b, deadline);
    }
    // Decide which requests a scroll displaced once for the entire viewport. Requests
    // for separate visible runs of the same view must not cancel one another.
    if let Some(state) = state_mut(cx.editor(), b) {
        state
            .retained
            .retain(|run| views.iter().any(|v| contains(&run.range, &v.range)));
        let before = state.chunk_jobs.len();
        state.chunk_jobs.retain(|job| {
            let ChunkKind::Viewport(view) = job.kind else {
                return true;
            };
            let current = job.core_now();
            if views
                .iter()
                .any(|v| v.view == view && contains(&current, &v.range))
            {
                return true;
            }
            job.cancel.cancel();
            false
        });
        let removed = before - state.chunk_jobs.len();
        fontify::stats_mut(cx.editor()).chunks_cancelled += removed as u64;
    }
    for group in viewports.chunk_by(|a, b| a.0 == b.0) {
        let mut budget = VIEWPORT_BUDGET;
        for (view, core) in group {
            if let Some(used) = request(cx, b, ChunkKind::Viewport(*view), core.clone(), budget) {
                budget -= used;
            }
        }
    }
    for group in edits.chunk_by(|a, b| a.0 == b.0) {
        let mut budget = EDIT_BUDGET;
        for (view, clusters) in group {
            for cluster in clusters {
                match request(cx, b, ChunkKind::Edit(*view), cluster.clone(), budget) {
                    Some(used) => budget -= used,
                    None => break,
                }
            }
        }
    }
}

pub(super) fn needs_chunks(state: &SyntaxState) -> bool {
    state.whole().is_none()
        || (!state.is_fresh(state.synced()) && state.predicted(state.synced_text().len()) > MAX_PREDICTED)
}

enum Wanted {
    Now(Range<Pos>),
    After(std::time::Instant),
    No,
}

pub(super) fn retained_covers(state: &SyntaxState, range: &Range<Pos>) -> bool {
    state.retained.iter().any(|run| {
        contains(&run.range, range)
            && run.pending.is_none_or(|epoch| epoch == state.injection_epoch)
            && !run.guessed_at.is_some_and(|at| judged(state, at))
    })
}

fn viewport_wanted(state: &SyntaxState, shown: &Shown, now: std::time::Instant) -> Wanted {
    let range = shown.range.clone();
    let kind = ChunkKind::Viewport(shown.view);
    let in_flight = state
        .chunk_jobs
        .iter()
        .any(|j| j.kind == kind && contains(&j.core_now(), &range));
    // A loading text is parsed whole only once its last part is in.
    let light = !state.loading
        && state.blocked().is_none()
        && state.predicted(state.synced_text().len()) <= MAX_PREDICTED;
    if in_flight || state.whole().is_some() || light || failed(state, kind, &range) {
        return Wanted::No;
    }
    // A newer, narrower chunk paints over part of the chunk that covers the whole view.
    let stale = |chunk: &ChunkTree| chunk.pending.is_some_and(|epoch| epoch != state.injection_epoch);
    if state.chunks.iter().any(stale)
        && super::paint::carve(state, std::slice::from_ref(&range))
            .iter()
            .any(|(_, source)| matches!(source, super::paint::Source::Chunk(i) if stale(&state.chunks[*i])))
    {
        return Wanted::Now(range);
    }
    let covering = state.chunks.iter().rev().find(|c| c.covers(&range));
    let Some(chunk) = covering else {
        if retained_covers(state, &range) {
            return Wanted::No;
        }
        return Wanted::Now(range);
    };
    if chunk.pending.is_some_and(|epoch| epoch != state.injection_epoch) {
        return Wanted::Now(range);
    }
    if chunk.guessed && judged(state, chunk.trusted_now().start) {
        return Wanted::Now(range);
    }
    let trusted = chunk.trusted_now();
    let edited = chunk
        .change
        .written_in(trusted.clone())
        .iter()
        .any(|w| w.start < trusted.end);
    if !edited || state.job.is_some() {
        return Wanted::No;
    }
    match state.edited.map(|at| at + RENEWAL) {
        Some(due) if due > now => Wanted::After(due),
        _ => Wanted::Now(range),
    }
}

/// Benchmarks wait for scrolling to settle so viewport parses do not land during typing.
pub fn views_settled(ed: &Editor, b: BufferId, now: std::time::Instant) -> bool {
    let Some(buffer) = ed.buffers.get(b) else {
        return true;
    };
    let drawn = ed
        .views
        .iter()
        .filter_map(|(_, v)| v.visible.filter(|_| v.buffer == b))
        .all(|shown| shown.version == buffer.version());
    if !drawn || sched::marked(ed, b) {
        return false;
    }
    let Some(state) = state(ed, b) else {
        return true;
    };
    if state
        .chunk_jobs
        .iter()
        .any(|j| matches!(j.kind, ChunkKind::Viewport(_)))
    {
        return false;
    }
    if !state.chunks_allowed() {
        return true;
    }
    state.synced() == buffer.version()
        && !shown(ed, b)
            .iter()
            .any(|shown| matches!(viewport_wanted(state, shown, now), Wanted::Now(_)))
}

fn contains(outer: &Range<Pos>, inner: &Range<Pos>) -> bool {
    outer.start <= inner.start && inner.end <= outer.end
}

/// When typing repeatedly cancels parses, wait for a pause long enough to parse the burst.
fn held_until(state: &SyntaxState, now: std::time::Instant) -> Option<std::time::Instant> {
    let due = state.edited? + state.edit_hold?;
    (now < due).then_some(due)
}

fn clusters(state: &SyntaxState, shown: &Shown) -> Vec<Range<Pos>> {
    let view = shown.range.clone();
    let mut edits: Vec<Range<Pos>> = Vec::new();
    for (piece, source) in super::paint::carve(state, std::slice::from_ref(&view)) {
        let change = match source {
            super::paint::Source::Chunk(i) => &state.chunks[i].change,
            super::paint::Source::Whole => match state.whole() {
                Some(whole) => &whole.change,
                None => continue,
            },
            super::paint::Source::Table | super::paint::Source::Retained(_) => continue,
        };
        // written_in includes edits touching either edge. Clipping an adjacent insertion
        // to an empty range would keep requesting the line the next chunk already paints.
        for written in change.written_in(piece.clone()) {
            if written.is_empty() {
                // A deletion belongs to the piece at its position, or the final unterminated line.
                let at = written.start;
                let text = state.synced_text();
                if piece.contains(&at)
                    || (at == piece.end && at == text.len() && text.line_of(at) < text.line_count())
                {
                    edits.push(written);
                }
            } else {
                let overlap = written.start.max(piece.start)..written.end.min(piece.end);
                if !overlap.is_empty() {
                    edits.push(overlap);
                }
            }
        }
    }
    edits.sort_by_key(|r| r.start);
    let mut clusters: Vec<Range<Pos>> = Vec::new();
    for edit in edits {
        match clusters.last_mut() {
            Some(last) if edit.start <= last.end + CLUSTER_GAP => last.end = last.end.max(edit.end),
            _ => clusters.push(edit),
        }
    }
    let distance = |r: &Range<Pos>| {
        if shown.head < r.start {
            r.start - shown.head
        } else {
            shown.head.saturating_sub(r.end)
        }
    };
    clusters.sort_by_key(distance);
    let kind = ChunkKind::Edit(shown.view);
    clusters
        .into_iter()
        .filter(|cluster| cluster.len() + 2 * EDIT_MARGIN <= EDIT_BUDGET && !failed(state, kind, cluster))
        .filter(|cluster| {
            !state
                .chunk_jobs
                .iter()
                .any(|j| j.kind == kind && contains(&j.core_now(), cluster) && j.change.is_identity())
        })
        .collect()
}

struct Window {
    range: Range<Pos>,
    context: Vec<Range<Pos>>,
    trusted: Range<Pos>,
    check: ChunkCheck,
    unclosed: usize,
    guessed: bool,
}

fn context_tree(state: &SyntaxState, pos: Pos) -> Option<(&Parsed, &Composed)> {
    let chunk = state
        .chunks
        .iter()
        .rev()
        .find(|c| c.trusted_now().contains(&pos))
        .map(|c| (&c.parsed, &c.change));
    chunk.or_else(|| state.whole().map(|w| (&w.parsed, &w.change)))
}

#[derive(Clone, Copy)]
struct Place {
    depth: usize,
    inside: bool,
}

enum Judge<'a, 'text> {
    Tree {
        root: Node<'a>,
        change: &'a Composed,
        fontify: &'a ned_lang::def::Fontify,
    },
    Table(&'a Syntax<'text>),
}

impl Judge<'_, '_> {
    fn place(&self, pos: Pos) -> Option<Place> {
        self.places(&[pos]).pop().flatten()
    }

    /// Positions must be ascending. Newly inserted text can yield `None`.
    fn places(&self, positions: &[Pos]) -> Vec<Option<Place>> {
        match self {
            Self::Tree {
                root,
                change,
                fontify,
            } => {
                let old: Vec<Option<Pos>> = positions.iter().map(|&p| change.to_old(p)).collect();
                let known: Vec<Pos> = old.iter().flatten().copied().collect();
                let mut judged = tree_places(*root, &known, fontify).into_iter();
                old.iter().map(|o| o.and_then(|_| judged.next())).collect()
            }
            Self::Table(syntax) => {
                // Continue the scan instead of starting from the nearest checkpoint for each position.
                let mut last: Option<(Pos, ScanState)> = None;
                positions
                    .iter()
                    .map(|&pos| {
                        let state = match last.take() {
                            Some((at, state)) if at <= pos => syntax.fontify_from(&state, at, pos),
                            _ => syntax.fontify_state(pos, FONTIFY_SCAN + SLACK)?,
                        };
                        let place = Place {
                            depth: usize::try_from(state.depth()).unwrap_or(0),
                            inside: state.in_construct(),
                        };
                        last = Some((pos, state));
                        Some(place)
                    })
                    .collect()
            }
        }
    }

    fn construct(&self, pos: Pos) -> Option<(Pos, Option<Pos>)> {
        match self {
            Self::Tree {
                root,
                change,
                fontify,
            } => {
                let node = construct_around(*root, change.to_old(pos)?, fontify)?;
                Some((
                    change.to_new(node.start_byte()),
                    Some(change.end_to_new(node.end_byte())),
                ))
            }
            Self::Table(syntax) => {
                let state = syntax.fontify_state(pos, FONTIFY_SCAN + SLACK)?;
                let start = state.construct_start()?;
                Some((start, syntax.construct_end(&state, pos, FONTIFY_SCAN)))
            }
        }
    }
}

/// Prefer the shallowest line start outside strings and comments, breaking ties toward `from`.
fn boundary(judge: &Judge<'_, '_>, text: &Text, from: Pos, to: Pos) -> Option<Pos> {
    let (lo, hi) = (from.min(to), from.max(to));
    let mut candidates: Vec<Pos> = Vec::new();
    let first = text.line_of(lo);
    let last = text.line_of(hi);
    for line in first..=last {
        let start = text.line_range(line).start;
        if (lo..=hi).contains(&start) {
            candidates.push(start);
        }
    }
    let mid_line = candidates.is_empty();
    if mid_line {
        // Sample a separator in each block, including on lines with regularly spaced tokens.
        candidates.extend(
            (lo..=hi)
                .step_by(CUT_STEP)
                .filter_map(|p| blank_or_punctuation(text, p, (p + CUT_STEP).min(hi + 1))),
        );
    }
    let places = judge.places(&candidates);
    let mut judged: Vec<(Pos, Place)> = candidates
        .into_iter()
        .zip(places)
        .filter_map(|(p, place)| Some((p, place?)))
        .filter(|(_, place)| !place.inside)
        .collect();
    if from > to {
        judged.reverse();
    }
    judged
        .into_iter()
        .min_by_key(|(_, place)| place.depth)
        .map(|(p, _)| p)
        .or_else(|| {
            // A token can be longer than the entire slack. Its cut edge lies in the margin.
            let p = text.floor_char_boundary(from);
            (mid_line && judge.place(p).is_some_and(|place| !place.inside)).then_some(p)
        })
}

const CUT_STEP: usize = 64;

fn cut_byte(b: u8) -> bool {
    b.is_ascii_whitespace() || b.is_ascii_punctuation()
}

/// Both bounds may fall inside multibyte characters.
fn blank_or_punctuation(text: &Text, from: Pos, to: Pos) -> Option<Pos> {
    let from = from.min(text.len());
    text.rope()
        .bytes_at(from)
        .take(to.saturating_sub(from))
        .position(cut_byte)
        .map(|i| from + i)
}

/// Positions must be ascending. Count a position as inside a comment or string
/// only if it lies strictly between its boundaries.
/// Reuse one cursor because `Node::parent` would descend from the root for each lookup.
fn tree_places(root: Node<'_>, positions: &[Pos], fontify: &ned_lang::def::Fontify) -> Vec<Place> {
    let mut out = Vec::with_capacity(positions.len());
    let mut cursor = root.walk();
    let mut depth = 1;
    let mut construct = 0..0;
    for &pos in positions {
        if pos >= root.end_byte() {
            out.resize(
                positions.len(),
                Place {
                    depth: 1,
                    inside: false,
                },
            );
            break;
        }
        while depth > 1 && cursor.node().end_byte() <= pos {
            if !cursor.goto_next_sibling() {
                cursor.goto_parent();
                depth -= 1;
            }
        }
        let held = loop {
            let node = cursor.node();
            // A gap belongs to the parent. Keep the child for the next position.
            if depth > 1 && pos < node.start_byte() {
                break depth - 1;
            }
            // The outermost construct covers every nested one until we pass its end.
            if pos >= construct.end && fontify.is_construct(node.kind()) {
                construct = node.byte_range();
            }
            if !goto_first_child_for_pos(&mut cursor, pos, false) {
                break depth;
            }
            depth += 1;
        };
        out.push(Place {
            depth: held,
            inside: construct.start < pos && pos < construct.end,
        });
    }
    out
}

fn cut(
    state: &SyntaxState,
    text: &Text,
    kind: ChunkKind,
    core: &Range<Pos>,
    margin: usize,
) -> Option<Window> {
    let len = text.len();
    let fontify = &state.def().fontify;
    let nominal = core.start.saturating_sub(margin);
    let slack = SLACK.min(margin);
    let syntax = Syntax::fontifying(
        text,
        &state.def().syntax.syntax,
        &NO_OVERRIDES,
        Some(state.fontification()),
    );
    let context = context_tree(state, nominal);
    // Without checkpoints for constructs such as code fences, start at byte zero if it fits.
    let from_top =
        context.is_none() && !fontify.uses_checkpoints() && core.end <= core.len() + VIEWPORT_EXTRA;
    let guessed = context.is_none() && !from_top && !judged(state, nominal) && !reached_soon(state, nominal);
    let judge = match context {
        Some((parsed, change)) => Judge::Tree {
            root: parsed.tree.root(),
            change,
            fontify,
        },
        None => Judge::Table(&syntax),
    };
    let needs_string_tree =
        !fontify.syntactic && fontify.uses_checkpoints() && !fontify.string_nodes.is_empty();
    let mut trusted_from_start = false;
    let mut opening_quote = None;
    let start = if nominal == 0 || from_top {
        0
    } else if guessed {
        guessed_start(text, nominal, core.start, slack)
    } else if let Some(s) = boundary(&judge, text, nominal, nominal.saturating_sub(slack)) {
        s
    } else {
        let nominal = text.floor_char_boundary(nominal);
        let (begin, end) = judge.construct(nominal)?;
        let viewport = matches!(kind, ChunkKind::Viewport(_));
        let quote = needs_string_tree
            .then(|| string_head(&syntax, text, nominal, begin))
            .flatten();
        match (end, quote) {
            (Some(end), _) if end <= core.start => {
                trusted_from_start = true;
                end
            }
            _ if core.end.saturating_sub(begin) <= core.len() + VIEWPORT_EXTRA => {
                let line = text.line_range(text.line_of(begin)).start;
                if core.start.saturating_sub(line) <= VIEWPORT_EXTRA {
                    line
                } else {
                    begin
                }
            }
            (_, Some((head, cut))) => {
                opening_quote = Some(head);
                cut
            }
            // Leave the oversized construct to the syntactic pass and parse only what follows.
            (Some(end), _) if viewport && end < core.end => {
                trusted_from_start = true;
                end
            }
            _ => return None,
        }
    };
    // Both margins share the same cap.
    let room = (core.len() + VIEWPORT_EXTRA).saturating_sub(core.end.saturating_sub(start));
    let end_margin = margin.min(room.saturating_sub(slack));
    let nominal_end = (core.end + end_margin).min(len);
    let (end, check_tail) = if nominal_end >= len {
        (len, false)
    } else {
        let far = (nominal_end + slack.min(room - end_margin)).min(len);
        let line_end = text.line_range(text.line_of(nominal_end)).end;
        // An unverified cut is safe beyond the trusted range. Extending to the next
        // line break could include the entire file.
        match boundary(&judge, text, nominal_end, far) {
            Some(end) => (end, false),
            None if line_end <= far => (line_end, true),
            None => (
                blank_or_punctuation(text, nominal_end, far)
                    .unwrap_or_else(|| text.floor_char_boundary(nominal_end)),
                true,
            ),
        }
    };
    let end = end.max(core.end).min(len);
    let trusted = match kind {
        ChunkKind::Viewport(_) => {
            let lo = if start == 0 || trusted_from_start {
                start
            } else {
                (start + margin / 2).min(core.start)
            };
            let hi = if end == len {
                len
            } else {
                end.saturating_sub(margin / 2).max(core.end)
            };
            lo..hi
        }
        ChunkKind::Edit(_) => {
            // Include line breaks so the chunk covers every byte the edit wrote.
            let first = text.line_range(text.line_of(core.start)).start;
            let line = text.line_of(core.end);
            let last = if line + 1 < text.line_count() {
                text.line_range(line + 1).start
            } else {
                len
            };
            // On a line longer than the window, leave its cut tokens in the margins.
            let lo = if first < start {
                (start + margin / 2).min(core.start)
            } else {
                first
            };
            let hi = if end < last {
                end.saturating_sub(margin / 2).max(core.end)
            } else {
                last
            };
            lo..hi
        }
    };
    let (mut context_ranges, unclosed, inside) = window_context(&judge, text, start, end, trusted.start);
    context_ranges.extend(opening_quote);
    if needs_string_tree && check_tail && end < len {
        let wait_for_close = state.fontify.builder.is_some() && !state.loading;
        string_tail(
            &syntax,
            text,
            trusted.end,
            end,
            wait_for_close,
            &mut context_ranges,
        )?;
    }
    let check = ChunkCheck {
        guessed,
        ..check(context, text, start..end, inside)
    };
    Some(Window {
        range: start..end,
        context: context_ranges,
        trusted,
        check,
        unclosed,
        guessed,
    })
}

/// Include the opening quote separately. Back up over a pending escape at the cut.
fn string_head(syntax: &Syntax<'_>, text: &Text, cut: Pos, begin: Pos) -> Option<(Range<Pos>, Pos)> {
    let (opener, quote, escaped) = syntax.fontify_state(cut, SPARSE_SPAN + 4)?.delimited_string()?;
    if opener != begin || text.rope().char(text.rope().byte_to_char(opener)) != quote {
        return None;
    }
    let head = opener
        .saturating_sub(HEAD_REACH)
        .max(text.line_range(text.line_of(opener)).start);
    let from = boundary(&Judge::Table(syntax), text, head, opener).unwrap_or(opener);
    Some((
        from..opener + quote.len_utf8(),
        text.floor_char_boundary(cut.saturating_sub(usize::from(escaped))),
    ))
}

/// Text after the closing quote can determine the string's role, as with a JSON property's colon.
/// Wait for a distant quote only if a checkpoint scan can still find it.
fn string_tail(
    syntax: &Syntax<'_>,
    text: &Text,
    trusted_end: Pos,
    end: Pos,
    wait_for_close: bool,
    context: &mut Vec<Range<Pos>>,
) -> Option<()> {
    let Some(state) = syntax.fontify_state(end, VIEWPORT_EXTRA) else {
        return Some(());
    };
    let Some((_, quote, escaped)) = state
        .delimited_string()
        .filter(|(start, _, _)| *start < trusted_end)
    else {
        return Some(());
    };
    let Some(close) = syntax.construct_end(&state, end, SPARSE_SPAN + 4) else {
        return (!wait_for_close).then_some(());
    };
    let rope = text.rope();
    let last = rope.byte_to_char(close) - 1;
    if rope.char(last) == quote {
        if escaped {
            context.push(end..rope.char_to_byte(rope.byte_to_char(end) + 1));
        }
        context.push(rope.char_to_byte(last).max(end)..text.floor_char_boundary(close + CONTEXT_LINE));
    }
    Some(())
}

fn judged(state: &SyntaxState, pos: Pos) -> bool {
    pos <= FONTIFY_SCAN + SLACK
        || (state.def().fontify.uses_checkpoints() && state.fontification().covers(pos, FONTIFY_SCAN + SLACK))
}

/// A loading file gets checkpoints only after its last part arrives.
fn reached_soon(state: &SyntaxState, pos: Pos) -> bool {
    let fontify = &state.def().fontify;
    let reach = state.fontification().reach().unwrap_or(0);
    !state.loading && fontify.uses_checkpoints() && pos <= reach.saturating_add(GUESS_BEYOND)
}

/// Prefers a line start in the leading margin. Without the opening brackets, parsing the tail
/// of a long preceding line can spend the entire chunk budget on error recovery.
fn guessed_start(text: &Text, nominal: Pos, core_start: Pos, slack: usize) -> Pos {
    let line = text.line_of(nominal);
    let start = text.line_range(line).start;
    if nominal - start <= slack {
        return start;
    }
    if line < text.line_of(core_start) {
        return text.line_range(line + 1).start;
    }
    blank_or_punctuation(text, nominal.saturating_sub(slack), nominal)
        .unwrap_or_else(|| text.floor_char_boundary(nominal))
}

/// Return context outside the window, the number of missing closers and
/// whether the trusted start lies inside a string or comment.
fn window_context(
    judge: &Judge<'_, '_>,
    text: &Text,
    start: Pos,
    end: Pos,
    trusted_start: Pos,
) -> (Vec<Range<Pos>>, usize, bool) {
    let mut ranges = Vec::new();
    let mut unclosed = 0;
    let inside = match judge {
        Judge::Tree { root, change, .. } => {
            let inside = judge.place(trusted_start).is_some_and(|p| p.inside);
            let Some(old) = change.to_old(start) else {
                return (ranges, 0, inside);
            };
            // Walking up with `Node::parent` would descend from the root again at each step.
            let path = enclosing(*root, old);
            let mut taken = 0;
            for pair in path.windows(2).rev() {
                let (parent, n) = (pair[0], pair[1]);
                if taken >= MAX_CONTEXT || n.start_byte() >= old || n.end_byte() <= old {
                    continue;
                }
                let Some(open) = n.child(0).filter(|c| matches!(c.kind(), "{" | "(" | "[")) else {
                    continue;
                };
                taken += 1;
                let bracket = change.to_new(open.start_byte());
                let head_start = Some(change.to_new(parent.start_byte()))
                    .filter(|&p| bracket - p <= HEAD_REACH)
                    .unwrap_or_else(|| bracket_line(text, bracket).start);
                ranges.push(head_start..(bracket + 1).min(start));
                let close = change.end_to_new(n.end_byte().saturating_sub(1));
                if close >= end {
                    let line = bracket_line(text, close);
                    ranges.push(line.start.max(end)..line.end);
                }
            }
            inside
        }
        Judge::Table(syntax) => {
            // Boundary candidates share a scan. The chosen cut can be SLACK bytes beyond the
            // first candidate, which itself was within FONTIFY_SCAN + SLACK of a checkpoint.
            let Some(state) = syntax.fontify_state(start, FONTIFY_SCAN + 2 * SLACK) else {
                return (ranges, 0, false);
            };
            for bracket in state.open_parens().take(MAX_CONTEXT) {
                ranges.push(bracket_line(text, bracket).start..(bracket + 1).min(start));
                unclosed += 1;
            }
            syntax.fontify_from(&state, start, trusted_start).in_construct()
        }
    };
    ranges.retain(|r| !r.is_empty());
    ranges.sort_by_key(|r| r.start);
    (ranges, unclosed, inside)
}

/// Taking an entire bracket line as context could pull in a whole minified file.
fn bracket_line(text: &Text, at: Pos) -> Range<Pos> {
    let line = text.line_range(text.line_of(at));
    if line.len() <= CONTEXT_LINE {
        line
    } else {
        // All bracket delimiters here are single-byte ASCII.
        at..(at + 1).min(text.len())
    }
}

fn enclosing(root: Node<'_>, pos: Pos) -> Vec<Node<'_>> {
    let mut path = vec![root];
    let mut cursor = root.walk();
    while cursor.goto_first_child_for_byte(pos).is_some() && cursor.node().start_byte() <= pos {
        path.push(cursor.node());
    }
    path
}

/// Limit the scan of a large paste to the part inside the window.
fn check(context: Option<(&Parsed, &Composed)>, text: &Text, window: Range<Pos>, inside: bool) -> ChunkCheck {
    let Some((parsed, change)) = context else {
        return ChunkCheck {
            inside,
            ..ChunkCheck::default()
        };
    };
    let mut edited = Vec::new();
    let mut delimiter_edited = false;
    for written in change.written_in(window.clone()) {
        let lines = text.line_range(text.line_of(written.start)).start
            ..text.line_range(text.line_of(written.end)).end;
        edited.push(lines);
        let inner = written.start.max(window.start)..written.end.min(window.end);
        delimiter_edited |= delimiter_in(text, inner);
    }
    for (old, removed) in change.removed_in(window) {
        let head = removed.start..(removed.start + REMOVED_SEARCH).min(removed.end);
        let tail = removed.end.saturating_sub(REMOVED_SEARCH).max(removed.start)..removed.end;
        delimiter_edited |=
            removed.len() > 2 * REMOVED_SEARCH || delimiter_in(old, head) || delimiter_in(old, tail);
    }
    ChunkCheck {
        context: Some((parsed.clone(), change.maps().to_vec())),
        inside,
        edited,
        delimiter_edited,
        guessed: false,
    }
}

/// Assume a deletion contains a delimiter if the two end scans leave a gap.
const REMOVED_SEARCH: usize = 4 * 1024;

fn delimiter_in(text: &Text, range: Range<Pos>) -> bool {
    let from = range.start.min(text.len());
    text.rope()
        .bytes_at(from)
        .take(range.end.saturating_sub(from))
        .any(|b| matches!(b, b'"' | b'\'' | b'/' | b'*' | b'#' | b'`' | b'<' | b'>' | b'\n'))
}

/// Returns the bytes reserved against the view's budget, or `None` if no job starts.
pub(crate) fn request(
    cx: &mut Cx<'_>,
    b: BufferId,
    kind: ChunkKind,
    core: Range<Pos>,
    max: usize,
) -> Option<usize> {
    let sv = cx.services().clone();
    let now = sv.clock.now();
    let edit = matches!(kind, ChunkKind::Edit(_));
    let ed = cx.editor();
    if edit && state(ed, b).is_some_and(|s| held_until(s, now).is_some()) {
        return None;
    }
    let buffer = ed.buffers.get(b)?;
    let (text, version) = (buffer.text().clone(), buffer.version());
    let all = Arc::clone(languages::languages(ed));
    let resolver = Arc::new(languages::service(ed, &sv).resolver(all));
    let schedule = ed.ext.get_or_default::<Schedule>();
    schedule.jobs += 1;
    let serial = schedule.jobs;
    let state = state_mut(ed, b)?;
    let margin = match kind {
        ChunkKind::Viewport(_) => VIEWPORT_MARGIN,
        ChunkKind::Edit(_) => EDIT_MARGIN,
    };
    if edit {
        let before = state.chunk_jobs.len();
        state.edit_hold = None;
        let mut superseded_edit = None;
        state.chunk_jobs.retain(|j| {
            let superseded = j.kind == kind && {
                let now = j.core_now();
                now.start < core.end && core.start < now.end
            };
            if superseded {
                j.cancel.cancel();
                superseded_edit = Some(j.predicted);
            }
            !superseded
        });
        let cancelled = before - state.chunk_jobs.len();
        fontify::stats_mut(cx.editor()).chunks_cancelled += cancelled as u64;
        let state = state_mut(cx.editor(), b)?;
        state.edit_superseded = match superseded_edit {
            Some(_) => state.edit_superseded.saturating_add(1),
            None => 0,
        };
        if let Some(predicted) = superseded_edit.filter(|_| state.edit_superseded >= HOLD_AFTER) {
            let hold = predicted.min(RENEWAL);
            state.edit_hold = Some(hold);
            let due = state.edited.map(|at| at + hold);
            if let Some(due) = due {
                sched::wake_at(cx, b, due);
            }
            return None;
        }
    }
    let state = state_mut(cx.editor(), b)?;
    let window = cut(state, &text, kind, &core, margin).filter(|w| w.range.len() <= max)?;
    let prepared = state.prepared().cloned()?;
    let def = Arc::clone(state.def());
    let bytes = window.range.len() + window.context.iter().map(|r| r.len()).sum::<usize>();
    // The worker may still add one bounded closing line per open bracket.
    let charge = if edit {
        window.range.len()
    } else {
        bytes + window.unclosed * CONTEXT_LINE
    };
    if charge > max {
        return None;
    }
    let predicted = state.predict.window(bytes, def.fontify.parse_ns_per_byte);
    let job = ChunkJob {
        language: def.id,
        grammar: prepared.grammar.clone(),
        text: text.clone(),
        version,
        window: window.range.clone(),
        context: window.context,
        trusted: window.trusted,
        check: window.check,
        injections: Some(ned_lang::parse::InjectionSetup {
            queries: Arc::clone(&prepared.queries),
            resolver,
        }),
        overrides: def.syntax.syntax.overrides,
        fontify: Arc::clone(&def.fontify),
        predicted: predicted.max(LEAST_PREDICTED),
        clock: ned_platform::thread_cpu_time,
    };
    let cancel = CancelToken::detached();
    state.chunk_jobs.push(InFlight {
        injection_epoch: state.injection_epoch,
        serial,
        kind,
        core,
        window: window.range.clone(),
        bytes,
        predicted,
        change: Composed::new(text, version),
        cancel: cancel.clone(),
        guessed: window.guessed,
    });
    let unclosed = window.unclosed;
    let used = window.range.len();
    let stats = fontify::stats_mut(cx.editor());
    stats.chunk_requests += 1;
    stats.chunk_window_bytes += used as u64;
    // A visible chunk must run ahead of background whole-file parses.
    let prio = Prio::Interactive;
    let syntax_def = Arc::clone(&def);
    cx.spawn(
        TaskScope::Detached,
        "syntax chunk",
        move |core| -> LocalBoxFuture<'static, ()> {
            Box::pin(async move {
                let run = sv.cpu.run(prio, cancel, move |tok| {
                    let job = with_closers(job, &syntax_def, unclosed);
                    let bytes = job.window.len() + job.context.iter().map(|r| r.len()).sum::<usize>();
                    (bytes, run_chunk(job, tok))
                });
                match AssertUnwindSafe(run).catch_unwind().await {
                    Ok(outcome) => {
                        let _ = core.update(|cx| {
                            let outcome = outcome.map(|(bytes, result)| {
                                fontify::stats_mut(cx.editor()).chunk_input_bytes += bytes as u64;
                                result
                            });
                            land(cx, b, serial, outcome);
                        });
                    }
                    Err(panic) => {
                        // Remove the failed job before reporting the panic or it will block later requests.
                        let _ = core.update(|cx| abandon(cx.editor(), b, serial));
                        std::panic::resume_unwind(panic);
                    }
                }
            })
        },
    );
    Some(charge)
}

/// Checkpoints supply openers only. Find their closers on the worker.
fn with_closers(mut job: ChunkJob, def: &ned_lang::LanguageDef, unclosed: usize) -> ChunkJob {
    if unclosed == 0 {
        return job;
    }
    let text = job.text.clone();
    let end = job.window.end;
    let cache = ned_lang::syntax::PpssCache::new();
    let syntax = Syntax::new(&text, &def.syntax.syntax, &NO_OVERRIDES, &cache);
    let bounded = syntax.narrowed(end..text.floor_char_boundary(end + CLOSER_SCAN));
    let mut from = end;
    for _ in 0..unclosed {
        let Ok(Some(after)) = bounded.scan_lists(from, 1, 1, false) else {
            break;
        };
        let line = bracket_line(&text, text.floor_char_boundary(after.saturating_sub(1)));
        job.context.push(line.start.max(end)..line.end);
        from = after;
    }
    job.context.retain(|r| !r.is_empty());
    job.context.sort_by_key(|r| r.start);
    job
}

pub(crate) fn land(
    cx: &mut Cx<'_>,
    b: BufferId,
    serial: u64,
    outcome: Result<Result<ChunkOutput, ParseError>, Cancelled>,
) {
    let ed = cx.editor();
    sched::sync(ed, b);
    let held = sched::held(ed).chunks;
    let Some(state) = state(ed, b) else {
        return;
    };
    let Some(i) = state.chunk_jobs.iter().position(|j| j.serial == serial) else {
        return;
    };
    if held {
        sched::queue_chunk(cx.editor(), b, serial, outcome);
        return;
    }
    let visible = if state.chunks.len() >= MAX_CHUNKS && state.whole().is_none() {
        shown(ed, b)
    } else {
        Vec::new()
    };
    let Some(state) = state_mut(cx.editor(), b) else {
        return;
    };
    let job = state.chunk_jobs.remove(i);
    if matches!(job.kind, ChunkKind::Edit(_)) {
        state.edit_superseded = 0;
    }
    let mut verdict = Verdict::Cancelled;
    let mut pending = Vec::new();
    let prior = state.def().fontify.parse_ns_per_byte;
    if let Ok(result) = outcome {
        verdict = match result {
            Ok(out) if out.rejected.is_none() => {
                // A chunk's time is the parse-time prediction's best measure until a whole-file parse.
                state.predict.record(ParseMode::Full, out.took, job.bytes, 0);
                let newer = state.version().is_some_and(|v| v >= out.parsed.tree.version());
                if newer {
                    ned_base::defer_drop(out.parsed);
                    Verdict::Cancelled
                } else {
                    pending = out.pending.clone();
                    adopt(state, job, out, &visible);
                    Verdict::Landed
                }
            }
            Ok(out) => {
                ned_base::defer_drop(out.parsed);
                fail(state, &job);
                Verdict::Rejected
            }
            // A window past tree-sitter's 32-bit offsets stays with the syntax table until the text changes.
            Err(ParseError::TooLarge { .. }) => {
                fail(state, &job);
                Verdict::Rejected
            }
            Err(ParseError::Stopped) => {
                // The parser stops at twice its prediction. Use that lower bound for the next estimate.
                let predicted = state.predict.window(job.bytes, prior);
                state.predict.record(ParseMode::Full, predicted * 2, job.bytes, 0);
                fail(state, &job);
                Verdict::Stopped
            }
            Err(_) => Verdict::Cancelled,
        };
    }
    let stats = fontify::stats_mut(cx.editor());
    match verdict {
        Verdict::Landed => stats.chunks_landed += 1,
        Verdict::Rejected => stats.chunks_rejected += 1,
        Verdict::Stopped => stats.chunks_stopped += 1,
        Verdict::Cancelled => {}
    }
    sched::prepare_injected(cx, b, &pending);
    let ed = cx.editor();
    sched::mark(ed, b);
    sched::landings(ed).notify_waiters();
}

fn abandon(ed: &mut Editor, b: BufferId, serial: u64) {
    if let Some(state) = state_mut(ed, b)
        && let Some(i) = state.chunk_jobs.iter().position(|j| j.serial == serial)
    {
        let job = state.chunk_jobs.remove(i);
        fail(state, &job);
    }
}

fn fail(state: &mut SyntaxState, job: &InFlight) {
    if job.change.is_identity() {
        state.chunk_failures.push(Failure {
            kind: job.kind,
            core: job.core.clone(),
        });
    }
}

enum Verdict {
    Landed,
    Rejected,
    Stopped,
    Cancelled,
}

fn adopt(state: &mut SyntaxState, job: InFlight, out: ChunkOutput, visible: &[Shown]) {
    let mut trusted = out.trusted.clone();
    if let ChunkKind::Edit(_) = job.kind {
        // Within the window's inner part, past the margin where the parse may differ from the whole file's.
        let inner = (job.window.start + EDIT_MARGIN).min(trusted.start)
            ..(job.window.end.saturating_sub(EDIT_MARGIN)).max(trusted.end);
        let wide = grown(&out.parsed, &state.def().fontify, trusted.clone());
        trusted = wide.start.max(inner.start)..wide.end.min(inner.end);
    }
    let mut tree = ChunkTree {
        parsed: out.parsed,
        change: job.change,
        covered_from: trusted.start.min(job.core.start),
        trusted,
        kind: job.kind,
        overrides: Arc::new(out.overrides),
        painted: Cell::new(0),
        pending: (!out.pending.is_empty()).then_some(job.injection_epoch),
        guessed: job.guessed,
    };
    // More of the file may have arrived while this chunk was parsing.
    if state.loading && !tree.change.is_identity() && tree.change.only_appends() {
        let (text, version) = (state.synced_text().clone(), state.synced());
        let Some(moved) = tree.extended(&text, version) else {
            state.repaint();
            return;
        };
        tree = moved;
    }
    // The trees it covers whole would never paint again: newer trees win where they are trusted.
    let fresh = tree.trusted_now();
    state.retained.retain(|run| !contains(&fresh, &run.range));
    let replaced: Vec<usize> = state
        .chunks
        .iter()
        .enumerate()
        .filter(|(_, c)| c.version() <= tree.version() && contains(&fresh, &c.trusted_now()))
        .map(|(i, _)| i)
        .collect();
    for i in replaced.into_iter().rev() {
        ned_base::defer_drop(state.chunks.remove(i).parsed);
    }
    state.chunks.push(tree);
    while state.chunks.len() > MAX_CHUNKS {
        let oldest = (0..state.chunks.len() - 1)
            .min_by_key(|&i| state.chunks[i].painted.get())
            .unwrap_or(0);
        retain_visible(state, oldest, visible);
        ned_base::defer_drop(state.chunks.remove(oldest).parsed);
    }
    state.repaint();
}

/// Retains the visible colours of an evicted tree so that a stationary view needs no new parse.
/// A viewport can contain more disjoint runs than the tree cache holds.
fn retain_visible(state: &mut SyntaxState, oldest: usize, visible: &[Shown]) {
    let evicted = &state.chunks[oldest];
    if !evicted.change.is_identity() {
        return;
    }
    let mut painter = super::paint::Painter::default();
    for v in visible.iter().filter(|v| evicted.covers(&v.range)) {
        if state.retained.iter().any(|run| contains(&run.range, &v.range)) {
            continue;
        }
        let mut spans = Vec::new();
        painter.paint(
            state,
            state.synced_text(),
            std::slice::from_ref(&v.range),
            &mut spans,
        );
        state.retained.push(Retained {
            range: v.range.clone(),
            spans,
            guessed_at: evicted.guessed.then_some(evicted.trusted.start),
            pending: evicted.pending,
        });
    }
}

fn grown(parsed: &Parsed, fontify: &ned_lang::def::Fontify, trusted: Range<Pos>) -> Range<Pos> {
    let root = parsed.tree.root();
    let mut grown = trusted.clone();
    let mut cursor = root.walk();
    if !cursor.goto_first_child() {
        return grown;
    }
    let mut stack = 0;
    loop {
        let node = cursor.node();
        let r = node.byte_range();
        let meets = r.start <= trusted.end && trusted.start <= r.end;
        if meets && fontify.is_construct(node.kind()) {
            if trusted.contains(&r.start) || trusted.contains(&r.end.saturating_sub(1)) {
                grown.start = grown.start.min(r.start);
                grown.end = grown.end.max(r.end);
            }
        } else if meets && cursor.goto_first_child() {
            stack += 1;
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if stack == 0 || !cursor.goto_parent() {
                return grown;
            }
            stack -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use ned_base::ModeId;

    use super::*;
    use crate::syntax::state::fixtures::{parse, parsed_state};

    #[test]
    fn chunk_boundaries_follow_deep_expressions_and_gaps() {
        let source = format!("package p\nconst d = {}\"z\"\n", "\"a\" +\n".repeat(20_000));
        let (def, _, parsed) = parse("go", &source);
        let root = parsed.tree.root();
        let first = source.find('"').unwrap();
        let last = source.find("\"z\"").unwrap();
        let positions = [first, first + 1, first + 3, first + 4, last + 1, source.len()];
        let places = tree_places(root, &positions, &def.fontify);
        assert!(places[0].depth > 20_000);
        for (&pos, place) in positions.iter().zip(&places) {
            assert_eq!(place.depth, enclosing(root, pos).len(), "at {pos}");
        }
        assert_eq!(
            places.iter().map(|p| p.inside).collect::<Vec<_>>(),
            [false, true, false, false, true, false]
        );
    }

    #[test]
    fn one_viewport_request_keeps_the_other_runs_injections_due() {
        let t = crate::server::tests::TestCore::new();
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            t.update(|cx| {
                let ed = cx.editor();
                let src = "fn a() {}\n".repeat(VIEWPORT_BUDGET / 5);
                let b = ed.create_buffer(
                    crate::buffer::BufferSpec::scratch("x").with_text(Text::from(src.as_str())),
                );
                let (def, prepared, _) = parse("rust", "fn a() {}\n");
                let buf = ed.buffers.get(b).expect("buffer");
                let mut s = SyntaxState::new(def, ModeId(0), buf.text(), buf.version());
                s.set_prepared(prepared);
                s.loading = true;
                s.injection_epoch = 1;
                let second = src.len() - 8..src.len() - 4;
                for range in [1..5, second.clone()] {
                    s.retained.push(Retained {
                        range,
                        spans: Vec::new(),
                        guessed_at: None,
                        pending: Some(0),
                    });
                }
                ed.buffers.get_mut(b).expect("buffer").ext.insert(s);
                let view = ViewId::default();
                assert!(request(cx, b, ChunkKind::Viewport(view), 1..5, VIEWPORT_BUDGET).is_some());
                assert!(request(cx, b, ChunkKind::Viewport(view), second.clone(), 0).is_none());
                let shown = Shown {
                    view,
                    range: second,
                    head: 1,
                };
                let now = cx.services().clock.now();
                assert!(matches!(
                    viewport_wanted(state(cx.editor(), b).expect("syntax"), &shown, now),
                    Wanted::Now(_)
                ));
            });
        });
    }

    fn nested(count: usize) -> String {
        let mut out =
            String::from("// The header.\nnamespace outer {\nclass Holder : public Base {\npublic:\n");
        for i in 0..count {
            out.push_str(&format!(
                "    int get_{i}() const {{ return value_{i}; }} // {i}\n"
            ));
        }
        out.push_str("};\n} // namespace outer\n");
        out
    }

    #[test]
    fn a_window_never_starts_inside_a_long_comment() {
        let mut source = nested(200);
        source.push_str("/* A long comment.\n");
        for i in 0..1_000 {
            source.push_str(&format!(
                "   line {i} of prose, with \"quotes\" and an apostrophe's\n"
            ));
        }
        source.push_str("*/\nint after = 1;\n");
        let state = parsed_state("cpp", &source);
        let text = Text::from(source.as_str());
        let inside = source.find("line 600 of prose").expect("a line");
        let view = text.line_range(text.line_of(inside));
        let comment = source.find("/* A long").expect("the comment");
        let end = source.find("*/\nint after").expect("its end") + 2;
        let all_inside = cut(
            &state,
            &text,
            ChunkKind::Viewport(ViewId::default()),
            &view,
            VIEWPORT_MARGIN,
        );
        assert!(
            all_inside.is_none(),
            "the syntactic pass paints a view inside the comment"
        );
        let across = view.start..end + 20;
        let window = cut(
            &state,
            &text,
            ChunkKind::Viewport(ViewId::default()),
            &across,
            VIEWPORT_MARGIN,
        )
        .expect("a window");
        assert_eq!(
            window.range.start, end,
            "from the comment's end, not inside it at {comment}"
        );
        assert_eq!(window.trusted.start, end);
    }

    #[test]
    fn a_long_line_of_text_that_is_not_ascii_is_cut_between_characters_with_a_bounded_context() {
        // The views start over 200 KB into one line. Only the enclosing brackets fit as context.
        let pad = "x".repeat(200_000);
        let items = "\"日本語のテキスト\", ".repeat(20_000);
        let source = format!("[{{\"pad\": \"{pad}\"}}, {{\"list\": [{items}\"end\"]}}]");
        let (def, prepared, _) = parse("json", &source);
        let text = Text::from(source.as_str());
        let mut state = SyntaxState::new(def, ModeId(0), &text, ned_base::Version(1));
        state.set_prepared(prepared);
        let syntax = Syntax::fontifying(&text, &state.def().syntax.syntax, &NO_OVERRIDES, None);
        let built = syntax
            .build_checkpoints(None, text.len(), None, &[], &CancelToken::never())
            .expect("built");
        let empty = ned_text::ChangeSet::empty(text.len());
        assert!(state.fontify.cache.merge(built, &syntax, &empty));
        for at in (300_000..340_000).step_by(997) {
            let core = text.floor_char_boundary(at)..text.floor_char_boundary(at + 3_200);
            let window = cut(
                &state,
                &text,
                ChunkKind::Viewport(ViewId::default()),
                &core,
                VIEWPORT_MARGIN,
            )
            .expect("a window from the checkpoints");
            for edge in [window.range.start, window.range.end] {
                assert_eq!(
                    text.floor_char_boundary(edge),
                    edge,
                    "{edge} lies between characters"
                );
            }
            assert!(
                window.range.len() <= core.len() + VIEWPORT_EXTRA,
                "{:?}",
                window.range
            );
            let context: usize = window.context.iter().map(Range::len).sum();
            assert!(
                context <= CONTEXT_LINE,
                "the array's bracket, not its line: {:?}",
                window.context
            );
        }
    }
}
