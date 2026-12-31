// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Paint terminal viewports from a shared copy. `TermSource::extract` consumes dirty rows,
//! so refresh once per UI frame before preparing any window.

use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Instant;

use ned_display::{
    Advance, CellFlags, CellRange, CursorShape, Extracted, FrameSnap, RectPx, Rgba, StyleTable, TermCell,
    TermCursor, TermHandle, TermOverlay, TermRows, TermState, TermView, ViewContent,
};
use rustc_hash::FxHasher;

use crate::atlas::AtlasFull;
use crate::font::FontStyle;
use crate::glyph::GlyphKey;
use crate::paint::{Painter, Pen, RunPens, to_i32, width_between};
use crate::quad::Quad;

pub(crate) struct TermGrid {
    /// A weak reference reserves the source address for identity checks without keeping the terminal alive.
    source: std::sync::Weak<dyn ned_display::TermSource>,
    rows: TermRows,
    /// Per row: bumped by every extraction that rewrote it.
    versions: Vec<u64>,
    /// The copy is not whole yet: the next extraction asks for every row.
    partial: bool,
    shown: bool,
    missed: bool,
}

#[derive(Default)]
pub struct TermCopies {
    grids: Vec<TermGrid>,
    next: u64,
    beside: bool,
    missed: bool,
}

impl std::fmt::Debug for TermCopies {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TermCopies")
            .field("terminals", &self.grids.len())
            .finish_non_exhaustive()
    }
}

impl TermCopies {
    pub fn new() -> TermCopies {
        TermCopies::default()
    }

    /// Screenshots copy whole terminals without consuming the windows' dirty rows.
    pub fn beside_windows() -> TermCopies {
        TermCopies {
            beside: true,
            ..TermCopies::default()
        }
    }

    /// A busy terminal lock left rows to extract on a later frame.
    pub fn missed(&self) -> bool {
        self.missed
    }

    pub fn missed_by(&self, term: &TermHandle) -> bool {
        self.grid(term).is_some_and(|grid| grid.missed)
    }

    /// Pass all windows together. Terminals absent from these frames lose their copies.
    /// A held repaint or busy lock leaves the previous rows in place. A resize supplies every row.
    pub fn refresh<'f>(&mut self, frames: impl IntoIterator<Item = &'f FrameSnap>, now: Instant) {
        for grid in &mut self.grids {
            grid.shown = false;
        }
        self.missed = false;
        for frame in frames {
            for view in &frame.views {
                if let ViewContent::Terminal(term) = &view.content {
                    self.extract(&term.term, now);
                }
            }
            for float in &frame.floats {
                if let Some((term, _)) = &float.terminal {
                    self.extract(&term.term, now);
                }
            }
        }
        self.grids.retain(|grid| grid.shown);
    }

    fn extract(&mut self, term: &TermHandle, now: Instant) {
        let index = match self.grids.iter().position(|g| g.is_source(term)) {
            Some(index) => index,
            None => {
                self.grids.push(TermGrid {
                    source: Arc::downgrade(term),
                    rows: TermRows::default(),
                    versions: Vec::new(),
                    partial: true,
                    shown: false,
                    missed: false,
                });
                self.grids.len() - 1
            }
        };
        let grid = &mut self.grids[index];
        if grid.shown {
            // The first view already handled this terminal, even if extraction had to wait.
            return;
        }
        grid.shown = true;
        grid.missed = false;
        if term.redraw_deadline().is_some_and(|until| until > now) {
            return;
        }
        if self.beside {
            if !term.copy(&mut grid.rows) {
                return;
            }
        } else {
            match term.extract(&mut grid.rows, grid.partial) {
                Extracted::Rows => {}
                Extracted::Same => return,
                Extracted::Busy => {
                    (grid.missed, self.missed) = (true, true);
                    return;
                }
            }
        }
        grid.partial = false;
        grid.versions.resize(usize::from(grid.rows.rows), 0);
        for (dirty, version) in grid.rows.dirty.iter_mut().zip(&mut grid.versions) {
            if std::mem::take(dirty) {
                self.next += 1;
                *version = self.next;
            }
        }
    }

    /// The last complete grid and the first row painted in this pane.
    pub fn view_rows(&self, view: &TermView) -> Option<(&TermRows, u16)> {
        let grid = self.complete(&view.term)?;
        Some((&grid.rows, grid.row_index(view, 0)))
    }

    pub fn cursor(&self, term: &TermHandle) -> Option<TermCursor> {
        self.complete(term).map(|grid| grid.rows.cursor)
    }

    fn complete(&self, term: &TermHandle) -> Option<&TermGrid> {
        self.grid(term).filter(|grid| !grid.partial)
    }

    pub(crate) fn grid(&self, term: &TermHandle) -> Option<&TermGrid> {
        self.grids.iter().find(|g| g.is_source(term))
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct TermRowPlace<'f> {
    /// The row in the extracted grid, including any preview offset.
    pub y: u16,
    /// The view and the extracted grid can differ in size during a resize.
    pub cols: u16,
    pub rows: u16,
    pub origin: (i32, i32),
    /// The grid's cell size, the width rounded.
    pub cell: (u16, u16),
    pub grid: Advance,
    /// The baseline from the row's top.
    pub baseline: u16,
    /// The overlay supplies the cursor in copy state and after exit.
    pub state: TermState,
    pub selected: bool,
    pub overlay: &'f TermOverlay,
    pub clear: Rgba,
}

