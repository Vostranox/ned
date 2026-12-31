// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Build display rows from the top anchor. [`Paint`] must never change row breaks
//! or invalidate line layouts. The UI uses row hashes to skip unchanged uploads.

mod bidi;
pub mod eol;
pub mod fringe;
pub mod gutter;
pub mod marks;
pub mod runs;
pub mod virt;

use std::mem;
use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, FaceId, Pos};
use ned_display::{
    Advance, CursorDraw, CursorShape, DisplayRow, HitTarget, MapStop, RowKind, RowMap, Run, StyleId,
    cluster_cells, small_radius,
};
use ned_text::{DecorKind, FringeItem, FringeSide, LiteralColors, SelectionSet, StyledText};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use self::fringe::RowPlace;
use self::gutter::GutterStyles;
use self::marks::{Blanks, Whitespace, blank_styles, edge_empty, follows_point};
use self::runs::guides::{self, GuideStyles};
use self::runs::{LinePaint, Painter, RowContent, RowSource, paint_row};
use self::virt::{
    RowRegion, VirtualPlace, block_at_row, cell_bytes, filler_row, placeholder_row, styled_runs, virtual_row,
};
use crate::block::{BlockRow, Shape};
use crate::breaks::Unit;
use crate::cache::{DECO_WINDOW, DEGRADE_BYTES, LineAt};
use crate::conv::{u16_of, u32_of};
use crate::params::{LayoutParams, WrapMode};
use crate::rows::{RowPaint, RowSpot};
use crate::view::{DecorSource, Doc, LineDecos, LineWindow, Top, ViewLayout};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StyleSpan {
    pub range: Range<Pos>,
    /// The resolved style before the region is drawn.
    pub style: StyleId,
    /// Opaque literal colours that override the named style on the display run.
    pub colors: LiteralColors,
}

pub trait StyleMerge {
    fn merge(&mut self, under: StyleId, over: StyleId) -> StyleId;

    /// The inline colours still needed when a face covers them.
    fn on_colors(&self, colors: LiteralColors, _over: StyleId) -> LiteralColors {
        colors
    }

    /// The core gives a single face and its style the same index.
    fn face(&mut self, face: FaceId) -> StyleId {
        StyleId(face.0)
    }

    fn is_graph(&self, _style: StyleId) -> bool {
        false
    }
}

/// Margins lie outside the fringes and take no part in the text area's layout.
pub trait Margins {
    fn left(&self, _line: u32) -> Option<StyledText> {
        None
    }

