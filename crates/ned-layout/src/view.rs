// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Per-view layout state. [`ViewLayout::params`] includes the gutter so parameters
//! round-trip unchanged. [`ViewLayout::text_cols`] excludes it.

use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, DecorId, NamespaceId, Pos, Version, ViewId};
use ned_display::DisplayRow;
use ned_text::{
    CursorRel, CursorRows, DecorFilter, DecorKind, DecorLayer, DecorStore, Decoration, EolStyle,
    FoldPlaceholder, Placement, Side, StyledText, Text, VRow,
};
use rustc_hash::FxHasher;
use smallvec::SmallVec;

use crate::align::Fillers;
use crate::build::PaintMemo;
use crate::build::gutter::{self, LineNumbers, NumberMode};
use crate::cache::{LONG_LINE, LayoutStore, LineAt, LineCache, Want};
use crate::conv::u32_of;
use crate::elements::{Concealed, InlineText, LineDecor, SizedText};
use crate::params::{LayoutParams, WrapMode};

pub type DecorVisit<'f> = dyn FnMut(Range<Pos>, Option<DecorId>, &Decoration) + 'f;

/// `Sync` lets layout workers query the same source through a borrowed `Doc`.
pub trait DecorSource: fmt::Debug + Sync {
    /// Must change whenever the answers change for unchanged text, including filter changes.
    fn epoch(&self) -> u64;

    /// Visit overlaps in drawing order, including empty decorations inside `range`.
    /// The last line extends one byte past EOF to include anchors there.
    fn each(&self, range: Range<Pos>, f: &mut dyn FnMut(Range<Pos>, &Decoration));

    /// Virtual text hits need the decoration ID when available.
    fn each_with_id(&self, range: Range<Pos>, f: &mut DecorVisit<'_>) {
        self.each(range, &mut |range, decoration| f(range, None, decoration));
    }

    fn is_empty(&self) -> bool {
        false
    }
}

#[derive(Clone, Debug)]
pub struct StoreDecor<'a> {
    store: &'a DecorStore,
    filter: DecorFilter,
    filter_key: u64,
}

impl<'a> StoreDecor<'a> {
    pub fn doc(store: &'a DecorStore, view: Option<ViewId>) -> Self {
        Self::layer(store, view, DecorLayer::Doc)
    }

    pub fn paint(store: &'a DecorStore, view: Option<ViewId>) -> Self {
        Self::layer(store, view, DecorLayer::Paint)
    }

    fn layer(store: &'a DecorStore, view: Option<ViewId>, layer: DecorLayer) -> Self {
        let filter = DecorFilter {
            view,
            layer,
            namespaces: None,
        };
        Self {
            store,
            filter_key: filter_key(&filter),
            filter,
        }
    }

    #[must_use]
    pub fn namespaces(mut self, namespaces: Vec<NamespaceId>) -> Self {
        self.filter.namespaces = Some(namespaces);
        self.filter_key = filter_key(&self.filter);
        self
    }
}

fn filter_key(filter: &DecorFilter) -> u64 {
    let mut h = FxHasher::default();
    filter.view.hash(&mut h);
    filter.namespaces.hash(&mut h);
    h.finish()
}

impl DecorSource for StoreDecor<'_> {
    fn epoch(&self) -> u64 {
        let epoch = if self.filter.layer == DecorLayer::Paint {
            self.store.paint_epoch()
        } else {
            self.store.doc_epoch()
        };
        // Multiplying by an odd constant is a bijection, so for one filter every epoch stays distinct.
        epoch.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ self.filter_key
    }

    fn each(&self, range: Range<Pos>, f: &mut dyn FnMut(Range<Pos>, &Decoration)) {
        for (range, _, decoration) in self.store.query(range, &self.filter) {
            f(range, decoration);
        }
    }

    fn each_with_id(&self, range: Range<Pos>, f: &mut DecorVisit<'_>) {
        for (range, _, id, decoration) in self.store.query(range, &self.filter).with_ids() {
            f(range, id, decoration);
        }
    }

    fn is_empty(&self) -> bool {
        self.store.is_empty()
    }
}