#[derive(Default)]
pub(crate) struct TermScratch {
    /// Each cell's foreground and background.
    colors: Vec<(Rgba, Rgba)>,
    bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RowCursor {
    shape: CursorShape,
    col: usize,
    cells: u16,
    color: Rgba,
}

impl TermGrid {
    fn is_source(&self, term: &TermHandle) -> bool {
        std::ptr::addr_eq(self.source.as_ptr(), Arc::as_ptr(term))
    }

    pub(crate) fn row_index(&self, term: &TermView, y: u16) -> u16 {
        if term.preview {
            self.rows.preview_top(term.rows).saturating_add(y)
        } else {
            y
        }
    }

    pub fn signature(&self, place: &TermRowPlace<'_>) -> u64 {
        let mut h = FxHasher::default();
        let y = place.y;
        (
            self.source.as_ptr().cast::<()>(),
            y,
            self.versions.get(usize::from(y)),
            place.cols,
        )
            .hash(&mut h);
        let look = (place.origin, place.cell, place.grid, place.baseline, place.clear);
        (look, place.state, place.selected).hash(&mut h);
        (self.rows.default_fg, self.rows.default_bg).hash(&mut h);
        self.visible_cursor(place).hash(&mut h);
        for mark in place
            .overlay
            .marks
            .iter()
            .filter(|(range, _)| covers_row(range, y))
        {
            mark.hash(&mut h);
        }
        h.finish()
    }

    pub fn paint(
        &self,
        painter: &mut Painter<'_>,
        place: &TermRowPlace<'_>,
        styles: &StyleTable,
        scratch: &mut TermScratch,
        edges: Option<RectPx>,
    ) -> Result<(), AtlasFull> {
        let row = self.rows.row(place.y);
        let cells = &row[..row.len().min(usize::from(place.cols))];
        if cells.is_empty() {
            return Ok(());
        }
        let TermScratch { colors, bytes } = scratch;
        cell_colors(cells, place, styles, colors);
        let cell_h = u32::from(place.cell.1);
        let top = place.origin.1;
        let last = place.y + 1 == self.rows.rows.min(place.rows);
        backgrounds(painter, cells, colors, place, edges, last);
        let cursor = self.cursor(place, cells);
        if let Some(cursor) = cursor.filter(|c| c.shape == CursorShape::Box) {
            let (left, width) = cursor_box(place, &cursor);
            painter.box_cursor((left, left.saturating_add(to_i32(width))), self.rows.default_bg);
            painter.box_fill(Quad::rect(left, top, width, cell_h, cursor.color));
        }
        self.glyphs(painter, cells, colors, place, bytes)?;
        lines(painter, cells, colors, place);
        if let Some(cursor) = cursor.filter(|c| c.shape != CursorShape::Box) {
            let (left, width) = cursor_box(place, &cursor);
            painter.cursor(cursor.shape, (left, top, width, cell_h), cursor.color);
        }
        Ok(())
    }

