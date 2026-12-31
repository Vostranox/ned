// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Highlight visible text using the newest trusted chunk, then retained faces, the whole-file
//! tree and finally the syntax table. Correct edited lines in the same frame, leaving newly
//! opened constructs to the tree until they close.

use std::ops::Range;

use ned_base::Pos;
use ned_lang::def::Fontify;
use ned_lang::parse::{construct_around, construct_at};
use ned_lang::syntax::{Overrides, Region, RegionKind, ScanState, Syntax};
use ned_lang::{Face, HighlightSpan, Highlighter, Parsed};
use ned_text::Text;

use super::chunks::CLUSTER_GAP;
use super::composed::Composed;
use super::fontify::FONTIFY_SCAN;
use super::state::{NO_OVERRIDES, SyntaxState};

/// The byte budget for correcting edited lines in one paint call.
pub const CORRECTION_BUDGET: usize = 8 * 1024;

/// Sorted ranges whose gaps fit in one highlight query. Truncated and folded rows can hide
/// megabytes between two small pieces of the same tree.
pub(super) fn nearby(ranges: &[Range<Pos>]) -> impl Iterator<Item = &[Range<Pos>]> {
    ranges.chunk_by(|a, b| b.start.saturating_sub(a.end) <= CLUSTER_GAP)
}

/// A construct's opener includes its encoding prefix (`u8`, `L`, `u8R`) and up to this many bytes
/// after it. An edit must touch the opener for the construct to lose its faces.
const OPENER: usize = 2;

/// The longest encoding prefix a literal's opening quote has before it (`u8R`).
const MAX_PREFIX: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Chunk(usize),
    /// Visible faces saved when a chunk left the tree cache.
    Retained(usize),
    Whole,
    Table,
}

pub(crate) fn carve(state: &SyntaxState, parts: &[Range<Pos>]) -> Vec<(Range<Pos>, Source)> {
    let mut rest: Vec<Range<Pos>> = parts.iter().filter(|p| !p.is_empty()).cloned().collect();
    let mut out = Vec::new();
    let mut order: Vec<usize> = (0..state.chunks.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse((state.chunks[i].version(), i)));
    let trees = order
        .into_iter()
        .map(|i| (Source::Chunk(i), state.chunks[i].trusted_now()));
    let saved = state
        .retained
        .iter()
        .enumerate()
        .map(|(i, run)| (Source::Retained(i), run.range.clone()));
    for (source, trusted) in trees.chain(saved) {
        if rest.is_empty() {
            break;
        }
        let mut left = Vec::with_capacity(rest.len());
        for r in rest {
            let inner = r.start.max(trusted.start)..r.end.min(trusted.end);
            if inner.is_empty() {
                left.push(r);
                continue;
            }
            out.push((inner.clone(), source));
            if r.start < inner.start {
                left.push(r.start..inner.start);
            }
            if inner.end < r.end {
                left.push(inner.end..r.end);
            }
        }
        rest = left;
    }
    let last = if state.whole().is_some() {
        Source::Whole
    } else {
        Source::Table
    };
    out.extend(rest.into_iter().map(|r| (r, last)));
    out.sort_by_key(|(r, _)| r.start);
    out
}

struct TreeRef<'a> {
    parsed: &'a Parsed,
    change: &'a Composed,
    overrides: &'a Overrides,
}

struct Scope<'a> {
    state: &'a SyntaxState,
    text: &'a Text,
    tree: &'a TreeRef<'a>,
    piece: &'a Range<Pos>,
    bounds: &'a Range<Pos>,
}

#[derive(Default)]
pub(crate) struct Painter {
    highlighter: Highlighter,
    recording: bool,
    spans: Vec<HighlightSpan>,
    regions: Vec<Region>,
    faces: Vec<Option<Face>>,
    written: Vec<Range<Pos>>,
}

impl Painter {
    /// Replay recorded captures across frames while the tree stays the same.
    pub(crate) fn recording() -> Self {
        Self {
            recording: true,
            ..Self::default()
        }
    }