#[derive(Clone, Copy)]
pub struct Doc<'a> {
    buffer: BufferId,
    text: &'a Text,
    version: Version,
    decor: Option<&'a dyn DecorSource>,
    fillers: Option<&'a Fillers>,
    /// The lines and bytes of the text: the rope sums them over its root's children on each call.
    lines: u32,
    len: Pos,
}

impl fmt::Debug for Doc<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Doc")
            .field("buffer", &self.buffer)
            .field("version", &self.version)
            .field("decor", &self.decor)
            .field("fillers", &self.fillers)
            .finish_non_exhaustive()
    }
}

impl<'a> Doc<'a> {
    /// `version` can stay fixed across edits in a transaction. Cache by `Text::stamp`.
    pub fn new(buffer: BufferId, text: &'a Text, version: Version) -> Self {
        Self {
            buffer,
            text,
            version,
            decor: None,
            fillers: None,
            lines: u32_of(text.rope().len_lines()),
            len: text.len(),
        }
    }

    #[must_use]
    pub fn decorations(mut self, source: &'a dyn DecorSource) -> Self {
        self.decor = (!source.is_empty()).then_some(source);
        self
    }

    #[must_use]
    pub fn fillers(mut self, fillers: &'a Fillers) -> Self {
        self.fillers = (!fillers.is_empty()).then_some(fillers);
        self
    }

    pub fn buffer(&self) -> BufferId {
        self.buffer
    }

    pub fn text(&self) -> &'a Text {
        self.text
    }

    pub fn version(&self) -> Version {
        self.version
    }

    /// Includes the unnumbered empty line after a final LF. An empty buffer can show line 1.
    pub fn lines(&self) -> u32 {
        self.lines
    }

    pub fn len(&self) -> Pos {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(crate) fn decor(&self) -> Option<&'a dyn DecorSource> {
        self.decor
    }

    pub(crate) fn filler_rows(&self) -> Option<&'a Fillers> {
        self.fillers
    }

    pub(crate) fn plain(&self) -> bool {
        self.decor.is_none() && self.fillers.is_none()
    }

    pub(crate) fn fillers_stamp(&self) -> u64 {
        self.fillers.map_or(0, Fillers::stamp)
    }

    pub(crate) fn decor_epoch(&self) -> Option<u64> {
        self.decor.map(|d| d.epoch())
    }

    /// Extend the last line one byte past EOF to include empty decorations anchored there.
    pub(crate) fn break_end(&self, eol: Pos) -> Pos {
        if eol >= self.len {
            self.len + 1
        } else if self.text.rope().byte(eol) == b'\r' {
            eol + 2
        } else {
            eol + 1
        }
    }

    /// Long-line checkpoints ignore decorations that move breaks. Keep other decorations.
    pub(crate) fn decos_of_lines(&self, lines: Range<u32>) -> Vec<Option<LineDecos>> {
        let window = LineWindow::new(self, lines);
        let mut decos = vec![LineDecos::default(); window.bounds.len()];
        if let Some(source) = self.decor {
            source.each_with_id(window.range(), &mut |range, id, d| {
                for k in window.lines_of(&range) {
                    let (line, limit) = &window.bounds[k];
                    let decor = id.unwrap_or_default();
                    decos[k].add(range.clone(), decor, d, line.clone(), *limit, self.text);
                }
            });
        }
        decos
            .into_iter()
            .zip(&window.bounds)
            .map(|(mut decos, (line, _))| {
                if line.len() > LONG_LINE {
                    decos.layout = LineDecor::default();
                }
                decos.finish();
                (!decos.is_empty()).then_some(decos)
            })
            .collect()
    }
}

/// Batch adjacent lines so scrolling needs one store lookup per window.
pub(crate) struct LineWindow {
    /// Line bytes without the break, paired with the end of the break.
    pub(crate) bounds: Vec<(Range<Pos>, Pos)>,
}