    fn right(&self, _line: u32) -> Option<StyledText> {
        None
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TopWins;

impl StyleMerge for TopWins {
    fn merge(&mut self, _under: StyleId, over: StyleId) -> StyleId {
        over
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PaintStyles {
    pub numbers: GutterStyles,
    pub escape: StyleId,
    pub fringe: StyleId,
    /// Cursors (their background is the cursor colour).
    pub cursor: StyleId,
    pub region: Option<StyleId>,
}

pub struct Paint<'a> {
    sels: &'a SelectionSet,
    highlights: &'a [StyleSpan],
    styles: PaintStyles,
    cursor: CursorShape,
    merge: &'a mut dyn StyleMerge,
    decor: Option<&'a dyn DecorSource>,
    whitespace: Option<Whitespace>,
    filler: StyleId,
    /// The margins' text and their widths in cells (left, right).
    margins: Option<(&'a dyn Margins, [u32; 2])>,
    shaped: Option<&'a [Range<Pos>]>,
    rows: RowPaint,
    guides: Option<(GuideStyles, u32)>,
}

impl<'a> Paint<'a> {
    pub fn new(sels: &'a SelectionSet, merge: &'a mut dyn StyleMerge) -> Self {
        Self {
            sels,
            highlights: &[],
            styles: PaintStyles::default(),
            cursor: CursorShape::Box,
            merge,
            decor: None,
            whitespace: None,
            filler: StyleId::DEFAULT,
            margins: None,
            shaped: None,
            rows: RowPaint::default(),
            guides: None,
        }
    }

    #[must_use]
    pub fn guides(mut self, styles: GuideStyles, step: u32) -> Self {
        self.guides = Some((styles, step.max(1)));
        self
    }

    /// The highlight spans, sorted by start and not overlapping.
    #[must_use]
    pub fn highlights(mut self, spans: &'a [StyleSpan]) -> Self {
        self.highlights = spans;
        self
    }

    #[must_use]
    pub fn styles(mut self, styles: PaintStyles) -> Self {
        self.styles = styles;
        self
    }

    #[must_use]
    pub fn cursor(mut self, shape: CursorShape) -> Self {
        self.cursor = shape;
        self
    }

    #[must_use]
    pub fn decorations(mut self, source: &'a dyn DecorSource) -> Self {
        self.decor = (!source.is_empty()).then_some(source);
        self
    }

    #[must_use]
    pub fn whitespace(mut self, whitespace: Whitespace) -> Self {
        self.whitespace = Some(whitespace);
        self
    }

    #[must_use]
    pub fn filler(mut self, style: StyleId) -> Self {
        self.filler = style;
        self
    }

    /// Margin runs use one x axis for both margins side by side. The right margin
    /// starts at `col_x(cols[0])`.
    #[must_use]
    pub fn margins(mut self, margins: &'a dyn Margins, cols: [u32; 2]) -> Self {
        self.margins = Some((margins, cols));
        self
    }

    /// These ordered ranges replace the selection ranges while the region is visible.
    #[must_use]
    pub fn shaped_region(mut self, ranges: &'a [Range<Pos>]) -> Self {
        self.shaped = Some(ranges);
        self
    }

    #[must_use]
    pub fn rows(mut self, rows: RowPaint) -> Self {
        self.rows = rows;
        self
    }

    /// Rectangles are handled separately by [`Paint::rectangle`].
    fn regions(&self) -> Vec<Range<Pos>> {
        if self.styles.region.is_none() || !self.sels.region.is_active() || self.sels.rect {
            return Vec::new();
        }
        if let Some(shaped) = self.shaped {
            return shaped.iter().filter(|r| !r.is_empty()).cloned().collect();
        }
        let mut regions: Vec<Range<Pos>> = self
            .sels
            .as_slice()
            .iter()
            .filter_map(|s| s.range())
            .filter(|r| !r.is_empty())
            .collect();
        regions.sort_by_key(|r| r.start);
        regions
    }

    fn rectangle(&self, text: &ned_text::Text, tab: u32) -> Option<RectCols> {
        if self.styles.region.is_none() || !self.sels.region.is_active() || !self.sels.rect {
            return None;
        }
        let primary = self.sels.primary();
        RectCols::of(text, primary.mark?, primary.head, tab)
    }

    fn shape_of(&self, i: usize) -> CursorShape {
        match self.cursor {
            shape if i == self.sels.primary_index() => shape,
            CursorShape::Bar(_) => CursorShape::Bar(1),
            CursorShape::Hidden => CursorShape::Hidden,
            _ => CursorShape::Box,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ViewRows {
    pub rows: Vec<Arc<DisplayRow>>,
    pub cursors: SmallVec<[CursorDraw; 1]>,
    pub gutter_cols: u32,
    pub lines: Range<u32>,
}

#[derive(Clone, Debug, Default)]
struct LineDecorPaint {
    fade: bool,
    face: Option<FaceId>,
    band: Option<FaceId>,
    shape: Option<FaceId>,
    fringes: SmallVec<[(FringeSide, FringeItem); 2]>,
    gutter: Option<StyledText>,
}

#[derive(Debug, Default)]
pub(crate) struct LinePaintInfo {
    fade: bool,
    face: Option<FaceId>,
    band: Option<FaceId>,
    shape: Option<FaceId>,
    fringes: SmallVec<[(FringeSide, FringeItem); 2]>,
    gutter: Option<StyledText>,
    blanks: Blanks,
    empty: bool,
}

impl LinePaintInfo {
    fn is_empty(&self) -> bool {
        !self.fade
            && self.face.is_none()
            && self.band.is_none()
            && self.shape.is_none()
            && self.fringes.is_empty()
            && self.gutter.is_none()
            && self.blanks.is_empty()
            && !self.empty
    }
}

/// Text stamp, buffer, paint epoch, whitespace, TAB width and non-blank line bounds.
type PaintKey = (
    u64,
    BufferId,
    Option<u64>,
    Option<Whitespace>,
    u32,
    Option<(u32, u32)>,
);

#[derive(Clone, Debug, Default)]
pub(crate) struct PaintMemo {
    key: Option<PaintKey>,
    /// A stored `None` means we already checked this line and found no paint.
    lines: FxHashMap<u32, Option<Arc<LinePaintInfo>>>,
    decor: FxHashMap<u32, LineDecorPaint>,
    shapes: guides::Memo,
}

pub(crate) struct RtlPlacement {
    moved: Option<Vec<(u32, u32, u32)>>,
    content_end: u32,
    shift: u32,
    left: u32,
}

impl RtlPlacement {
    /// Leave a margin on the right when there is room for both it and the end cursor.
    fn apply(row: &mut DisplayRow, params: &LayoutParams, doc: &Doc<'_>) -> Self {
        let grid = params.grid();
        let content_end = row.map.content_end();
        let start = row.map.stops.first().map(|s| s.target);
        // A clipped cluster can also start immediately after the last stop. Only EOL
        // gets a cursor cell to the left of the reordered text.
        let end =
            row.map.end.filter(|&end| {
                matches!(row.kind, RowKind::Text { line, .. } if end == doc.text().line_range(line).end)
                    && row.map.stops.last().is_some_and(
                        |s| matches!(s.target, HitTarget::Pos(p) if p + usize::from(s.bytes) == end),
                    )
            });
        let moved = bidi::reorder(row, grid);
        let runs = row.runs.iter().map(|run| run.x.saturating_add(run.w));
        let stops = row.map.stops.iter().map(|stop| stop.x.saturating_add(stop.w));
        let width = runs.chain(stops).max().unwrap_or(0);
        let last_cell = grid.col_x(params.text_cols.saturating_sub(1));
        let cursor_width = grid.span(grid.nearest_edge(content_end), 1).1;
        let mut shift = last_cell.saturating_sub(width);
        if moved.is_some() && end.is_some() && shift < cursor_width {
            shift = grid
                .col_x(params.text_cols)
                .saturating_sub(width)
                .min(cursor_width);
        }
        let left = row.runs.first().map_or(0, |r| r.x) + shift;
        if shift > 0 {
            for run in row.runs.iter_mut() {
                run.x += shift;
            }
            for stop in row.map.stops.iter_mut() {
                stop.x += shift;
            }
        }
        let placement = Self {
            moved,
            content_end,
            shift,
            left,
        };
        if placement.moved.is_some() {
            let x = placement.cursor_x(content_end, cursor_width);
            if let Some(end) = end
                && x < left
                && row.map.stops.first().is_some_and(|s| s.x >= left)
            {
                let mut stops = mem::take(&mut row.map.stops).into_vec();
                stops.insert(
                    0,
                    MapStop {
                        x,
                        w: left - x,
                        cells: 1,
                        bytes: 0,
                        target: HitTarget::Pos(end),
                    },
                );
                row.map.stops = stops.into_boxed_slice();
            }
            if let Some(HitTarget::Pos(pos)) = start {
                row.map.end = Some(pos);
            }
        }
        placement
    }

    /// At line end there is no cluster to follow. Point goes just left of the reordered text.
    fn cursor_x(&self, x: u32, width: u32) -> u32 {
        if let Some(moved) = &self.moved {
            if let Some(&(_, new, _)) = moved.iter().find(|&&(old, _, w)| old <= x && x < old + w.max(1)) {
                return new.saturating_add(self.shift);
            }
            if x >= self.content_end {
                return self.left.saturating_sub(width);
            }
        }
        x.saturating_add(self.shift)
    }

    pub(crate) fn column(&self, grid: Advance, (x, w): (u32, u32), offset: u32) -> u32 {
        offset.saturating_add(grid.nearest_edge(self.cursor_x(x, w)))
    }
}

const PAINT_LINES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RectCols {
    top: u32,
    bottom: u32,
    left: u32,
    right: u32,
    tab: u32,
}

impl RectCols {
    fn of(text: &ned_text::Text, mark: Pos, head: Pos, tab: u32) -> Option<RectCols> {
        let unit = ned_base::ColumnUnit::Display { tab };
        let (l1, c1) = text.to_line_col(mark, unit);
        let (l2, c2) = text.to_line_col(head, unit);
        (c1 != c2).then(|| RectCols {
            top: l1.min(l2),
            bottom: l1.max(l2),
            left: c1.min(c2),
            right: c1.max(c2),
            tab,
        })
    }

    /// Match `ned_core::select::rect::ranges` by snapping past TABs and wide clusters.
    /// Exclude line breaks so the region stops at the end of the text.
    fn on_line(&self, text: &ned_text::Text, line: u32) -> Option<Range<Pos>> {
        if line < self.top || line > self.bottom {
            return None;
        }
        let unit = ned_base::ColumnUnit::Display { tab: self.tab };
        let range = text.from_line_col(line, self.left, unit)..text.from_line_col(line, self.right, unit);
        (!range.is_empty()).then_some(range)
    }
}

struct BuildCx {
    params: LayoutParams,
    regions: Vec<Range<Pos>>,
    /// Compute rectangular regions per visible line to avoid walking the entire rectangle.
    rect: Option<RectCols>,
    head: Pos,
    cursor_line: u32,
    numbered: u32,
    edges: Option<(u32, u32)>,
    active_guide: Option<guides::ActiveBlock>,
}

/// Include end-of-line annotations before resolving the row's visual order.
fn text_content(
    src: &RowSource<'_>,
    params: &LayoutParams,
    hscroll: u32,
    decos: Option<&LineDecos>,
    face: Option<StyleId>,
    painter: &mut Painter<'_>,
) -> RowContent {
    let m = src.line.measure(params);
    let mut content = paint_row(src, (params, &m), hscroll, Some(&mut *painter));
    if src.line.is_last(src.sub)
        && let Some(decos) = decos.filter(|d| !d.eol.is_empty())
    {
        let used = match src.line.span(src.sub) {
            Some(_) if params.wrap == WrapMode::None => {
                let units = src.line.layout.total_cells.saturating_sub(m.line_units(hscroll));
                m.cells_up(m.row_units(units))
            }
            Some(span) => m.cells_up(span.cells),
            None => 0,
        };
        eol::append(
            &mut content,
            &decos.eol,
            (used, params.text_cols),
            (params.grid(), &params.sizes),
            face.unwrap_or(StyleId::DEFAULT),
            painter.merge(),
        );
    }
    content
}

impl ViewLayout {
    /// The decoration at a virtual hit and the row within that decoration, counting wrapped rows.
    pub fn virtual_row_index(
        &mut self,
        doc: &Doc<'_>,
        line: u32,
        row: u32,
    ) -> Option<(ned_base::DecorId, u32)> {
        let (block, index, _) = self.virtual_block_at(doc, line, row)?;
        Some((block.decor, index))
    }

    pub fn build(&mut self, doc: &Doc<'_>, paint: &mut Paint<'_>) -> ViewRows {
        let head = paint.sels.primary().head;
        let cursor_line = doc.text().line_of(head);
        self.fit_gutter(doc);
        let (mut rows, places) = self.build_rows(doc, paint, cursor_line);
        let mut cursors = self.cursors(doc, paint, &places);
        for (i, row) in rows.iter_mut().enumerate().filter(|(_, row)| row.rtl) {
            let placement = RtlPlacement::apply(row, self.layout_params(), doc);
            for cursor in cursors.iter_mut().filter(|c| c.row == u32_of(i)) {
                cursor.x = placement.cursor_x(cursor.x, cursor.w);
            }
            row.hash = row.compute_hash();
        }
        let lines = self.lines_shown(doc, &places);
        let rows = self.reuse(rows);
        self.set_shown(rows.clone());
        ViewRows {
            rows,
            cursors,
            gutter_cols: self.gutter_cols(),
            lines,
        }
    }

    fn build_rows(
        &mut self,
        doc: &Doc<'_>,
        paint: &mut Paint<'_>,
        cursor_line: u32,
    ) -> (Vec<DisplayRow>, Vec<Top>) {
        // Unless it is a long line, the top line goes into the line memo first so it is laid out once.
        self.keep_line(doc, self.top().block.min(doc.lines().saturating_sub(1)));
        let top = self.clamp_top(doc, self.top());
        self.adjust_top(top);
        let edges = paint
            .whitespace
            .filter(|w| w.styles.empty != StyleId::DEFAULT && !w.trailing_only)
            .and_then(|_| self.content_edges(doc));
        let params = self.layout_params().clone();
        let mut cx = BuildCx {
            rect: paint.rectangle(doc.text(), params.tab_width),
            params,
            regions: paint.regions(),
            head: paint.sels.primary().head,
            cursor_line,
            numbered: doc.text().line_count(),
            edges,
            active_guide: None,
        };
        let key = (
            doc.text().stamp(),
            doc.buffer(),
            paint.decor.map(|d| d.epoch()),
            paint.whitespace,
            cx.params.tab_width,
            edges,
        );
        let memo = self.paint_memo();
        if memo.key != Some(key) {
            memo.key = Some(key);
            memo.lines.clear();
            memo.decor.clear();
            memo.shapes.clear();
        }
        if let Some((_, step)) = paint.guides {
            let tab = cx.params.tab_width;
            cx.active_guide = memo.shapes.active_block(doc.text(), cursor_line, (tab, step));
        }
        let body = self.rows() as usize;
        let body_px = self.rows().saturating_mul(cx.params.cell_h);
        let mut rows = Vec::with_capacity(body);
        let mut places = Vec::with_capacity(body);
        let mut y = 0;
        let mut at = Some(top);
        while rows.len() < body && y < body_px {
            let row = match at {
                Some(t) => {
                    places.push(t);
                    let row = self.row_at(doc, t, &cx, paint);
                    at = self.row_after(doc, t);
                    row
                }
                None => self.past_end_row(doc),
            };
            y += u32::from(row.height);
            rows.push(row);
        }
        (rows, places)
    }

    pub(crate) fn row_after(&mut self, doc: &Doc<'_>, t: Top) -> Option<Top> {
        if self.has_row(doc, t.block, t.row + 1) {
            return Some(Top { row: t.row + 1, ..t });
        }
        let mut block = t.block;
        loop {
            block = self.next_block(doc, block)?;
            // Only folds without placeholders can have zero rows.
            if doc.plain() || self.fold_at(doc, block).is_none_or(|f| f.has_row()) {
                return Some(Top::at(block));
            }
        }
    }

    fn row_at(&mut self, doc: &Doc<'_>, t: Top, cx: &BuildCx, paint: &mut Paint<'_>) -> DisplayRow {
        if doc.plain() {
            return self.text_row(doc, t.block, t.row, cx, paint);
        }
        // Cache the line before measuring its block to avoid laying it out twice.
        self.keep_line(doc, t.block);
        let (shape, what) = self.block_row(doc, t.block, t.row);
        match what {
            BlockRow::Text(sub) => self.text_row(doc, shape.first, sub, cx, paint),
            BlockRow::Placeholder => {
                let mut row = self.other_row(doc, &shape, what, t.row, paint.filler, &mut *paint.merge);
                if let Some(fold) = &shape.fold
                    && fold.first < cx.numbered
                {
                    let numbers = self.numbers();
                    row.gutter = gutter::number(&numbers, fold.first, cx.cursor_line, &paint.styles.numbers);
                    row = row.sealed();
                }
                self.paint_anchored_row(doc, row, paint)
            }
            BlockRow::Above(_) | BlockRow::Below(_) => {
                let row = match self.region_row(doc, t, paint) {
                    Some(row) => row,
                    None => self.other_row(doc, &shape, what, t.row, paint.filler, &mut *paint.merge),
                };
                self.paint_anchored_row(doc, row, paint)
            }
        }
    }

    fn other_row(
        &mut self,
        doc: &Doc<'_>,
        shape: &Shape,
        what: BlockRow,
        row: u32,
        filler: StyleId,
        merge: &mut dyn StyleMerge,
    ) -> DisplayRow {
        let first = shape.first;
        let eol = || doc.text().line_range(first).end;
        match what {
            BlockRow::Placeholder => {
                let fold = shape.fold.as_ref();
                let lines = fold.map_or((first, first), |f| (f.first, f.last));
                let stop = fold.map_or_else(eol, |f| self.fold_stop(doc, f));
                let text = fold.and_then(|f| f.placeholder.as_ref());
                placeholder_row(lines, text, stop, self.layout_params(), merge)
            }
            BlockRow::Above(n) => {
                let before = if first == 0 {
                    doc.filler_rows().map_or(0, |f| f.before_first())
                } else {
                    0
                };
                if n < before {
                    return filler_row(u32::MAX, filler, 0, self.layout_params());
                }
                let decos = self.decos(doc, first);
                let blocks = decos.as_deref().map_or(&[][..], |d| &d.above[..]);
                let params = self.layout_params();
                self.virtual_in(blocks, n - before, (first, row, eol()), params, merge)
                    .unwrap_or_else(|| filler_row(u32::MAX, filler, 0, params))
            }
            BlockRow::Below(n) => {
                let decos = self.decos(doc, first);
                let blocks = decos.as_deref().map_or(&[][..], |d| &d.below[..]);
                let params = self.layout_params();
                let eol = eol();
                self.virtual_in(blocks, n, (first, row, eol), params, merge)
                    .unwrap_or_else(|| filler_row(first, filler, eol, params))
            }
            BlockRow::Text(_) => filler_row(first, filler, eol(), self.layout_params()),
        }
    }

    fn region_row(&mut self, doc: &Doc<'_>, t: Top, paint: &mut Paint<'_>) -> Option<DisplayRow> {
        let (ends, style) = (paint.rows.region?, paint.styles.region?);
        if !paint.sels.region.is_active() {
            return None;
        }
        let row = self.cursor_row(doc, t.block, t.row)?;
        let (cells, past_end) = self.region_on_row(doc, ends, t, row.cells())?;
        let decos = self.decos(doc, t.block)?;
        let blocks = if row.above { &decos.above } else { &decos.below };
        let block = blocks
            .iter()
            .find(|b| b.cursor.as_ref().is_some_and(|c| Arc::ptr_eq(c, &row.rows)))?;
        let eol = doc.text().line_range(t.block).end;
        let place = VirtualPlace {
            line: t.block,
            idx: t.row,
            anchor: eol,
        };
        let over = RowRegion {
            cells,
            past_end,
            style,
        };
        let params = self.layout_params();
        Some(virtual_row(
            block,
            row.index,
            &place,
            params,
            &mut *paint.merge,
            Some(&over),
        ))
    }

    /// Apply the anchor line's fade after drawing the row's own faces.
    fn paint_anchored_row(
        &mut self,
        doc: &Doc<'_>,
        mut row: DisplayRow,
        paint: &mut Paint<'_>,
    ) -> DisplayRow {
        let Some(source) = paint.decor else { return row };
        let line = match row.kind {
            RowKind::Fold { first, .. } => first,
            RowKind::Virtual { line, .. } => line,
            _ => return row,
        };
        let decor = self.paint_decor(doc, source, line);
        if let (RowKind::Virtual { .. }, Some(band)) = (row.kind, decor.band) {
            row.band = Some(paint.merge.face(band));
        } else if !decor.fade {
            return row;
        }
        row.faded = decor.fade;
        row.sealed()
    }

    /// Below a line, `None` means the requested row is a diff filler.
    fn virtual_in(
        &self,
        blocks: &[crate::view::VirtualBlock],
        n: u32,
        (line, row, eol): (u32, u32, Pos),
        params: &LayoutParams,
        merge: &mut dyn StyleMerge,
    ) -> Option<DisplayRow> {
        let (block, index) = block_at_row(blocks, n, params.text_cols)?;
        let place = VirtualPlace {
            line,
            idx: row,
            anchor: eol,
        };
        Some(virtual_row(block, index, &place, params, merge, None))
    }

    /// The empty line after a final newline is unnumbered. An empty buffer can still show 1.
    fn text_row(
        &mut self,
        doc: &Doc<'_>,
        line: u32,
        sub: u32,
        cx: &BuildCx,
        paint: &mut Paint<'_>,
    ) -> DisplayRow {
        let LineAt { start, cached } = self.line_row(doc, line, sub);
        let line_info = if paint.decor.is_some() || paint.whitespace.is_some() {
            self.line_paint(doc, line, start, &cached, cx, paint)
        } else {
            None
        };
        let info = line_info.as_deref();
        let decos = if doc.plain() { None } else { self.decos(doc, line) };
        let params = &cx.params;
        let hscroll = self.hscroll();
        let src = RowSource {
            line: &cached,
            start,
            sub,
        };
        let draw_marks = paint.whitespace.is_some_and(|w| w.draws_marks());
        let line_paint = LinePaint {
            face: info.and_then(|i| i.face).map(|f| paint.merge.face(f)),
            blanks: info.map_or(&[][..], |i| &i.blanks[..]),
            marks: draw_marks && info.is_some_and(|i| !i.blanks.is_empty()),
            space: paint.whitespace.map_or(StyleId::DEFAULT, |w| w.styles.space),
            overlays: decos.as_deref().map_or(&[][..], |d| &d.overlays[..]),
        };
        let rect_part: SmallVec<[Range<Pos>; 1]> = cx
            .rect
            .and_then(|r| r.on_line(doc.text(), line))
            .into_iter()
            .collect();
        let regions = if cx.rect.is_some() {
            &rect_part[..]
        } else {
            &cx.regions[..]
        };
        let mut painter = Painter::new(
            paint.highlights,
            regions,
            paint.styles.region,
            paint.styles.escape,
            &mut *paint.merge,
        )
        .line(line_paint);
        let content = text_content(
            &src,
            params,
            hscroll,
            decos.as_deref(),
            line_paint.face,
            &mut painter,
        );
        let last = cached.is_last(sub);
        let eol_pos = start + cached.len() as usize;
        let mut extend = if info.is_some_and(|i| i.empty) {
            Some(paint.whitespace.map_or(StyleId::DEFAULT, |w| w.styles.empty))
        } else {
            line_paint.face
        };
        if last && regions.iter().any(|r| r.start <= eol_pos && eol_pos < r.end) {
            extend = Some(painter.over_region(eol_pos, extend.unwrap_or(StyleId::DEFAULT)));
        }
        let (height, baseline) = content.tall.map_or((params.cell_h, params.baseline), |(h, a)| {
            (params.cell_h.max(u32::from(h)), params.baseline.max(u32::from(a)))
        });
        let mut out = DisplayRow::new(
            RowKind::Text {
                line,
                sub: u16_of(sub),
            },
            u16_of(height),
            u16_of(baseline),
        );
        let RowContent {
            mut text, runs, map, ..
        } = content;
        let first_row = sub == 0 && (line == 0 || line < cx.numbered);
        if first_row && let Some((margins, cols)) = paint.margins {
            out.margin = margin_runs(&mut text, margins, line, (cols, params.grid()), &mut *paint.merge);
        }
        out.text = text.into_boxed_str();
        out.runs = runs.into_boxed_slice();
        out.map = map;
        out.extend = extend;
        out.band = info.and_then(|i| i.band).map(|f| paint.merge.face(f));
        out.shape = info
            .and_then(|i| i.shape)
            .map(|f| (paint.merge.face(f), small_radius(height)));
        let shapes = &mut self.paint_memo().shapes;
        out.rtl = match cached.rtl_hint() {
            Some(rtl) => rtl,
            None => shapes.rtl(doc.text(), line),
        };
        // A right-to-left row's leading blanks lie at its right end: it draws no guides.
        if let Some((styles, step)) = paint.guides.filter(|_| sub == 0 && !out.rtl) {
            let indent = shapes.guide_indent(doc.text(), line, params.tab_width);
            let at = (step, hscroll, params.text_cols);
            out.guides = guides::guides(line, indent, at, cx.active_guide.as_ref(), styles);
        }
        if first_row {
            let numbers = self.numbers();
            let styles = &paint.styles.numbers;
            out.gutter = match info.and_then(|i| i.gutter.as_ref()) {
                Some(text) if numbers.mode != gutter::NumberMode::Off => Some(gutter::text(
                    text,
                    line == cx.cursor_line,
                    styles,
                    &mut *paint.merge,
                )),
                _ => gutter::number(&numbers, line, cx.cursor_line, styles),
            };
        }
        let truncated = params.wrap == WrapMode::None;
        let place = RowPlace {
            sub,
            last,
            left: truncated && hscroll > 0 && !cached.is_empty(),
            right: truncated && self.extends_past(doc, line, hscroll.saturating_add(params.text_cols)),
        };
        let arrows = fringe::text_row_marks(params.wrap, place, paint.styles.fringe, params.marks);
        let items = info.map_or(&[][..], |i| &i.fringes[..]);
        out.fringe = if items.is_empty() {
            arrows
        } else {
            let merge = &mut *paint.merge;
            fringe::with_items(arrows, items, sub, |item| merge.face(item.face))
        };
        out.faded = info.is_some_and(|i| i.fade);
        out.sealed()
    }

    /// Skip the memo while whitespace marks depend on point.
    fn line_paint(
        &mut self,
        doc: &Doc<'_>,
        line: u32,
        start: Pos,
        cached: &crate::cache::CachedLine,
        cx: &BuildCx,
        paint: &Paint<'_>,
    ) -> Option<Arc<LinePaintInfo>> {
        let follows = paint.whitespace.is_some() && follows_point(line, cx.edges, cx.cursor_line);
        if !follows && let Some(info) = self.paint_memo().lines.get(&line) {
            return info.clone();
        }
        let mut info = LinePaintInfo::default();
        let text = doc.text();
        if let Some(source) = paint.decor {
            let decor = self.paint_decor(doc, source, line);
            info.fade = decor.fade;
            info.face = decor.face;
            info.band = decor.band;
            info.shape = decor.shape;
            info.fringes = decor.fringes;
            info.gutter = decor.gutter;
        }
        if let Some(ws) = paint.whitespace
            && cached.len() as usize <= DEGRADE_BYTES
        {
            info.empty = edge_empty(line, cx.edges, cx.cursor_line, cx.numbered);
            let whole = cached.text_range().start == 0 && cached.text.len() == cached.len() as usize;
            let line_text = if whole {
                std::borrow::Cow::Borrowed(&*cached.text)
            } else {
                text.slice(text.line_range(line)).to_cow()
            };
            info.blanks = blank_styles(&line_text, start, &ws, cx.params.tab_width, info.empty, cx.head);
        }
        let info = (!info.is_empty()).then(|| Arc::new(info));
        if follows {
            return info;
        }
        let memo = self.paint_memo();
        if memo.lines.len() >= PAINT_LINES {
            memo.lines.clear();
        }
        memo.lines.insert(line, info.clone());
        info
    }

    /// Fetch ahead in build order so a window of lines costs one store query.
    fn paint_decor(&mut self, doc: &Doc<'_>, source: &dyn DecorSource, line: u32) -> LineDecorPaint {
        if let Some(found) = self.paint_memo().decor.get(&line) {
            return found.clone();
        }
        let end = line.saturating_add(DECO_WINDOW).min(doc.lines()).max(line + 1);
        let window = LineWindow::new(doc, line..end);
        let mut found = vec![LineDecorPaint::default(); window.bounds.len()];
        source.each(window.range(), &mut |r, d| {
            for k in window.lines_of(&r) {
                let (bounds, limit) = &window.bounds[k];
                let anchored = bounds.start <= r.start && r.start < *limit;
                match &d.kind {
                    DecorKind::LineFade => found[k].fade = true,
                    DecorKind::LineFace { face } => found[k].face = Some(*face),
                    DecorKind::LineShape { face } => found[k].shape = Some(*face),
                    DecorKind::LineBand { face } => {
                        found[k].face = Some(*face);
                        found[k].band = Some(*face);
                    }
                    DecorKind::Fringe { side, item } if anchored => found[k].fringes.push((*side, *item)),
                    DecorKind::Gutter { text } if anchored => found[k].gutter = Some(text.clone()),
                    _ => {}
                }
            }
        });
        let memo = self.paint_memo();
        if memo.decor.len() + found.len() > PAINT_LINES {
            memo.decor.clear();
        }
        for (l, decor) in (line..end).zip(found) {
            memo.decor.entry(l).or_insert(decor);
        }
        memo.decor.get(&line).cloned().unwrap_or_default()
    }

    fn past_end_row(&self, doc: &Doc<'_>) -> DisplayRow {
        let params = self.layout_params();
        let mut row = DisplayRow::new(RowKind::PastEnd, u16_of(params.cell_h), u16_of(params.baseline));
        let end = doc.len();
        row.map.stops = Box::new([runs::blank_stop(params, ned_display::HitTarget::Pos(end))]);
        row.map.end = Some(end);
        row.sealed()
    }

    pub(crate) fn row_height(&mut self, doc: &Doc<'_>, t: Top) -> u32 {
        let params = self.layout_params().clone();
        let (shape, what) = self.block_row(doc, t.block, t.row);
        let BlockRow::Text(sub) = what else {
            return params.cell_h;
        };
        let LineAt { start, cached } = self.line_row(doc, shape.first, sub);
        if cached.layout.unit != Unit::Fine {
            return params.cell_h;
        }
        let src = RowSource {
            line: &cached,
            start,
            sub,
        };
        let (placed, _) = runs::visible(&src, &cached.measure(&params), self.hscroll());
        placed
            .iter()
            .filter_map(|p| params.sizes.metrics(cached.elem(p.index as usize).size))
            .map(|m| u32::from(m.row_h))
            .fold(params.cell_h, u32::max)
    }

    /// Motion can precede redisplay. Use the current row, including its overlays and annotations.
    pub(crate) fn rtl_map(&mut self, doc: &Doc<'_>, line: u32, sub: u32) -> (RowMap, RtlPlacement) {
        let LineAt { start, cached } = self.line_row(doc, line, sub);
        let decos = if doc.plain() { None } else { self.decos(doc, line) };
        let params = self.layout_params();
        let src = RowSource {
            line: &cached,
            start,
            sub,
        };
        let mut merge = TopWins;
        let mut painter = Painter::new(&[], &[], None, StyleId::DEFAULT, &mut merge).line(LinePaint {
            overlays: decos.as_deref().map_or(&[][..], |d| &d.overlays[..]),
            ..LinePaint::default()
        });
        let content = text_content(&src, params, self.hscroll(), decos.as_deref(), None, &mut painter);
        let mut row = DisplayRow::new(
            RowKind::Text {
                line,
                sub: u16_of(sub),
            },
            u16_of(params.cell_h),
            u16_of(params.baseline),
        );
        row.text = content.text.into_boxed_str();
        row.runs = content.runs.into_boxed_slice();
        row.map = content.map;
        let placement = RtlPlacement::apply(&mut row, params, doc);
        (row.map, placement)
    }

    pub(crate) fn row_map(&mut self, doc: &Doc<'_>, t: Top) -> RowMap {
        let (shape, what) = self.block_row(doc, t.block, t.row);
        match what {
            BlockRow::Text(sub) => {
                let LineAt { start, cached } = self.line_row(doc, shape.first, sub);
                if cached
                    .rtl_hint()
                    .unwrap_or_else(|| guides::is_rtl(doc.text(), shape.first))
                {
                    return self.rtl_map(doc, shape.first, sub).0;
                }
                let params = self.layout_params();
                let src = RowSource {
                    line: &cached,
                    start,
                    sub,
                };
                let m = cached.measure(params);
                paint_row(&src, (params, &m), self.hscroll(), None).map
            }
            _ => {
                self.other_row(doc, &shape, what, t.row, StyleId::DEFAULT, &mut TopWins)
                    .map
            }
        }
    }

    fn lines_shown(&mut self, doc: &Doc<'_>, places: &[Top]) -> Range<u32> {
        match (places.first(), places.last()) {
            (Some(first), Some(last)) => {
                let end = self
                    .block_shape(doc, last.block)
                    .fold
                    .map_or(last.block, |f| f.last);
                first.block..end + 1
            }
            _ => self.top().block..self.top().block,
        }
    }

    /// Selections are sorted, so only locate heads within the visible text.
    fn cursors(&mut self, doc: &Doc<'_>, paint: &Paint<'_>, places: &[Top]) -> SmallVec<[CursorDraw; 1]> {
        let mut cursors = SmallVec::new();
        let (Some(&first), Some(&last)) = (places.first(), places.last()) else {
            return cursors;
        };
        let from = self.line_bounds(doc, first.block).start;
        let last_line = self
            .block_shape(doc, last.block)
            .fold
            .map_or(last.block, |f| f.last);
        // Heads on the last line's break (between a CR and its LF) are on that line too.
        let to = doc.break_end(self.line_bounds(doc, last_line).end);
        let sels = paint.sels.as_slice();
        let begin = sels.partition_point(|s| s.head < from);
        let end = sels.partition_point(|s| s.head < to);
        let params = self.layout_params();
        let right_px = (params.wrap == WrapMode::None).then(|| params.grid().col_x(params.text_cols));
        let left_col = self.hscroll();
        let on_row = paint.rows.cursor;
        if let Some(cursor) = on_row.and_then(|spot| self.row_cursor(doc, paint, places, spot)) {
            cursors.push(cursor);
        }
        for (i, sel) in sels.iter().enumerate().take(end).skip(begin) {
            if on_row.is_some() && i == paint.sels.primary_index() {
                continue;
            }
            let (at, col, (x, w)) = self.locate_px(doc, sel.head);
            let Some(row) = places.iter().position(|p| p.block == at.block && p.row == at.row) else {
                continue;
            };
            if right_px.is_some_and(|edge| col < left_col || x >= edge) {
                continue;
            }
            cursors.push(CursorDraw {
                row: u32_of(row),
                x,
                w,
                shape: paint.shape_of(i),
                style: paint.styles.cursor,
                primary: i == paint.sels.primary_index(),
            });
        }
        cursors
    }

    fn row_cursor(
        &mut self,
        doc: &Doc<'_>,
        paint: &Paint<'_>,
        places: &[Top],
        spot: RowSpot,
    ) -> Option<CursorDraw> {
        let index = places
            .iter()
            .position(|p| (p.block, p.row) == (spot.line, spot.row))?;
        let row = self.cursor_row(doc, spot.line, spot.row)?;
        let grid = self.layout_params().grid();
        let col = spot.col.min(row.reach);
        let under = row.text[cell_bytes(&row.text, &(col..col + 1))].to_owned();
        let cells = if under.is_empty() {
            1
        } else {
            u32::from(cluster_cells(&under).max(1))
        };
        let (x, w) = grid.span(row.indent + col, cells);
        Some(CursorDraw {
            row: u32_of(index),
            x,
            w,
            shape: paint.shape_of(paint.sels.primary_index()),
            style: paint.styles.cursor,
            primary: true,
        })
    }

    /// Reuse requires the hit map to match too, even when the pixels are identical.
    fn reuse(&self, rows: Vec<DisplayRow>) -> Vec<Arc<DisplayRow>> {
        let previous: FxHashMap<u64, &Arc<DisplayRow>> = self.shown().iter().map(|r| (r.hash, r)).collect();
        // A separate vector avoids keeping the much larger allocation for `DisplayRow`s alive in
        // every snapshot. `collect` can reuse that allocation for the pointers.
        let mut shared = Vec::with_capacity(rows.len());
        shared.extend(rows.into_iter().map(|row| match previous.get(&row.hash) {
            Some(old) if ***old == row => Arc::clone(old),
            _ => Arc::new(row),
        }));
        shared
    }
}

fn margin_runs(
    text: &mut String,
    margins: &dyn Margins,
    line: u32,
    (cols, grid): ([u32; 2], Advance),
    merge: &mut dyn StyleMerge,
) -> Option<Box<[Run]>> {
    let mut content = RowContent {
        text: mem::take(text),
        runs: Vec::new(),
        map: RowMap::default(),
        tall: None,
    };
    let sides = [
        (margins.left(line), 0, cols[0]),
        (margins.right(line), cols[0], cols[1]),
    ];
    for (margin, x, width) in sides {
        if let Some(margin) = margin {
            styled_runs(
                &mut content,
                &margin,
                (x, width),
                grid,
                StyleId::DEFAULT,
                merge,
                None,
            );
        }
    }
    *text = content.text;
    (!content.runs.is_empty()).then(|| content.runs.into_boxed_slice())
}

#[cfg(test)]
mod tests {
    use ned_base::{BufferId, Version};
    use ned_display::HitTarget;
    use ned_text::{RegionState, Selection, Text};

    use super::*;
    use crate::params::LayoutParams;

    struct Tagged;

    impl StyleMerge for Tagged {
        fn merge(&mut self, under: StyleId, over: StyleId) -> StyleId {
            StyleId(under.0 * 100 + over.0)
        }
    }

    fn view(cols: u32, rows: u32, wrap: WrapMode) -> ViewLayout {
        let mut v = ViewLayout::new(LayoutParams {
            text_cols: cols,
            wrap,
            ..LayoutParams::default()
        });
        v.set_rows(rows);
        v
    }

    fn runs(row: &DisplayRow) -> Vec<(String, u32)> {
        row.runs
            .iter()
            .map(|r| (row.run_text(r).to_owned(), r.style.0))
            .collect()
    }

    const GUIDES: GuideStyles = GuideStyles {
        guide: StyleId(8),
        active: StyleId(9),
    };

    #[test]
    fn guides_read_a_long_line_whose_scan_ends_inside_a_character() {
        // The 512th byte of the comment line falls inside an `é` (two bytes).
        let source = format!("int x;\n// {}{}\n    y;\n", "x".repeat(508), "é".repeat(50));
        let text = Text::from(source.as_str());
        let doc = Doc::new(BufferId::default(), &text, Version(1));
        let sels = SelectionSet::new(0);
        let mut merge = Tagged;
        let mut paint = Paint::new(&sels, &mut merge).guides(GUIDES, 4);
        let built = view(80, 6, WrapMode::None).build(&doc, &mut paint);
        let guides: Vec<_> = built
            .rows
            .iter()
            .map(|r| r.guides.as_deref().map(<[_]>::len))
            .collect();
        assert_eq!(guides[..3], [None, None, Some(1)]);
    }

    #[test]
    fn columns_lie_on_the_true_advance_snapped_to_whole_pixels() {
        let grid = Advance::new(8.4).expect("positive");
        let text = Text::from("ab cdefgh ij klmnop\n");
        let doc = Doc::new(BufferId::default(), &text, Version(1));
        let sels = SelectionSet::new(4);
        let mut merge = Tagged;
        let mut paint = Paint::new(&sels, &mut merge);
        let mut v = ViewLayout::new(LayoutParams {
            text_cols: 10,
            wrap: WrapMode::Word,
            advance: Some(grid),
            ..LayoutParams::default()
        });
        v.set_rows(3);
        let built = v.build(&doc, &mut paint);
        assert_eq!(built.rows[0].run_text(&built.rows[0].runs[0]), "ab cdefgh ");
        for row in &built.rows[..2] {
            for run in row.runs.iter() {
                let col = grid.col_at(run.x);
                assert_eq!(
                    (run.x, run.w),
                    grid.span(col, u32::from(run.cells)),
                    "a run spans its columns' snapped edges"
                );
            }
        }
        let cursor = built.cursors.iter().find(|c| c.primary).expect("point is shown");
        assert_eq!((cursor.x, cursor.w), (34, 8), "column 4 from 33.6 px to 42");
        let map = &built.rows[0].map;
        for col in 0..10 {
            let (left, width) = grid.span(col, 1);
            let want = HitTarget::Pos(col as usize);
            assert_eq!(map.target_at(left), want, "the left edge of column {col}");
            assert_eq!(
                map.target_at(left + width - 1),
                want,
                "the right edge of column {col}"
            );
        }
        assert_eq!(v.locate(&doc, 7).1, 7, "a position's column back from its pixels");
    }

    #[test]
    fn regions_highlights_and_cursors() {
        let text = Text::from("hello world\nsecond line\n");
        let doc = Doc::new(BufferId::default(), &text, Version(1));
        let mut sels = SelectionSet::new(0);
        sels.set(
            0,
            Selection {
                head: 2,
                mark: Some(14),
                goal: None,
            },
        );
        sels.add(Selection::at(20));
        sels.set_region(RegionState::Active);
        let spans = [StyleSpan {
            range: 0..5,
            style: StyleId(3),
            colors: LiteralColors::default(),
        }];
        let styles = PaintStyles {
            region: Some(StyleId(7)),
            cursor: StyleId(5),
            ..PaintStyles::default()
        };
        let mut merge = Tagged;
        let mut paint = Paint::new(&sels, &mut merge)
            .highlights(&spans)
            .styles(styles)
            .cursor(CursorShape::Bar(2));
        let mut v = view(20, 4, WrapMode::Char);
        let built = v.build(&doc, &mut paint);
        let row0 = &built.rows[0];
        assert_eq!(
            runs(row0),
            [("he".into(), 3), ("llo".into(), 307), (" world".into(), 7)]
        );
        assert_eq!(row0.extend, Some(StyleId(7)), "the region covers the line break");
        assert_eq!(runs(&built.rows[1]), [("se".into(), 7), ("cond line".into(), 0)]);
        assert_eq!(built.rows[1].extend, None);
        let cursors: Vec<_> = built
            .cursors
            .iter()
            .map(|c| (c.row, c.x, c.shape, c.primary))
            .collect();
        assert_eq!(
            cursors,
            [
                (0, 16, CursorShape::Bar(2), true),
                (1, 64, CursorShape::Bar(1), false)
            ]
        );
        assert!(built.cursors.iter().all(|c| c.style == StyleId(5)));
        assert_eq!(built.lines, 0..3, "with the empty line after the final newline");
    }

    #[test]
    fn a_rectangular_region_paints_its_rectangle_only() {
        let text = Text::from("hello world\nab\nsecond line\n");
        let doc = Doc::new(BufferId::default(), &text, Version(1));
        let mut sels = SelectionSet::new(0);
        sels.set(
            0,
            Selection {
                head: 19,
                mark: Some(1),
                goal: None,
            },
        );
        sels.set_region(RegionState::Active);
        sels.set_rect(true);
        let styles = PaintStyles {
            region: Some(StyleId(7)),
            ..PaintStyles::default()
        };
        let mut merge = Tagged;
        let mut paint = Paint::new(&sels, &mut merge).styles(styles);
        let mut v = view(20, 4, WrapMode::Char);
        let built = v.build(&doc, &mut paint);
        assert_eq!(
            runs(&built.rows[0]),
            [("h".into(), 0), ("ell".into(), 7), ("o world".into(), 0)]
        );
        assert_eq!(built.rows[0].extend, None, "a rectangle's row is not extended");
        assert_eq!(
            runs(&built.rows[1]),
            [("a".into(), 0), ("b".into(), 7)],
            "a short line: what it has of the columns"
        );
        assert_eq!(
            runs(&built.rows[2]),
            [("s".into(), 0), ("eco".into(), 7), ("nd line".into(), 0)]
        );
        sels.set_rect(false);
        let mut paint = Paint::new(&sels, &mut merge).styles(styles);
        let linear = v.build(&doc, &mut paint);
        assert_eq!(
            runs(&linear.rows[1]),
            [("ab".into(), 7)],
            "a plain region covers the line"
        );
    }

    #[test]
    fn builds_and_edits_find_a_long_line_only_as_far_as_they_show() {
        let unit = "日本語 abc\te\u{301}x ";
        let line = unit.repeat(1_200_000 / unit.len());
        let text = Text::from(format!("{line}\nend\n").as_str());
        let mut store = ned_text::DecorStore::new();
        let end = text.line_range(1).end;
        store.add(
            ned_base::NamespaceId(1),
            ned_text::Decoration {
                range: end..end,
                kind: DecorKind::Eol {
                    text: ned_text::StyledText::plain("note", None),
                    style: ned_text::EolStyle::Trailing { gap: 1 },
                },
                priority: 0,
                scope: ned_text::DecorScope::Buffer,
                gravity: (ned_text::Gravity::Left, ned_text::Gravity::Right),
                evaporate: false,
                data: None,
            },
        );
        let source = crate::view::StoreDecor::doc(&store, None);
        for decorated in [false, true] {
            let mut v = view(80, 30, WrapMode::Char);
            let mut text = text.clone();
            for edit in 0..3 {
                let doc = Doc::new(BufferId::default(), &text, Version(1));
                let doc = if decorated { doc.decorations(&source) } else { doc };
                let mut merge = TopWins;
                let sels = SelectionSet::new(0);
                let built = v.build(&doc, &mut Paint::new(&sels, &mut merge));
                assert_eq!(built.cursors.len(), 1);
                let found = v.line_cache().long_found();
                assert!(
                    found.iter().all(|&(rows, done)| !done && rows <= 2 * 64),
                    "decorated {decorated}, edit {edit}: {found:?}"
                );
                let at = text.rope().char_to_byte(text.rope().byte_to_char(600_000 + edit));
                let mut b = ned_text::ChangeSet::builder(text.len());
                b.insert(at, "x");
                b.build().apply(&mut text);
            }
        }
    }
}