    fn glyphs(
        &self,
        painter: &mut Painter<'_>,
        cells: &[TermCell],
        colors: &[(Rgba, Rgba)],
        place: &TermRowPlace<'_>,
        bytes: &mut Vec<u8>,
    ) -> Result<(), AtlasFull> {
        let clusters = self
            .rows
            .clusters
            .get(usize::from(place.y))
            .map_or(&[][..], Vec::as_slice);
        let mut next_cluster = 0;
        let px = painter.metrics.px;
        let pen = |cell: &TermCell, color: Rgba| Pen {
            style: font_style(cell.flags).into(),
            px,
            size: GlyphKey::size_of(px),
            baseline: place.origin.1.saturating_add(i32::from(place.baseline)),
            color,
            top: place.origin.1,
            height: u32::from(place.cell.1),
            graph: false,
            icon: None,
        };
        let mut col = 0;
        while col < cells.len() {
            let cell = &cells[col];
            if is_ascii(cell) {
                let (face, fg) = (cell.flags & FACE, colors[col].0);
                let start = col;
                bytes.clear();
                while let Some(cell) = cells.get(col)
                    && is_ascii(cell)
                    && cell.flags & FACE == face
                    && colors[col].0 == fg
                {
                    let visible = !cell.flags.contains(CellFlags::INVISIBLE);
                    bytes.push(if visible { cell.ch as u8 } else { b' ' });
                    col += 1;
                }
                if place.grid.is_whole() {
                    painter.ascii_run(bytes, |i| x_of(place, start + i), pen(cell, fg))?;
                } else {
                    let pens = RunPens::columns(place.origin.0, place.grid);
                    painter.ascii_run_at(bytes, pens, start, pen(cell, fg))?;
                }
                continue;
            }
            let clipped_wide = cell.flags.contains(CellFlags::WIDE)
                && col + 1 == cells.len()
                && cells.len() < usize::from(self.rows.cols);
            if !clipped_wide
                && !cell.flags.intersects(CellFlags::SPACER | CellFlags::INVISIBLE)
                && (cell.ch != ' ' || cell.flags.contains(CellFlags::CLUSTER))
            {
                let x = pen_x(place, col);
                let cells_wide = if cell.flags.contains(CellFlags::WIDE) {
                    2
                } else {
                    1
                };
                let width = x_of(place, col + cells_wide) - x_of(place, col);
                let pen = pen(cell, colors[col].0);
                let cluster = if cell.flags.contains(CellFlags::CLUSTER) {
                    // Clusters come by column: walk them along with the cells.
                    while clusters
                        .get(next_cluster)
                        .is_some_and(|(c, _)| usize::from(*c) < col)
                    {
                        next_cluster += 1;
                    }
                    clusters
                        .get(next_cluster)
                        .filter(|(c, _)| usize::from(*c) == col)
                        .map(|(_, text)| &**text)
                } else {
                    None
                };
                match cluster {
                    Some(text) => painter.cluster(text, x, width, pen)?,
                    None => painter.cluster(cell.ch.encode_utf8(&mut [0; 4]), x, width, pen)?,
                }
            }
            col += 1;
        }
        Ok(())
    }

    fn visible_cursor(&self, place: &TermRowPlace<'_>) -> Option<TermCursor> {
        match place.state {
            TermState::Copy | TermState::Exited => place.overlay.cursor,
            TermState::Char | TermState::Passthrough => Some(self.rows.cursor),
        }
        .filter(|c| {
            c.visible
                && c.shape != CursorShape::Hidden
                && c.row == place.y
                && c.col < place.cols.min(self.rows.cols)
        })
    }

