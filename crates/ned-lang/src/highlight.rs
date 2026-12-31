// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Highlight the viewport from the last parse while edits are pending.
//! Map the viewport back to tree positions, then map captures forward through the edits.
//! Keep recordings in tree positions so typing can reuse them until the parse or queries change.

use std::borrow::Borrow;
use std::cmp::Ordering;
use std::ops::Range;
use std::sync::{Arc, Weak};

use ned_base::budget::{self, SpanId};
use ned_base::{CancelToken, Pos, Version};
use ned_text::{Text, TxMap};
use streaming_iterator::StreamingIterator;
use tree_sitter::{Parser, QueryCursor};

use crate::def::ErrorFaces;
use crate::inject::Injections;
use crate::parse::{Moves, Parsed, Side, SyntaxTree, parse, parser_for};
use crate::query::predicates::Ancestry;
use crate::query::{Face, LangQuery, MATCH_LIMIT, Paint, QueryKind, QuerySet, TextBytes};

/// Bound scratch memory even for a single minified line.
const WINDOW: usize = 64 * 1024;

/// Precompute small layers on the parse worker. Query large ones only in the viewport.
const PRECOMPUTED_LAYER_BYTES: usize = 16 * 1024;

const COVERING_LAYER_BYTES: usize = 4 * 1024;

/// A margin lets small scrolls and deletions reuse the recording.
const RECORD_SHARE: usize = 4;

const RECORD_MARGIN: usize = 1024;

const RECORDINGS: usize = 8;

/// A byte range limits which nodes match but tree-sitter still visits the root's direct
/// children. Tens of thousands of extras, such as trailing comments, can cost a frame.
const WIDE_ROOT: u32 = 16 * 1024;

impl Parsed {
    pub(crate) fn prepare_highlights(
        &mut self,
        queries: &Arc<QuerySet>,
        views: Vec<Range<Pos>>,
        cancel: &CancelToken,
    ) {
        if views.is_empty() || self.tree.root().child_count() < WIDE_ROOT {
            return;
        }
        let mut painter = Highlighter::new();
        for range in views.into_iter().flat_map(windows).take(RECORDINGS) {
            if cancel.is_cancelled() {
                return;
            }
            let key = Key::of(self, queries);
            if painter.recordings.find(&key, &range).is_none() {
                let recording = painter.record(self, queries, key, &range);
                painter.recordings.keep(recording);
            }
        }
        self.recordings = Some(painter.recordings.list.into());
    }
}

/// Offsets from the layer's start survive edits outside it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LayerSpan {
    start: u32,
    end: u32,
    slot: Slot,
}

pub(crate) fn layer_spans(
    cursor: &mut QueryCursor,
    tree: &SyntaxTree,
    query: &LangQuery,
    span: Range<usize>,
    scratch: &mut String,
) -> Option<Arc<[LayerSpan]>> {
    if span.len() > PRECOMPUTED_LAYER_BYTES {
        return None;
    }
    let offset = |p: usize| u32::try_from(p.max(span.start).min(span.end) - span.start).unwrap_or(u32::MAX);
    let mut spans = Vec::new();
    for_each_capture(cursor, tree, query, span.clone(), scratch, |r, slot| {
        spans.push(LayerSpan {
            start: offset(r.start),
            end: offset(r.end),
            slot,
        });
    });
    Some(spans.into())
}