    /// `text` must match the synced state. Supply visible ranges in order.
    /// Keep the output sorted and disjoint for the merge with server highlights.
    pub(crate) fn paint(
        &mut self,
        state: &SyntaxState,
        text: &Text,
        parts: &[Range<Pos>],
        out: &mut Vec<HighlightSpan>,
    ) {
        out.clear();
        // One-off queries must leave the chunk eviction order alone.
        let paint = self.recording.then(|| {
            let paint = state.display_paints.get() + 1;
            state.display_paints.set(paint);
            paint
        });
        let pieces = carve(state, parts);
        let fontify = &state.def().fontify;
        let mut budget = CORRECTION_BUDGET;
        let mut sources: Vec<Source> = pieces.iter().map(|(_, s)| *s).collect();
        sources.sort_by_key(|s| match s {
            Source::Chunk(i) => *i,
            Source::Retained(i) => state.chunks.len() + i,
            Source::Whole => usize::MAX - 1,
            Source::Table => usize::MAX,
        });
        sources.dedup();
        for source in sources {
            let mine: Vec<Range<Pos>> = pieces
                .iter()
                .filter(|(_, s)| *s == source)
                .map(|(r, _)| r.clone())
                .collect();
            let tree = match source {
                Source::Chunk(i) => {
                    let chunk = &state.chunks[i];
                    if let Some(paint) = paint {
                        chunk.painted.set(paint);
                    }
                    TreeRef {
                        parsed: &chunk.parsed,
                        change: &chunk.change,
                        overrides: chunk.overrides(),
                    }
                }
                Source::Retained(i) => {
                    Self::clip(&state.retained[i].spans, &mine, out);
                    continue;
                }
                Source::Whole => match state.whole() {
                    Some(whole) => TreeRef {
                        parsed: &whole.parsed,
                        change: &whole.change,
                        overrides: state.tree_overrides(),
                    },
                    None => continue,
                },
                Source::Table => {
                    if fontify.syntactic {
                        for piece in &mine {
                            self.table(state, text, piece.clone(), out);
                        }
                    }
                    continue;
                }
            };
            let start = out.len();
            for run in nearby(&mine) {
                self.tree(state, &tree, run, out);
            }
            if fontify.syntactic && !tree.change.is_identity() {
                let mut spans = out.split_off(start);
                for piece in &mine {
                    let bounds = text.floor_char_boundary(piece.start.saturating_sub(FONTIFY_SCAN))
                        ..text.floor_char_boundary(piece.end.saturating_add(FONTIFY_SCAN));
                    let scope = Scope {
                        state,
                        text,
                        tree: &tree,
                        piece,
                        bounds: &bounds,
                    };
                    self.correct(&scope, &mut budget, &mut spans);
                }
                out.extend(spans);
            }
        }
        out.sort_by_key(|s| s.range.start);
    }

    fn tree(
        &mut self,
        state: &SyntaxState,
        tree: &TreeRef<'_>,
        pieces: &[Range<Pos>],
        out: &mut Vec<HighlightSpan>,
    ) {
        let (Some(queries), Some(first), Some(last)) = (state.queries(), pieces.first(), pieces.last())
        else {
            return;
        };
        let hull = first.start..last.end;
        let pending = tree.change.maps();
        if self.recording {
            self.highlighter
                .highlight_recorded(tree.parsed, queries, pending, hull, &mut self.spans);
        } else {
            self.highlighter
                .highlight_viewport(tree.parsed, queries, pending, hull, &mut self.spans);
        }
        Self::clip(&self.spans, pieces, out);
    }

    fn clip(spans: &[HighlightSpan], pieces: &[Range<Pos>], out: &mut Vec<HighlightSpan>) {
        let mut at = 0;
        for span in spans {
            while pieces.get(at).is_some_and(|p| p.end <= span.range.start) {
                at += 1;
            }
            for piece in pieces[at..].iter().take_while(|p| p.start < span.range.end) {
                let inner = span.range.start.max(piece.start)..span.range.end.min(piece.end);
                if !inner.is_empty() {
                    out.push(HighlightSpan {
                        range: inner,
                        face: span.face,
                    });
                }
            }
        }
    }