impl LineWindow {
    /// Find the first line by index because it can span a whole minified file.
    pub(crate) fn new(doc: &Doc<'_>, lines: Range<u32>) -> Self {
        let count = (lines.end.max(lines.start + 1) - lines.start) as usize;
        let (text, len) = (doc.text(), doc.len());
        let mut bounds = Vec::with_capacity(count);
        let first = text.line_range(lines.start);
        let first_end = doc.break_end(first.end);
        bounds.push((first, first_end));
        if bounds.len() == count {
            return Self { bounds };
        }
        let mut start = first_end.min(len);
        let (mut at, mut before) = (start, 0);
        'chunks: for chunk in text.chunks(start..len) {
            for (k, _) in chunk.match_indices('\n') {
                let lf = at + k;
                // A CR before the LF belongs to the line break, as in `Text::line_range`.
                let cr = k.checked_sub(1).map_or(before, |i| chunk.as_bytes()[i]);
                let end = if lf > start && cr == b'\r' { lf - 1 } else { lf };
                bounds.push((start..end, lf + 1));
                start = lf + 1;
                if bounds.len() == count {
                    break 'chunks;
                }
            }
            at += chunk.len();
            before = chunk.as_bytes().last().copied().unwrap_or(before);
        }
        while bounds.len() < count {
            bounds.push((start.min(len)..len, len + 1));
            start = len;
        }
        Self { bounds }
    }

    pub(crate) fn range(&self) -> Range<Pos> {
        let start = self.bounds.first().map_or(0, |(r, _)| r.start);
        let end = self.bounds.last().map_or(start, |(_, end)| *end);
        start..end
    }

    /// An empty decoration belongs to the line holding its anchor.
    pub(crate) fn lines_of(&self, r: &Range<Pos>) -> Range<usize> {
        let at = |p: Pos| self.bounds.partition_point(|(_, end)| *end <= p);
        let first = at(r.start);
        let last = if r.is_empty() { first } else { at(r.end - 1) };
        first..(last + 1).min(self.bounds.len())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EolText {
    pub(crate) text: StyledText,
    pub(crate) style: EolStyle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VirtualBlock {
    pub(crate) rows: Arc<[VRow]>,
    pub(crate) wrap: bool,
    pub(crate) decor: DecorId,
    pub(crate) cursor: Option<Arc<CursorRows>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OverlayText {
    pub(crate) start: u32,
    pub(crate) end: u32,
    pub(crate) text: StyledText,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FoldDecor {
    pub(crate) first: u32,
    pub(crate) last: u32,
    pub(crate) placeholder: FoldPlaceholder,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LineDecos {
    pub(crate) layout: LineDecor,
    pub(crate) eol: SmallVec<[EolText; 1]>,
    pub(crate) above: SmallVec<[VirtualBlock; 1]>,
    pub(crate) below: SmallVec<[VirtualBlock; 1]>,
    pub(crate) overlays: SmallVec<[OverlayText; 1]>,
    pub(crate) folds: SmallVec<[FoldDecor; 1]>,
}

impl LineDecos {
    /// Anchors anywhere in the line break count as end of line.
    fn add(
        &mut self,
        range: Range<Pos>,
        decor: DecorId,
        d: &Decoration,
        line: Range<Pos>,
        limit: Pos,
        text: &Text,
    ) {
        let kind = &d.kind;
        let anchored = line.start <= range.start && range.start < limit;
        let rel = |p: Pos| u32_of(p.clamp(line.start, line.end) - line.start);
        let clipped = rel(range.start)..rel(range.end);
        match kind {
            DecorKind::Fold { placeholder, .. } if !range.is_empty() => {
                // A fold ending at a line start excludes that line.
                let first = text.line_of(range.start);
                let last = text.line_of(range.end - 1).max(first);
                self.folds.push(FoldDecor {
                    first,
                    last,
                    placeholder: placeholder.clone(),
                });
            }
            DecorKind::Inline { text, side, cursor } if anchored => {
                self.layout.inline.push(InlineText {
                    at: clipped.start,
                    side: *side,
                    cursor: *cursor,
                    text: text.clone(),
                });
            }
            DecorKind::Conceal { replacement } if !clipped.is_empty() => {
                self.layout.conceal.push(Concealed {
                    start: clipped.start,
                    end: clipped.end,
                    replacement: replacement.clone(),
                })
            }
            DecorKind::Sized {
                face,
                height_pct,
                prose,
            } if !clipped.is_empty() => self.layout.sized.push(SizedText {
                start: clipped.start,
                end: clipped.end,
                pct: *height_pct,
                face: *face,
                prose: *prose,
            }),
            DecorKind::Overlay { text } if anchored => self.overlays.push(OverlayText {
                start: clipped.start,
                end: clipped.end,
                text: text.clone(),
            }),
            DecorKind::Eol { text, style } if anchored => self.eol.push(EolText {
                text: text.clone(),
                style: *style,
            }),
            DecorKind::VirtualLines {
                placement,
                rows,
                wrap,
                ..
            } if anchored => {
                // Rows that take the cursor are a row each: a wrapped one is passed over.
                let cursor = d
                    .data
                    .clone()
                    .filter(|_| !*wrap)
                    .and_then(|data| data.downcast::<CursorRows>().ok());
                let block = VirtualBlock {
                    rows: rows.clone(),
                    wrap: *wrap,
                    decor,
                    cursor,
                };
                match placement {
                    Placement::Above => self.above.push(block),
                    Placement::Below => self.below.push(block),
                }
            }
            _ => {}
        }
    }

    fn finish(&mut self) {
        let inline = &mut self.layout.inline;
        inline.sort_by_key(|t| (t.at, t.side == Side::Before));
        for group in inline.chunk_by_mut(|a, b| a.at == b.at) {
            if group.len() > 1 && group.iter().any(|t| matches!(t.cursor, CursorRel::Inside(_))) {
                // Put the preedit where typing goes. It gets the cursor before any hint can claim it.
                group.sort_by_key(|t| match t.cursor {
                    CursorRel::AfterText => 0,
                    CursorRel::Inside(_) => 1,
                    CursorRel::BeforeText => 2,
                });
            }
        }
        self.layout.conceal.sort_by_key(|c| c.start);
        let mut end = 0;
        self.layout.conceal.retain(|c| {
            let keep = c.start >= end;
            if keep {
                end = c.end;
            }
            keep
        });
    }

    fn is_empty(&self) -> bool {
        self.layout.is_empty()
            && self.eol.is_empty()
            && self.above.is_empty()
            && self.below.is_empty()
            && self.overlays.is_empty()
            && self.folds.is_empty()
    }
}

/// The top row is relative to its block, including virtual rows above the text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Top {
    pub block: u32,
    pub row: u32,
    /// Pixels into that row (smooth scrolling).
    pub px: u16,
}

impl Top {
    pub const fn at(block: u32) -> Self {
        Self { block, row: 0, px: 0 }
    }
}

#[derive(Clone, Debug)]
pub struct ViewLayout {
    /// The parameters as given: `text_cols` counts the gutter and the text area together.
    params: LayoutParams,
    /// The parameters after fitting the gutter and applying horizontal scroll.
    laid_out: LayoutParams,
    rows: u32,
    numbers: LineNumbers,
    digits: u32,
    top: Top,
    scroll_generation: u64,
    hscroll: u32,
    automatic_hscroll: bool,
    truncated_split: Option<BufferId>,
    cache: LineCache,
    shown: Vec<Arc<DisplayRow>>,
    /// The first and last lines with text besides blanks, for the text with this stamp
    /// (`whitespace-empty`).
    edges: Option<(u64, Option<(u32, u32)>)>,
    paint_memo: PaintMemo,
}

impl Default for ViewLayout {
    fn default() -> Self {
        Self::new(LayoutParams::default())
    }
}

impl ViewLayout {
    pub fn new(params: LayoutParams) -> Self {
        Self {
            laid_out: LayoutParams {
                text_cols: params.text_cols.max(1),
                ..params.clone()
            },
            params,
            rows: 0,
            numbers: LineNumbers::default(),
            digits: 0,
            top: Top::default(),
            scroll_generation: 0,
            hscroll: 0,
            automatic_hscroll: false,
            truncated_split: None,
            cache: LineCache::default(),
            shown: Vec::new(),
            edges: None,
            paint_memo: PaintMemo::default(),
        }
    }

    pub fn params(&self) -> &LayoutParams {
        &self.params
    }

    pub fn text_cols(&self) -> u32 {
        self.laid_out.text_cols
    }

    pub(crate) fn layout_params(&self) -> &LayoutParams {
        &self.laid_out
    }

    pub fn top(&self) -> Top {
        self.top
    }

    /// Changes when a caller scrolls the view, even if redisplay later follows the cursor elsewhere.
    pub fn scroll_generation(&self) -> u64 {
        self.scroll_generation
    }

    pub fn hscroll(&self) -> u32 {
        self.hscroll
    }

    pub fn rows(&self) -> u32 {
        self.rows
    }

    pub fn numbers(&self) -> LineNumbers {
        self.numbers
    }

    pub fn gutter_cols(&self) -> u32 {
        match self.numbers.mode {
            NumberMode::Off => 0,
            NumberMode::Absolute | NumberMode::Relative | NumberMode::Blank => self.digits + 1,
        }
    }

    pub fn shown(&self) -> &[Arc<DisplayRow>] {
        &self.shown
    }

    pub fn set_params(&mut self, params: LayoutParams) {
        self.params = params;
        self.fit_text_area();
    }

    pub fn set_rows(&mut self, rows: u32) {
        self.rows = rows;
    }

    /// The digit count can grow immediately but shrinks only on the next gutter fit.
    pub fn set_numbers(&mut self, numbers: LineNumbers) {
        self.numbers = numbers;
        self.digits = self.digits.max(numbers.min_digits.max(1));
        self.fit_text_area();
    }

    /// Scrolls to `top` (clamped by the next query that walks from it).
    pub fn set_top(&mut self, top: Top) {
        if self.top != top {
            self.scroll_generation = self.scroll_generation.wrapping_add(1);
        }
        self.top = top;
    }

    /// Fits the top to the text or cursor without counting it as an explicit scroll.
    pub fn adjust_top(&mut self, top: Top) {
        self.top = top;
    }

    /// Scrolls sideways in cells. A positive offset truncates lines until the view returns to zero.
    pub fn set_hscroll(&mut self, cells: u32) {
        self.automatic_hscroll = false;
        let change_wrap = (self.hscroll == 0) != (cells == 0);
        self.hscroll = cells;
        if change_wrap {
            self.fit_text_area();
        }
    }

    pub(crate) fn follow_column(&mut self, cells: u32) {
        self.set_hscroll(cells);
        self.automatic_hscroll = cells > 0;
    }

    /// Widening the same split releases only the offset used to follow point there.
    /// An explicit scroll, including one restored from window history, still truncates.
    pub fn configure_split(&mut self, buffer: BufferId, truncated: bool, wrap: WrapMode) {
        if wrap != WrapMode::None && self.truncated_split == Some(buffer) && self.automatic_hscroll {
            self.set_hscroll(0);
        }
        self.truncated_split = truncated.then_some(buffer);
    }

    pub fn layouts(&self) -> LayoutStore {
        self.cache.store().clone()
    }

    pub fn share_layouts(&mut self, store: LayoutStore) {
        self.cache.share(store);
    }

    /// For truncated lines, use `line_holding` for positions outside the visible span.
    pub(crate) fn line_row(&mut self, doc: &Doc<'_>, line: u32, sub: u32) -> LineAt {
        let want = if self.laid_out.wrap == WrapMode::None {
            let from = self.hscroll;
            Want::Span(from, from.saturating_add(self.laid_out.text_cols))
        } else {
            Want::Row(sub)
        };
        self.cache.line_for(doc, &self.laid_out, line, want)
    }

    pub(crate) fn line_holding(&mut self, doc: &Doc<'_>, line: u32, pos: Pos) -> LineAt {
        self.cache.line_holding(doc, &self.laid_out, line, pos)
    }

    pub(crate) fn line_part(&mut self, doc: &Doc<'_>, line: u32, want: Want) -> LineAt {
        self.cache.line_for(doc, &self.laid_out, line, want)
    }

    pub(crate) fn remembered_shape(&mut self, doc: &Doc<'_>, line: u32) -> Option<crate::block::Shape> {
        self.cache.remembered_shape(doc, &self.laid_out, line)
    }

    pub(crate) fn remember_shape(&mut self, line: u32, shape: crate::block::Shape) {
        self.cache.remember_shape(line, shape);
    }

    pub(crate) fn remembered_fold(
        &mut self,
        doc: &Doc<'_>,
        line: u32,
    ) -> Option<Option<crate::fold::FoldSpan>> {
        self.cache.remembered_fold(doc, &self.laid_out, line)
    }

    pub(crate) fn remember_fold(&mut self, line: u32, fold: Option<crate::fold::FoldSpan>) {
        self.cache.remember_fold(line, fold);
    }

    pub(crate) fn line_bounds(&mut self, doc: &Doc<'_>, line: u32) -> std::ops::Range<Pos> {
        self.cache.line_bounds(doc, &self.laid_out, line)
    }

    pub(crate) fn keep_line(&mut self, doc: &Doc<'_>, line: u32) {
        self.cache.keep(doc, &self.laid_out, line);
    }

    pub(crate) fn line_rows(&mut self, doc: &Doc<'_>, line: u32) -> u32 {
        self.cache.rows(doc, &self.laid_out, line)
    }

    pub(crate) fn line_rows_upto(&mut self, doc: &Doc<'_>, line: u32, cap: u32) -> u32 {
        self.cache.rows_upto(doc, &self.laid_out, line, cap)
    }

    pub(crate) fn extends_past(&mut self, doc: &Doc<'_>, line: u32, cells: u32) -> bool {
        self.cache.extends_past(doc, &self.laid_out, line, cells)
    }

    pub(crate) fn decos(&mut self, doc: &Doc<'_>, line: u32) -> Option<Arc<crate::view::LineDecos>> {
        self.cache.decos(doc, &self.laid_out, line)
    }

    #[cfg(test)]
    pub(crate) fn line_cache(&self) -> &LineCache {
        &self.cache
    }

    pub fn lines_laid_out(&self) -> u64 {
        self.cache.misses()
    }

    /// Includes the entire shared L2 cache and only exclusive layouts from L1.
    pub fn cache_bytes(&self) -> usize {
        self.cache.bytes()
    }

    pub(crate) fn fit_gutter(&mut self, doc: &Doc<'_>) -> bool {
        if self.numbers.mode == NumberMode::Off {
            return false;
        }
        self.set_digits(gutter::digits(&self.numbers, doc.text().line_count()))
    }

    pub(crate) fn set_digits(&mut self, digits: u32) -> bool {
        if digits == self.digits {
            return false;
        }
        self.digits = digits;
        self.fit_text_area();
        true
    }

    pub(crate) fn set_shown(&mut self, rows: Vec<Arc<DisplayRow>>) {
        self.shown = rows;
    }

    pub(crate) fn paint_memo(&mut self) -> &mut PaintMemo {
        &mut self.paint_memo
    }

    pub(crate) fn content_edges(&mut self, doc: &Doc<'_>) -> Option<(u32, u32)> {
        let stamp = doc.text().stamp();
        if let Some((s, edges)) = self.edges
            && s == stamp
        {
            return edges;
        }
        let edges = crate::build::marks::content_edges(doc.text(), doc.text().line_count());
        self.edges = Some((stamp, edges));
        edges
    }

    fn fit_text_area(&mut self) {
        self.laid_out = LayoutParams {
            text_cols: self.params.text_cols.saturating_sub(self.gutter_cols()).max(1),
            wrap: if self.hscroll > 0 {
                WrapMode::None
            } else {
                self.params.wrap
            },
            ..self.params.clone()
        };
    }
}

// A worker of the CPU pool can lay out a `Doc`. The core's views hold `ViewLayout`s.
const _: () = {
    const fn send<T: Send>() {}
    const fn sync<T: Sync>() {}
    send::<Doc<'static>>();
    send::<ViewLayout>();
    sync::<ViewLayout>();
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_of_lines_finds_each_line_and_its_break() {
        let long = "x".repeat(3000);
        for s in [
            "",
            "a",
            "a\n",
            "ab\r\ncd\n\r\n\nlast",
            "\r\n\r",
            long.as_str(),
            "\n\n\n",
        ] {
            let text = Text::from(format!("{s}\n{long}\r\n{s}").as_str());
            let doc = Doc::new(BufferId::default(), &text, Version(1));
            let lines = doc.lines();
            for first in 0..lines + 2 {
                for end in [first, first + 1, first + 3, lines + 2] {
                    let expected: Vec<_> = (first..end.max(first + 1))
                        .map(|line| {
                            let range = text.line_range(line);
                            let end = doc.break_end(range.end);
                            (range, end)
                        })
                        .collect();
                    assert_eq!(
                        LineWindow::new(&doc, first..end).bounds,
                        expected,
                        "{s:?} {first}..{end}"
                    );
                }
            }
        }
    }
}