    /// The program sets shape via DECSCUSR and colour via OSC 12. The overlay uses the cursor face.
    fn cursor(&self, place: &TermRowPlace<'_>, cells: &[TermCell]) -> Option<RowCursor> {
        let cursor = self.visible_cursor(place)?;

        let shape = match cursor.shape {
            _ if !place.selected => CursorShape::Hollow,
            shape => shape,
        };
        let color = cursor.color.unwrap_or(self.rows.default_fg);
        let mut cursor = row_cursor(TermCursor { shape, ..cursor }, cells, color);
        cursor.cells = cursor
            .cells
            .min(u16::try_from(cells.len() - cursor.col).unwrap_or(u16::MAX));
        Some(cursor)
    }
}

const FACE: CellFlags = CellFlags::BOLD.union(CellFlags::ITALIC);

fn font_style(flags: CellFlags) -> FontStyle {
    let weight = if flags.contains(CellFlags::BOLD) { 700 } else { 400 };
    FontStyle::of(weight, flags.contains(CellFlags::ITALIC))
}

fn is_ascii(cell: &TermCell) -> bool {
    (cell.ch.is_ascii_graphic() || cell.ch == ' ')
        && !cell
            .flags
            .intersects(CellFlags::WIDE | CellFlags::SPACER | CellFlags::CLUSTER)
}

fn x_of(place: &TermRowPlace<'_>, col: usize) -> i32 {
    let col = u32::try_from(col).unwrap_or(u32::MAX);
    place.origin.0.saturating_add(to_i32(place.grid.col_x(col)))
}

fn pen_x(place: &TermRowPlace<'_>, col: usize) -> f32 {
    let col = u32::try_from(col).unwrap_or(u32::MAX);
    (f64::from(place.origin.0) + place.grid.pen(col)) as f32
}

/// On either half of a wide character the cursor spans both cells.
fn row_cursor(cursor: TermCursor, cells: &[TermCell], color: Rgba) -> RowCursor {
    let flags = |col: usize| cells.get(col).map_or(CellFlags::empty(), |c| c.flags);
    let mut col = usize::from(cursor.col);
    if col > 0 && flags(col).contains(CellFlags::SPACER) {
        col -= 1;
    }
    let cells = if flags(col).contains(CellFlags::WIDE) {
        2
    } else {
        1
    };
    RowCursor {
        shape: cursor.shape,
        col,
        cells,
        color,
    }
}

fn cursor_box(place: &TermRowPlace<'_>, cursor: &RowCursor) -> (i32, u32) {
    let left = x_of(place, cursor.col);
    let right = x_of(place, cursor.col + usize::from(cursor.cells));
    (left, u32::try_from(right - left).unwrap_or(0))
}

fn covers_row(range: &CellRange, y: u16) -> bool {
    range.start.0 <= y && (y < range.end.0 || (y == range.end.0 && range.end.1 > 0))
}

fn covers(range: &CellRange, y: u16, col: u16) -> bool {
    (y, col) >= range.start && (y, col) < range.end
}

/// The last covering mark wins. A default foreground preserves the program's colours
/// so the region can highlight text without recolouring it.
fn cell_colors(
    cells: &[TermCell],
    place: &TermRowPlace<'_>,
    styles: &StyleTable,
    out: &mut Vec<(Rgba, Rgba)>,
) {
    let default_fg = styles.default_style().fg;
    let marks = &place.overlay.marks;
    let marked = marks.iter().any(|(range, _)| covers_row(range, place.y));
    out.clear();
    out.extend(cells.iter().enumerate().map(|(col, cell)| {
        let mut fg = if cell.flags.contains(CellFlags::DIM) {
            halfway(cell.fg, cell.bg)
        } else {
            cell.fg
        };
        let mut bg = cell.bg;
        let col = u16::try_from(col).unwrap_or(u16::MAX);
        if marked && let Some((_, style)) = marks.iter().rev().find(|(range, _)| covers(range, place.y, col))
        {
            let style = styles.get(*style);
            bg = style.bg.unwrap_or(bg);
            if style.fg != default_fg {
                fg = style.fg;
            }
        }
        (fg, bg)
    }));
}

fn halfway(a: Rgba, b: Rgba) -> Rgba {
    let mid = |x: u8, y: u8| ((u16::from(x) + u16::from(y)) / 2) as u8;
    Rgba {
        r: mid(a.r, b.r),
        g: mid(a.g, b.g),
        b: mid(a.b, b.b),
        a: a.a,
    }
}

/// Extend the program's backgrounds into the padding. A copy mark can span several different
/// backgrounds, so at the edges a run must agree on both the grid and padding colours.
fn backgrounds(
    painter: &mut Painter<'_>,
    cells: &[TermCell],
    colors: &[(Rgba, Rgba)],
    place: &TermRowPlace<'_>,
    edges: Option<RectPx>,
    last: bool,
) {
    let row_top = place.origin.1;
    let row_bottom = row_top.saturating_add(i32::from(place.cell.1));
    let (mut top, mut bottom) = (row_top, row_bottom);
    if let Some(edges) = edges {
        if place.y == 0 {
            top = edges.y;
        }
        if last {
            bottom = edges.bottom();
        }
    }
    let vertical = top < row_top || bottom > row_bottom;
    let marked = edges.is_some() && !place.overlay.marks.is_empty();
    let colors_at = |col: usize| {
        let bg = colors[col].1;
        let padding = if marked && (vertical || col == 0 || col + 1 == cells.len()) {
            cells[col].bg
        } else {
            bg
        };
        Some((bg, padding))
    };
    let mut fill = |left, right, top, bottom, bg| {
        if left < right && top < bottom && bg != place.clear {
            let quad = Quad::rect(
                left,
                top,
                width_between(left, right),
                width_between(top, bottom),
                bg,
            );
            painter.quads.bg.push(quad);
        }
    };
    for (start, end, (bg, padding)) in runs(cells.len(), colors_at) {
        if bg == place.clear && padding == place.clear {
            continue;
        }
        let (x0, x1) = (x_of(place, start), x_of(place, end));
        let left = edges.filter(|_| start == 0).map_or(x0, |e| e.x);
        let right = edges.filter(|_| end == cells.len()).map_or(x1, |e| e.right());
        if bg == padding {
            fill(left, right, top, bottom, bg);
        } else {
            fill(x0, x1.min(right), row_top, row_bottom, bg);
            fill(left, right, top, row_top, padding);
            fill(left, right, row_bottom, bottom, padding);
            fill(left, x0, row_top, row_bottom, padding);
            fill(x1, right, row_top, row_bottom, padding);
        }
    }
}

fn lines(painter: &mut Painter<'_>, cells: &[TermCell], colors: &[(Rgba, Rgba)], place: &TermRowPlace<'_>) {
    let m = painter.metrics;
    let stroke = u32::from(m.stroke);
    let baseline = place.origin.1.saturating_add(i32::from(place.baseline));
    let underline = baseline.saturating_add(i32::from(m.underline));
    let strike = baseline.saturating_sub(i32::from(m.strike));
    for (flag, y) in [(CellFlags::UNDERLINE, underline), (CellFlags::STRIKE, strike)] {
        let color = |col: usize| cells[col].flags.contains(flag).then_some(colors[col].0);
        for (start, end, fg) in runs(cells.len(), color) {
            let (left, right) = (x_of(place, start), x_of(place, end));
            let w = u32::try_from(right - left).unwrap_or(0);
            painter.quads.fg.push(Quad::rect(left, y, w, stroke, fg));
        }
    }
}

fn runs<T: Copy + Eq>(
    len: usize,
    color: impl Fn(usize) -> Option<T>,
) -> impl Iterator<Item = (usize, usize, T)> {
    let mut col = 0;
    std::iter::from_fn(move || {
        while col < len {
            let start = col;
            let Some(c) = color(col) else {
                col += 1;
                continue;
            };
            while col < len && color(col) == Some(c) {
                col += 1;
            }
            return Some((start, col, c));
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use ned_display::{KeyInput, TermSource};

    use super::*;

    struct Fake {
        rows: Mutex<TermRows>,
        hold: Mutex<Option<Instant>>,
        extracted: Mutex<u32>,
        busy: AtomicBool,
    }

    impl TermSource for Fake {
        fn extract(&self, out: &mut TermRows, full: bool) -> Extracted {
            if self.busy.load(Ordering::Relaxed) {
                return Extracted::Busy;
            }
            let mut rows = self.rows.lock().expect("not poisoned");
            *self.extracted.lock().expect("not poisoned") += 1;
            let changed = full || rows.dirty.iter().any(|d| *d);
            if changed {
                let dirty: Vec<bool> = rows.dirty.iter().map(|d| *d || full).collect();
                *out = rows.clone();
                out.dirty = dirty;
                rows.dirty.iter_mut().for_each(|d| *d = false);
            }
            if changed { Extracted::Rows } else { Extracted::Same }
        }
        fn redraw_deadline(&self) -> Option<Instant> {
            *self.hold.lock().expect("not poisoned")
        }
        fn send_key(&self, _: &KeyInput) -> bool {
            false
        }
        fn send_text(&self, _: &str) {}
    }

    fn fake(hold: Option<Instant>) -> Arc<Fake> {
        let mut rows = TermRows::default();
        rows.resize(4, 3);
        rows.dirty.iter_mut().for_each(|d| *d = false);
        Arc::new(Fake {
            rows: Mutex::new(rows),
            hold: Mutex::new(hold),
            extracted: Mutex::new(0),
            busy: AtomicBool::new(false),
        })
    }

    fn refresh(copies: &mut TermCopies, term: &TermHandle, now: Instant) {
        copies.grids.iter_mut().for_each(|g| g.shown = false);
        copies.missed = false;
        copies.extract(term, now);
    }

    fn versions(copies: &TermCopies, term: &TermHandle) -> Vec<u64> {
        copies.grid(term).expect("refreshed").versions.clone()
    }

    #[test]
    fn a_copy_reserves_the_identity_without_keeping_the_terminal_alive() {
        let term: TermHandle = fake(None);
        let source = Arc::downgrade(&term);
        let mut copies = TermCopies::new();
        refresh(&mut copies, &term, Instant::now());
        assert!(Arc::weak_count(&term) >= 2);
        drop(term);
        assert!(source.upgrade().is_none());
    }

    #[test]
    fn a_resize_keeps_the_old_rows_until_the_new_size_is_extracted() {
        let source = fake(None);
        let term: TermHandle = source.clone();
        let mut copies = TermCopies::new();
        source.rows.lock().expect("not poisoned").row_mut(0)[0].ch = 'h';
        refresh(&mut copies, &term, Instant::now());
        let before = versions(&copies, &term);
        {
            let mut rows = source.rows.lock().expect("not poisoned");
            rows.resize(5, 3);
            rows.row_mut(0)[0].ch = 'H';
        }
        source.busy.store(true, Ordering::Relaxed);
        refresh(&mut copies, &term, Instant::now());
        let grid = copies.grid(&term).expect("kept");
        assert_eq!(
            (grid.rows.cols, grid.rows.row(0)[0].ch),
            (4, 'h'),
            "a busy lock leaves the rows extracted last"
        );
        assert_eq!(versions(&copies, &term), before, "nothing to redraw");
        source.busy.store(false, Ordering::Relaxed);
        refresh(&mut copies, &term, Instant::now());
        let grid = copies.grid(&term).expect("kept");
        assert_eq!((grid.rows.cols, grid.rows.row(0)[0].ch), (5, 'H'));
        assert!(
            grid.versions.iter().zip(&before).all(|(new, old)| new > old),
            "every row of the new size is drawn"
        );
    }

    #[test]
    fn synchronized_output_holds_extraction_for_a_while() {
        let now = Instant::now();
        let until = now + std::time::Duration::from_millis(150);
        let source = fake(Some(until));
        let term: TermHandle = source.clone();
        let mut copies = TermCopies::new();
        refresh(&mut copies, &term, now);
        let extracted = || *source.extracted.lock().expect("not poisoned");
        assert_eq!(extracted(), 0, "a first extraction also respects the hold");
        assert!(copies.cursor(&term).is_none());
        refresh(&mut copies, &term, now);
        assert_eq!(extracted(), 0, "a resize cannot expose the partial repaint");
        refresh(&mut copies, &term, until);
        assert_eq!(extracted(), 1);
        assert!(copies.cursor(&term).is_some());

        let next = until + std::time::Duration::from_millis(150);
        *source.hold.lock().expect("not poisoned") = Some(next);
        source.rows.lock().expect("not poisoned").dirty[0] = true;
        refresh(&mut copies, &term, until + std::time::Duration::from_millis(100));
        assert_eq!(extracted(), 1, "the previous frame stays visible");
        refresh(&mut copies, &term, next);
        assert_eq!(extracted(), 2, "held no longer");
    }

    #[test]
    fn cursors_on_wide_characters_cover_both_cells() {
        let wide = TermCell {
            flags: CellFlags::WIDE,
            ..TermCell::default()
        };
        let spacer = TermCell {
            flags: CellFlags::SPACER,
            ..TermCell::default()
        };
        let cells = [TermCell::default(), wide, spacer, TermCell::default()];
        let cursor = |col| TermCursor {
            col,
            ..TermCursor::default()
        };
        let black = Rgba::rgb(0, 0, 0);
        let at = |col| {
            let c = row_cursor(cursor(col), &cells, black);
            (c.col, c.cells)
        };
        assert_eq!(at(0), (0, 1));
        assert_eq!(at(1), (1, 2), "on the wide character");
        assert_eq!(at(2), (1, 2), "on its spacer");
        assert_eq!(at(3), (3, 1));
        assert_eq!(at(9), (9, 1), "beyond the cells");
    }
}