/// Captures arrive unordered. The canvas supplies depth and order.
fn for_each_capture(
    cursor: &mut QueryCursor,
    tree: &SyntaxTree,
    query: &LangQuery,
    range: Range<usize>,
    scratch: &mut String,
    mut f: impl FnMut(Range<usize>, Slot),
) {
    let text = tree.text();
    let root = tree.root();
    let mut ancestry = Ancestry::new(root);
    cursor.set_match_limit(MATCH_LIMIT);
    cursor.set_byte_range(range);
    let mut matches = cursor.matches(query.query(), root, TextBytes::new(text));
    while let Some(m) = matches.next() {
        if !query.satisfies_in(m, &mut ancestry, text, scratch) {
            continue;
        }
        let priority = query.priority(m.pattern_index);
        let pattern = u16::try_from(m.pattern_index).unwrap_or(u16::MAX);
        for capture in m.captures() {
            let Some(paint) = query.paint(capture.index) else {
                continue;
            };
            let r = capture.node.byte_range();
            let slot = Slot {
                face: face_of(paint),
                priority,
                len: u32::try_from(r.len()).unwrap_or(u32::MAX),
                nodes: u16::try_from(capture.node.descendant_count()).unwrap_or(u16::MAX),
                pattern,
                ..Slot::default()
            };
            f(r, slot);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HighlightSpan {
    pub range: Range<Pos>,
    pub face: Face,
}

#[derive(Default)]
pub struct Highlighter {
    cursor: QueryCursor,
    slots: Vec<Slot>,
    scratch: String,
    open: Vec<Range<usize>>,
    recordings: Recordings,
    snippet_parser: Option<(u64, Parser)>,
}

#[derive(Clone, Copy, Debug, Default)]
struct Slot {
    face: Option<Face>,
    /// The tree's injection depth: 0 for the host, `u8::MAX` for an ERROR node painted over everything.
    depth: u8,
    priority: u8,
    /// The length of the painting node; 0 while nothing painted the byte.
    len: u32,
    /// At equal depth, priority and length, later layers win (JSON inside Rust's `json!`).
    order: u16,
    /// The painting node's descendants, saturated: of nested nodes of one extent, the inner has fewer.
    nodes: u16,
    pattern: u16,
}

impl Highlighter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears `out` and emits sorted, disjoint runs, omitting unpainted bytes.
    /// Pass pending transactions oldest first. A grammar mismatch skips the host
    /// because node ids are grammar-specific.
    pub fn highlight_viewport<B: Borrow<TxMap>>(
        &mut self,
        parsed: &Parsed,
        queries: &QuerySet,
        pending: &[B],
        range: Range<Pos>,
        out: &mut Vec<HighlightSpan>,
    ) {
        let _span = budget::span(SpanId::Highlight);
        out.clear();
        for view in windows(range) {
            let edits = Edits::new(pending, &view);
            let mut slots = self.take_slots(view.len());
            let mut sink = Sink::Paint {
                slots: &mut slots,
                edits: &edits,
                view: &view,
            };
            self.captures(parsed, queries, edits.tree_range.clone(), &mut sink);
            self.slots = slots;
            self.emit(view.start, out);
        }
    }

    /// Offsets are relative to `range.start` so the snippet can be wrapped in a declaration.
    pub fn highlight_snippet(
        &mut self,
        queries: &QuerySet,
        source: &str,
        range: Range<usize>,
    ) -> Vec<HighlightSpan> {
        let Some(parsed) = self.parse_snippet(queries, source) else {
            return Vec::new();
        };
        let range = range.start.min(source.len())..range.end.min(source.len());
        let mut out = Vec::new();
        self.highlight_viewport(&parsed, queries, &[] as &[TxMap], range.clone(), &mut out);
        for span in &mut out {
            span.range = span.range.start - range.start..span.range.end - range.start;
        }
        out
    }

    fn parse_snippet(&mut self, queries: &QuerySet, source: &str) -> Option<Parsed> {
        let grammar = queries.grammar();
        let parser = match &mut self.snippet_parser {
            Some((serial, parser)) if *serial == grammar.serial() => parser,
            slot => &mut slot.insert((grammar.serial(), parser_for(grammar).ok()?)).1,
        };
        let text = Text::from(source);
        let Ok(tree) = parse(parser, &text, None, &CancelToken::never(), None) else {
            // A parse that failed leaves the parser mid-way: the next snippet takes a new one.
            self.snippet_parser = None;
            return None;
        };
        Some(Parsed {
            tree: SyntaxTree::new(tree, queries.language(), Version(0), text, grammar),
            injections: Injections::default(),
            recordings: None,
        })
    }

    /// Store captures in tree coordinates so typing can reuse them without rerunning queries.
    pub fn highlight_recorded<B: Borrow<TxMap>>(
        &mut self,
        parsed: &Parsed,
        queries: &Arc<QuerySet>,
        pending: &[B],
        range: Range<Pos>,
        out: &mut Vec<HighlightSpan>,
    ) {
        let _span = budget::span(SpanId::Highlight);
        out.clear();
        for view in windows(range) {
            let edits = Edits::new(pending, &view);
            let tree_range = edits.tree_range.clone();
            let mut slots = self.take_slots(view.len());
            let key = Key::of(parsed, queries);
            let prepared = parsed
                .recordings
                .as_ref()
                .and_then(|list| list.iter().find(|r| r.covers(&key, &tree_range)));
            match prepared.or_else(|| self.recordings.find(&key, &tree_range)) {
                Some(recording) => recording.replay(&tree_range, &edits, &view, &mut slots),
                None => {
                    let recording = self.record(parsed, queries, key, &tree_range);
                    recording.replay(&tree_range, &edits, &view, &mut slots);
                    self.recordings.keep(recording);
                }
            }
            self.slots = slots;
            self.emit(view.start, out);
        }
    }

    fn take_slots(&mut self, len: usize) -> Vec<Slot> {
        let mut slots = std::mem::take(&mut self.slots);
        slots.clear();
        slots.resize(len, Slot::default());
        slots
    }

    fn record(
        &mut self,
        parsed: &Parsed,
        queries: &QuerySet,
        key: Key,
        tree_range: &Range<usize>,
    ) -> Recording {
        let margin = (tree_range.len() / RECORD_SHARE).min(RECORD_MARGIN);
        let range = tree_range.start.saturating_sub(margin)
            ..(tree_range.end + margin)
                .min(parsed.tree.text().len())
                .max(tree_range.end);
        let mut recording = self.recordings.blank(key, range);
        recording.over = queries.error_faces() == ErrorFaces::Override;
        let range = recording.range.clone();
        recording.stable = self.captures(parsed, queries, range, &mut Sink::<TxMap>::Record(&mut recording));
        recording
    }

    /// Returns false if a query could still load and add captures.
    fn captures<B: Borrow<TxMap>>(
        &mut self,
        parsed: &Parsed,
        queries: &QuerySet,
        tree_range: Range<usize>,
        sink: &mut Sink<'_, B>,
    ) -> bool {
        let host = Canvas::default();
        let same_grammar = queries.grammar().serial() == parsed.tree.grammar_serial();
        let mut stable = settled(queries);
        if let Some(query) = queries.get(QueryKind::Highlights).filter(|_| same_grammar) {
            self.uncovered(parsed, tree_range.clone());
            let open = std::mem::take(&mut self.open);
            for part in &open {
                self.paint(&parsed.tree, query, part.clone(), &host, sink);
            }
            self.open = open;
        }
        for (i, layer) in parsed.injections.overlapping(tree_range.clone()).enumerate() {
            let span = layer.span();
            // The nodes of a layer of several ranges span the gaps between them, which are not its text.
            let (ranges, moved) = layer.parsed_ranges();
            let canvas = Canvas {
                clip: if ranges.len() > 1 { ranges } else { &[] },
                clip_shift: moved,
                depth: layer.depth(),
                order: u16::try_from(i + 1).unwrap_or(u16::MAX),
            };
            match (layer.highlights(), layer.queries().get(QueryKind::Highlights)) {
                (Some(spans), _) => paint_layer(sink, spans, span.start, &tree_range, &canvas),
                (None, Some(query)) => {
                    let within = tree_range.start.max(span.start)..tree_range.end.min(span.end);
                    self.paint(layer.tree(), query, within, &canvas, sink);
                }
                (None, None) => stable &= settled(layer.queries()),
            }
        }
        let errors = queries.error_faces();
        if same_grammar && errors != ErrorFaces::Off && parsed.tree.root().has_error() {
            paint_errors(&parsed.tree, tree_range, sink, errors);
        }
        stable
    }

    /// Deeper layers of the same language win every byte, so skip the redundant host query.
    /// Skipping small layers would split the host query into too many runs.
    fn uncovered(&mut self, parsed: &Parsed, tree_range: Range<usize>) {
        self.open.clear();
        let language = parsed.tree.language();
        let mut at = tree_range.start;
        for layer in parsed.injections.overlapping(tree_range.clone()) {
            let span = layer.span();
            let covers = layer.depth() == 1
                && layer.tree_language() == language
                && layer.ranges().len() == 1
                && span.len() >= COVERING_LAYER_BYTES;
            if !covers {
                continue;
            }
            if span.start > at {
                self.open.push(at..span.start);
            }
            at = at.max(span.end);
        }
        if at < tree_range.end {
            self.open.push(at..tree_range.end);
        }
    }

    fn paint<B: Borrow<TxMap>>(
        &mut self,
        tree: &SyntaxTree,
        query: &LangQuery,
        tree_range: Range<usize>,
        canvas: &Canvas<'_>,
        sink: &mut Sink<'_, B>,
    ) {
        let Self { cursor, scratch, .. } = self;
        for_each_capture(cursor, tree, query, tree_range, scratch, |r, slot| {
            canvas.paint(sink, r, slot);
        });
    }

    fn emit(&self, start: Pos, out: &mut Vec<HighlightSpan>) {
        let mut i = 0;
        while i < self.slots.len() {
            let face = self.slots[i].face;
            let run = self.slots[i..].iter().take_while(|s| s.face == face).count();
            if let Some(face) = face {
                let range = start + i..start + i + run;
                match out.last_mut() {
                    Some(last) if last.face == face && last.range.end == range.start => {
                        last.range.end = range.end
                    }
                    _ => out.push(HighlightSpan { range, face }),
                }
            }
            i += run;
        }
    }
}

fn windows(range: Range<Pos>) -> impl Iterator<Item = Range<Pos>> {
    (range.start..range.end)
        .step_by(WINDOW)
        .map(move |start| start..range.end.min(start + WINDOW))
}

fn settled(queries: &QuerySet) -> bool {
    queries.get(QueryKind::Highlights).is_some() || queries.is_complete()
}

fn paint_errors<B: Borrow<TxMap>>(
    tree: &SyntaxTree,
    tree_range: Range<usize>,
    sink: &mut Sink<'_, B>,
    errors: ErrorFaces,
) {
    let over = errors == ErrorFaces::Override;
    let mut cursor = tree.root().walk();
    loop {
        let node = cursor.node();
        let r = node.byte_range();
        let meets = r.start < tree_range.end && tree_range.start < r.end;
        if meets && node.is_error() {
            let slot = Slot {
                face: Some(Face::WARNING),
                depth: if over { u8::MAX } else { 0 },
                priority: u8::MAX,
                len: u32::try_from(r.len()).unwrap_or(u32::MAX),
                ..Slot::default()
            };
            sink.error(r, slot, over);
        }
        // An ERROR painted over everything covers the ones inside it. Fill checks each in turn.
        let descend = meets && node.has_error() && !(over && node.is_error());
        if descend && cursor.goto_first_child_for_byte(tree_range.start).is_some() {
            continue;
        }
        loop {
            if cursor.goto_next_sibling() && cursor.node().start_byte() < tree_range.end {
                break;
            }
            if !cursor.goto_parent() {
                return;
            }
        }
    }
}

fn paint_layer<B: Borrow<TxMap>>(
    sink: &mut Sink<'_, B>,
    spans: &[LayerSpan],
    base: usize,
    tree_range: &Range<usize>,
    canvas: &Canvas<'_>,
) {
    for span in spans {
        let r = base + span.start as usize..base + span.end as usize;
        if r.end > tree_range.start && r.start < tree_range.end {
            canvas.paint(sink, r, span.slot);
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Canvas<'a> {
    /// Sorted, disjoint ranges before applying `clip_shift`. Empty allows painting everywhere.
    clip: &'a [Range<usize>],
    clip_shift: isize,
    depth: u8,
    order: u16,
}

impl Canvas<'_> {
    fn paint<B: Borrow<TxMap>>(&self, sink: &mut Sink<'_, B>, node: Range<usize>, slot: Slot) {
        let slot = Slot {
            depth: self.depth,
            order: self.order,
            ..slot
        };
        if self.clip.is_empty() {
            sink.put(node, slot);
            return;
        }
        let at = |p: usize| p.saturating_add_signed(self.clip_shift);
        let first = self.clip.partition_point(|c| at(c.end) <= node.start);
        for c in self.clip[first..].iter().take_while(|c| at(c.start) < node.end) {
            let piece = node.start.max(at(c.start))..node.end.min(at(c.end));
            sink.put(piece, slot);
        }
    }
}

enum Sink<'a, B> {
    Paint {
        slots: &'a mut [Slot],
        edits: &'a Edits<'a, B>,
        view: &'a Range<Pos>,
    },
    Record(&'a mut Recording),
}

impl<B: Borrow<TxMap>> Sink<'_, B> {
    fn put(&mut self, node: Range<usize>, slot: Slot) {
        match self {
            Sink::Paint { slots, edits, view } => fill(slots, edits.cut(node, view), slot),
            Sink::Record(recording) => recording.strokes.push(Stroke { range: node, slot }),
        }
    }

    fn error(&mut self, node: Range<usize>, slot: Slot, over: bool) {
        match self {
            Sink::Paint { slots, edits, view } => paint_error(slots, edits.cut(node, view), slot, over),
            Sink::Record(recording) => recording.errors.push(Stroke { range: node, slot }),
        }
    }
}

fn paint_error(slots: &mut [Slot], within: Range<usize>, slot: Slot, over: bool) {
    if over || slots[within.clone()].iter().all(|s| s.face.is_none()) {
        fill(slots, within, slot);
    }
}

#[derive(Clone, Debug)]
struct Stroke {
    range: Range<usize>,
    slot: Slot,
}

/// The weak reference prevents another query set from reusing this address.
#[derive(Debug)]
struct Key {
    tree: u64,
    injections: u64,
    queries: Weak<QuerySet>,
}

impl Key {
    fn of(parsed: &Parsed, queries: &Arc<QuerySet>) -> Self {
        Self {
            tree: parsed.tree.serial(),
            injections: parsed.injections.serial(),
            queries: Arc::downgrade(queries),
        }
    }

    fn same(&self, other: &Key) -> bool {
        self.tree == other.tree
            && self.injections == other.injections
            && Weak::ptr_eq(&self.queries, &other.queries)
    }
}

#[derive(Debug)]
pub(crate) struct Recording {
    key: Key,
    range: Range<usize>,
    strokes: Vec<Stroke>,
    /// The ERROR nodes, painted after the captures.
    errors: Vec<Stroke>,
    over: bool,
    /// If a query can still add captures, discard this recording after the frame.
    stable: bool,
}

impl Recording {
    fn covers(&self, key: &Key, range: &Range<Pos>) -> bool {
        self.key.same(key) && self.range.start <= range.start && range.end <= self.range.end
    }

    fn replay<B: Borrow<TxMap>>(
        &self,
        tree_range: &Range<usize>,
        edits: &Edits<'_, B>,
        view: &Range<Pos>,
        slots: &mut [Slot],
    ) {
        let meets = |s: &&Stroke| s.range.start < tree_range.end && tree_range.start < s.range.end;
        for stroke in self.strokes.iter().filter(meets) {
            fill(slots, edits.cut(stroke.range.clone(), view), stroke.slot);
        }
        for stroke in self.errors.iter().filter(meets) {
            paint_error(
                slots,
                edits.cut(stroke.range.clone(), view),
                stroke.slot,
                self.over,
            );
        }
    }
}

/// Least recently replayed first.
#[derive(Default)]
struct Recordings {
    list: Vec<Recording>,
}

impl Recordings {
    fn find(&mut self, key: &Key, tree_range: &Range<usize>) -> Option<&Recording> {
        let i = self.list.iter().position(|r| r.covers(key, tree_range))?;
        let found = self.list.remove(i);
        self.list.push(found);
        self.list.last()
    }

    /// Overlapping views can share a recording. Cap its growth as they scroll apart.
    fn blank(&mut self, key: Key, range: Range<usize>) -> Recording {
        let overlapping = self
            .list
            .iter()
            .position(|r| r.key.same(&key) && r.range.start < range.end && range.start < r.range.end);
        let mut range = range;
        if let Some(old) = overlapping.map(|i| &self.list[i].range) {
            let union = old.start.min(range.start)..old.end.max(range.end);
            if union.len() <= 2 * range.len() {
                range = union;
            }
        }
        let reused = overlapping
            .or_else(|| (self.list.len() >= RECORDINGS).then_some(0))
            .map(|i| self.list.remove(i));
        let (mut strokes, mut errors) = reused.map_or_else(Default::default, |r| (r.strokes, r.errors));
        strokes.clear();
        errors.clear();
        Recording {
            key,
            range,
            strokes,
            errors,
            over: false,
            stable: false,
        }
    }

    fn keep(&mut self, recording: Recording) {
        if recording.stable {
            self.list.push(recording);
        }
    }
}

/// The face a capture paints: none for `@none`, which hides the faces around it.
fn face_of(paint: Paint) -> Option<Face> {
    match paint {
        Paint::Face(face) => Some(face),
        Paint::Clear => None,
    }
}

fn fill(slots: &mut [Slot], within: Range<usize>, slot: Slot) {
    if slot.len == 0 {
        return;
    }
    for old in &mut slots[within] {
        if wins(&slot, old) {
            *old = slot;
        }
    }
}

/// Later patterns can specialize earlier ones. Explicit precedence avoids sorting captures.
fn wins(new: &Slot, old: &Slot) -> bool {
    if old.len == 0 {
        return true;
    }
    let order = (new.depth, new.priority)
        .cmp(&(old.depth, old.priority))
        .then_with(|| old.len.cmp(&new.len))
        .then_with(|| new.order.cmp(&old.order))
        .then_with(|| old.nodes.cmp(&new.nodes))
        .then_with(|| new.pattern.cmp(&old.pattern));
    order != Ordering::Less
}

/// Compose only the visible range. Map positions outside it one transaction at a time.
struct Edits<'a, B> {
    maps: &'a [B],
    tree_range: Range<usize>,
    moves: Option<(Moves, Moves)>,
}

impl<'a, B: Borrow<TxMap>> Edits<'a, B> {
    fn new(maps: &'a [B], view: &Range<Pos>) -> Self {
        let back = |p: Pos| maps.iter().rev().fold(p, |p, m| m.borrow().backward(p));
        let tree_range = back(view.start)..back(view.end);
        let moves = (!maps.is_empty()).then(|| {
            let within = tree_range.start..=tree_range.end;
            (
                Moves::through(maps, Side::Start, Some(within.clone())),
                Moves::through(maps, Side::End, Some(within)),
            )
        });
        Self {
            maps,
            tree_range,
            moves,
        }
    }

    /// Insertions at either edge of a token must not inherit its face.
    fn cut(&self, node: Range<usize>, view: &Range<Pos>) -> Range<usize> {
        let (start, end) = match &self.moves {
            None => (node.start, node.end),
            Some((starts, ends)) => (
                starts
                    .get(node.start)
                    .unwrap_or_else(|| self.fold(Side::Start, node.start)),
                ends.get(node.end)
                    .unwrap_or_else(|| self.fold(Side::End, node.end)),
            ),
        };
        let clamp = |p: Pos| p.clamp(view.start, view.end) - view.start;
        clamp(start)..clamp(end).max(clamp(start))
    }

    fn fold(&self, side: Side, p: Pos) -> Pos {
        self.maps.iter().fold(p, |p, m| side.through(m.borrow(), p))
    }
}