    fn table(&mut self, state: &SyntaxState, text: &Text, piece: Range<Pos>, out: &mut Vec<HighlightSpan>) {
        let def = state.def();
        let syntax = Syntax::fontifying(
            text,
            &def.syntax.syntax,
            &NO_OVERRIDES,
            Some(state.fontification()),
        );
        let Some(start) = syntax.fontify_state(piece.start, FONTIFY_SCAN) else {
            return;
        };
        self.regions.clear();
        syntax.syntactic_regions(piece.clone(), &start, &def.fontify, &mut self.regions);
        // A later checkpoint can confirm that a long comment or raw string closes beyond the view.
        let cache = state.fontification();
        for region in self.regions.iter_mut().filter(|r| !r.closed) {
            region.closed = cache.construct_ends_after(region.range.start, piece.end);
        }
        let from = out.len();
        for region in self.regions.iter().filter(|r| r.closed) {
            let Some(face) = face_of(&def.fontify, region.kind) else {
                continue;
            };
            let range = region.range.start.max(piece.start)..region.range.end.min(piece.end);
            if range.is_empty() {
                continue;
            }
            let span = HighlightSpan { range, face };
            if region.kind == RegionKind::Escape {
                push_escape(out, from, span);
            } else {
                out.push(span);
            }
        }
    }

    fn correct(&mut self, scope: &Scope<'_>, budget: &mut usize, spans: &mut Vec<HighlightSpan>) {
        let (text, piece) = (scope.text, scope.piece);
        let mut runs: Vec<Range<Pos>> = Vec::new();
        for written in scope.tree.change.written_in(piece.clone()) {
            let run = text.line_range(text.line_of(written.start)).start..next_line(text, written.end);
            match runs.last_mut() {
                Some(last) if run.start <= last.end => last.end = last.end.max(run.end),
                _ => runs.push(run),
            }
        }
        for run in runs {
            if *budget == 0 {
                return;
            }
            self.correct_run(scope, budget, run, spans);
        }
    }

    fn correct_run(
        &mut self,
        scope: &Scope<'_>,
        budget: &mut usize,
        run: Range<Pos>,
        spans: &mut Vec<HighlightSpan>,
    ) {
        let Scope {
            state,
            text,
            tree,
            piece,
            bounds,
        } = *scope;
        let def = state.def();
        let fontify = &def.fontify;
        let root = tree.parsed.tree.root();
        let change = tree.change;
        let syntax =
            Syntax::fontifying(text, &def.syntax.syntax, tree.overrides, None).through(change.maps());
        let Some((from, start)) = scan_start(scope, &syntax, run.start) else {
            return;
        };
        let tree_inside = |p: Pos| {
            change
                .to_old(p)
                .is_some_and(|old| construct_around(root, old, fontify).is_some())
        };
        self.regions.clear();
        let limit = text
            .floor_char_boundary(from.saturating_add(*budget))
            .min(bounds.end);
        let mut end = run.end.min(limit).max(from);
        let mut state_at = syntax.syntactic_regions(from..end, &start, fontify, &mut self.regions);
        // Later lines may have the wrong comment or string face until the scan agrees with the tree.
        while end < limit && state_at.in_construct() != tree_inside(end) {
            let next = next_line(text, end).min(limit);
            if next <= end {
                break;
            }
            state_at = syntax.syntactic_regions(end..next, &state_at, fontify, &mut self.regions);
            end = next;
        }
        *budget -= end - from;
        // If the tree also shows an open construct at the end, assume it continues past the scan.
        let continues = state_at.in_construct() && tree_inside(end);
        let window = from.max(piece.start)..end.min(piece.end);
        if window.is_empty() {
            return;
        }
        self.load(spans, &window);
        self.unpaint_removed(root, change, fontify, &window);
        let mut written = std::mem::take(&mut self.written);
        written.clear();
        written.extend(
            change
                .written_in(window.clone())
                .into_iter()
                .filter(|w| !w.is_empty()),
        );
        let regions = std::mem::take(&mut self.regions);
        for region in regions.iter().filter(|r| r.kind != RegionKind::Escape) {
            // All parts of a raw string share the node that starts at the first part.
            let node = change
                .to_old(region.whole.start)
                .and_then(|old| construct_at(root, old, fontify));
            let open_to_end = !region.closed && continues && region.range.end >= end;
            match node {
                Some(node) if region.closed || open_to_end => {
                    self.grow(region, &regions, &written, fontify, &window);
                    if region.closed && region.range.end == region.whole.end {
                        let mapped = change.end_to_new(node.end_byte());
                        self.unpaint(region.whole.end..mapped, &window);
                    }
                }
                None if region.closed => self.paint_new(region, &regions, fontify, &window),
                _ => {}
            }
        }
        self.regions = regions;
        self.written = written;
        self.store(spans, &window);
    }

    fn load(&mut self, spans: &[HighlightSpan], window: &Range<Pos>) {
        self.faces.clear();
        self.faces.resize(window.len(), None);
        let first = spans.partition_point(|s| s.range.end <= window.start);
        for span in spans[first..].iter().take_while(|s| s.range.start < window.end) {
            let inner = span.range.start.max(window.start)..span.range.end.min(window.end);
            self.faces[inner.start - window.start..inner.end - window.start].fill(Some(span.face));
        }
    }

    fn store(&self, spans: &mut Vec<HighlightSpan>, window: &Range<Pos>) {
        let first = spans.partition_point(|s| s.range.end <= window.start);
        let last = first + spans[first..].partition_point(|s| s.range.start < window.end);
        let mut runs: Vec<HighlightSpan> = Vec::with_capacity(last - first + 8);
        if let Some(head) = spans
            .get(first)
            .filter(|s| first < last && s.range.start < window.start)
        {
            runs.push(HighlightSpan {
                range: head.range.start..window.start,
                face: head.face,
            });
        }
        let mut i = 0;
        while i < self.faces.len() {
            let face = self.faces[i];
            let run = self.faces[i..].iter().take_while(|f| **f == face).count();
            if let Some(face) = face {
                runs.push(HighlightSpan {
                    range: window.start + i..window.start + i + run,
                    face,
                });
            }
            i += run;
        }
        if let Some(tail) = last.checked_sub(1).filter(|&l| l >= first).map(|l| &spans[l])
            && tail.range.end > window.end
        {
            runs.push(HighlightSpan {
                range: window.end..tail.range.end,
                face: tail.face,
            });
        }
        spans.splice(first..last, runs);
    }

    /// Mapped faces can outlive a construct shortened by a newline or quote.
    fn unpaint(&mut self, range: Range<Pos>, window: &Range<Pos>) {
        let inner = range.start.max(window.start)..range.end.min(window.end);
        if !inner.is_empty() {
            self.faces[inner.start - window.start..inner.end - window.start].fill(None);
        }
    }

    fn unpaint_removed(
        &mut self,
        root: tree_sitter::Node<'_>,
        change: &Composed,
        fontify: &Fontify,
        window: &Range<Pos>,
    ) {
        let lo = change.backward(window.start);
        let hi = change.backward(window.end);
        let mut cursor = root.walk();
        let mut removed: Vec<Range<Pos>> = Vec::new();
        // Skip straight to the window to avoid walking every declaration in a flat file.
        loop {
            let node = cursor.node();
            let r = node.byte_range();
            let meets = r.start <= hi && lo <= r.end;
            if meets && fontify.is_construct(node.kind()) {
                let opener = r.start..(r.start + prefix_len(change.source(), r.start) + OPENER).min(r.end);
                let start = change.to_new(r.start);
                let found = self.regions.iter().any(|g| g.range.start == start);
                if !found && change.touched(opener) {
                    removed.push(start..change.end_to_new(r.end));
                }
            } else if meets && cursor.goto_first_child_for_byte(lo).is_some() {
                continue;
            }
            loop {
                if cursor.goto_next_sibling() && cursor.node().start_byte() <= hi {
                    break;
                }
                if !cursor.goto_parent() {
                    for r in removed {
                        self.unpaint(r, window);
                    }
                    return;
                }
            }
        }
    }

    /// Inherit the preceding face to preserve injected highlighting, such as a shader comment
    /// inside a raw string.
    fn grow(
        &mut self,
        region: &Region,
        regions: &[Region],
        written: &[Range<Pos>],
        fontify: &Fontify,
        window: &Range<Pos>,
    ) {
        let at = |p: Pos| (window.start..window.end).contains(&p).then(|| p - window.start);
        let face = at(region.whole.start)
            .and_then(|i| self.faces[i])
            .or_else(|| face_of(fontify, region.kind));
        let Some(face) = face else {
            return;
        };
        let slots = |range: &Range<Pos>| {
            let inner = range.start.max(window.start)..range.end.min(window.end);
            inner.start.saturating_sub(window.start).min(window.len())
                ..inner.end.saturating_sub(window.start).min(window.len())
        };
        let continued = |before: Option<Face>| {
            before
                .filter(|painted| fontify.faces.continues(*painted))
                .unwrap_or(face)
        };
        let own = slots(&region.range);
        for w in written {
            let typed = slots(&(w.start.max(region.range.start)..w.end.min(region.range.end)));
            if typed.is_empty() {
                continue;
            }
            let before = (typed.start > own.start)
                .then(|| self.faces[typed.start - 1])
                .flatten();
            self.faces[typed].fill(Some(continued(before)));
        }
        let mut before = None;
        for slot in &mut self.faces[own] {
            match *slot {
                Some(painted) => before = Some(painted),
                None => *slot = Some(continued(before)),
            }
        }
        let Some(escape) = fontify.faces.escape else {
            return;
        };
        for r in regions.iter().filter(|r| {
            r.kind == RegionKind::Escape
                && region.range.start <= r.range.start
                && r.range.end <= region.range.end
                && written
                    .iter()
                    .any(|w| w.start < r.range.end && r.range.start < w.end)
        }) {
            self.faces[slots(&r.range)].fill(Some(escape));
        }
    }

    fn paint_new(&mut self, region: &Region, regions: &[Region], fontify: &Fontify, window: &Range<Pos>) {
        let mut fill = |range: &Range<Pos>, face: Option<Face>| {
            let inner = range.start.max(window.start)..range.end.min(window.end);
            if inner.start < inner.end {
                self.faces[inner.start - window.start..inner.end - window.start].fill(face);
            }
        };
        let Some(face) = face_of(fontify, region.kind) else {
            return;
        };
        fill(&region.range, Some(face));
        for escape in regions.iter().filter(|r| {
            r.kind == RegionKind::Escape
                && region.range.start <= r.range.start
                && r.range.end <= region.range.end
        }) {
            fill(&escape.range, fontify.faces.escape.or(Some(face)));
        }
    }
}

/// The old tree gives the state only at the start of inserted text. If that lies outside
/// the scan bounds, use a nearby checkpoint or leave the mapped faces alone.
fn scan_start(scope: &Scope<'_>, syntax: &Syntax<'_>, run_start: Pos) -> Option<(Pos, ScanState)> {
    let Scope {
        state,
        text,
        tree,
        bounds,
        ..
    } = *scope;
    let def = state.def();
    let change = tree.change;
    let first = text.floor_char_boundary(run_start.max(bounds.start));
    let old = change.backward(first);
    let from = if change.to_old(first).is_some() {
        first
    } else {
        change.end_to_new(old)
    };
    if from >= bounds.start {
        let start = construct_around(tree.parsed.tree.root(), old, &def.fontify)
            .and_then(|node| syntax.opened(change.to_new(node.start_byte())))
            .unwrap_or_default();
        return Some((from, start));
    }
    let table = Syntax::fontifying(
        text,
        &def.syntax.syntax,
        &NO_OVERRIDES,
        Some(state.fontification()),
    );
    table
        .fontify_state(first, FONTIFY_SCAN)
        .map(|start| (first, start))
}

fn next_line(text: &Text, p: Pos) -> Pos {
    let line = text.line_of(p);
    if line + 1 < text.line_count() {
        text.line_range(line + 1).start
    } else {
        text.len()
    }
}

fn face_of(fontify: &Fontify, kind: RegionKind) -> Option<Face> {
    let faces = &fontify.faces;
    match kind {
        RegionKind::Comment => faces.comment,
        RegionKind::DocComment => faces.doc.or(faces.comment),
        RegionKind::String => faces.string,
        RegionKind::Char => faces.char.or(faces.string),
        RegionKind::Escape => faces.escape,
    }
}

/// Pushes `escape`, splitting the last span pushed since `from` around it when they overlap. That span
/// is the string or the tail left by the previous escape, so each escape costs O(1).
fn push_escape(out: &mut Vec<HighlightSpan>, from: usize, escape: HighlightSpan) {
    let meets = |s: &HighlightSpan| s.range.start < escape.range.end && escape.range.start < s.range.end;
    let Some(string) = out.last().filter(|s| out.len() > from && meets(s)).cloned() else {
        out.push(escape);
        return;
    };
    out.pop();
    if string.range.start < escape.range.start {
        out.push(HighlightSpan {
            range: string.range.start..escape.range.start,
            face: string.face,
        });
    }
    let tail = (escape.range.end < string.range.end).then_some(HighlightSpan {
        range: escape.range.end..string.range.end,
        face: string.face,
    });
    out.push(escape);
    out.extend(tail);
}

fn prefix_len(text: &Text, pos: Pos) -> usize {
    text.rope()
        .bytes_at(pos.min(text.len()))
        .take(MAX_PREFIX + 1)
        .take_while(u8::is_ascii_alphanumeric)
        .count()
        .min(MAX_PREFIX)
}
