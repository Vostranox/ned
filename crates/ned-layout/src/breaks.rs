// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Row breaks use line-relative offsets so cached rows stay valid when a line moves.
//! Widths are in cells, or in [`SUBCELLS`]ths of a cell for mixed sizes and measured prose.

use std::sync::Arc;

use smallvec::SmallVec;

use ned_display::Advance;
#[cfg(doc)]
use ned_display::metrics::ProseMetrics;

use crate::conv::u32_of;
use crate::elements::{Elem, ElemKind, SizedText};
use crate::params::{LayoutParams, WrapMode};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct RowSpan {
    pub first_elem: u32,
    /// The line-relative byte of the row's first buffer position.
    pub start: u32,
    /// Units of a TAB that continues from the previous row.
    pub lead: u32,
    /// The logical x (units from the line start) at the row start.
    pub start_lx: u64,
    /// A lone over-wide element counts as a full row but keeps its width when placed.
    pub cells: u32,
}

impl RowSpan {
    pub(crate) fn first_lx(&self) -> u64 {
        RowState::of(self).first_lx()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Unit {
    #[default]
    Cell,
    /// [`SUBCELLS`]ths of a cell for text of another size or measured prose.
    Fine,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineLayout {
    /// The rows, at least one.
    pub rows: SmallVec<[RowSpan; 2]>,
    pub total_cells: u64,
    /// The line's length in bytes.
    pub len: u32,
    pub unit: Unit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Placed {
    pub index: u32,
    /// Its x in units from the row start (in truncated lines, from the line start).
    pub x: u64,
    /// Its width in units on this row (the part of a split TAB that fits).
    pub w: u32,
}

impl Placed {
    pub(crate) fn end(&self) -> u64 {
        self.x + u64::from(self.w)
    }

    /// Shift truncated lines into the viewport before narrowing `x` to `u32`.
    pub(crate) fn row_x(&self) -> u32 {
        self.x as u32
    }
}

/// State for resuming a break at a row boundary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct RowState {
    pub first_elem: u32,
    pub start: u32,
    /// Remaining width of a split TAB. `first_elem` already points past it.
    pub lead: u32,
    pub start_lx: u64,
}

impl RowState {
    pub fn of(span: &RowSpan) -> Self {
        Self {
            first_elem: span.first_elem,
            start: span.start,
            lead: span.lead,
            start_lx: span.start_lx,
        }
    }

    pub(crate) fn first_lx(&self) -> u64 {
        self.start_lx + u64::from(self.lead)
    }
}

/// Use the same units for both arguments, whether cells, subcells or pixels.
pub fn tab_cells(lx: u64, tab_width: u32) -> u32 {
    let tab = tab_width.max(1);
    tab - (lx % u64::from(tab)) as u32
}

/// A power of two keeps default-size columns exact while limiting rounding error
/// for other sizes to half a subcell per advance.
pub const SUBCELLS: u32 = 2048;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Measure {
    unit: Unit,
    cols: u32,
    tab: u32,
    /// Cap wrapped TABs at one row so a large tab width cannot fill rows of its own.
    /// Truncated lines keep their tab stops.
    tab_cap: u32,
    grid: Advance,
    to_px: ToPx,
    /// Subcells per size class, default first. Empty in cell units.
    advances: SmallVec<[u32; 6]>,
    wrap: WrapMode,
    prose: Option<ProseWidths>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToPx {
    WholeCells(u32),
    Columns,
    WholeFine(u32),
    Fine,
}

impl ToPx {
    /// The widest whole advance multiplied as integers: its products with any `u32` fit in an `f64`'s
    /// mantissa, so the float path rounds them to the same pixels.
    const WHOLE_MAX: f32 = 65_535.0;

    fn of(unit: Unit, grid: Advance) -> ToPx {
        let px = grid.px();
        let whole = (px.fract() == 0.0 && px <= Self::WHOLE_MAX).then_some(px as u32);
        match (unit, whole) {
            (Unit::Cell, Some(w)) => ToPx::WholeCells(w),
            (Unit::Cell, None) => ToPx::Columns,
            (Unit::Fine, Some(w)) => ToPx::WholeFine(w),
            (Unit::Fine, None) => ToPx::Fine,
        }
    }
}

/// Prose cluster advances sorted by line-relative start byte.
pub type ProseWidths = Arc<[ProseWidth]>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProseWidth {
    pub start: u32,
    /// Advance in subcells of the default cell.
    pub width: u32,
    /// Grid text follows, so this cluster extends to the next column edge.
    pub last: bool,
}

pub fn prose_widths(
    text: &str,
    elems: &[Elem],
    sized: &[SizedText],
    p: &LayoutParams,
) -> Option<ProseWidths> {
    let prose = p.sizes.prose.as_deref()?;
    if !elems.iter().any(|e| e.kind == ElemKind::Prose) {
        return None;
    }
    let per_px = f64::from(SUBCELLS) / f64::from(p.grid().px());
    let mut widths: Vec<ProseWidth> = Vec::new();
    let mut fixed = SmallVec::<[u32; 4]>::new();
    for span in sized {
        let Some(style) = span.prose else {
            fixed.push(span.start);
            continue;
        };
        let pct = p.sizes.prose_pct(span.pct);
        let first = elems.partition_point(|e| e.start < span.start);
        for e in elems[first..]
            .iter()
            .take_while(|e| e.start < span.end)
            .filter(|e| e.kind == ElemKind::Prose)
        {
            let Some(cluster) = text.get(e.start as usize..e.end as usize) else {
                continue;
            };
            let px = f64::from(prose.cluster(style, cluster, pct));
            widths.push(ProseWidth {
                start: e.start,
                width: ((px * per_px).round() as u32).max(1),
                last: false,
            });
        }
    }
    // A later span over an earlier one wins: the sort is stable, and of equal starts the last is kept.
    widths.sort_by_key(|w| w.start);
    widths.dedup_by(|later, earlier| {
        let same = later.start == earlier.start;
        if same {
            *earlier = *later;
        }
        same
    });
    // A fixed-width span within the same flow (inline code) starts where the prose ends.
    // Only a return to the surrounding grid needs alignment to a column.
    fixed.sort_unstable();
    for pair in elems.windows(2) {
        if pair[0].kind == ElemKind::Prose
            && pair[1].kind != ElemKind::Prose
            && fixed.binary_search(&pair[1].start).is_err()
            && let Ok(i) = widths.binary_search_by_key(&pair[0].start, |w| w.start)
        {
            widths[i].last = true;
        }
    }
    Some(widths.into())
}

impl Measure {
    pub fn new(p: &LayoutParams, unit: Unit) -> Self {
        let grid = p.grid();
        let cols = p.text_cols.max(1);
        let tab = p.tab_width.max(1);
        let tab_cap = if p.wrap == WrapMode::None { u32::MAX } else { cols };
        let sub = |advance: Advance| {
            let share = f64::from(advance.px()) / f64::from(grid.px());
            ((share * f64::from(SUBCELLS)).round() as u32).max(1)
        };
        match unit {
            Unit::Cell => Self {
                unit,
                cols,
                tab,
                tab_cap,
                grid,
                to_px: ToPx::of(unit, grid),
                advances: SmallVec::new(),
                wrap: p.wrap,
                prose: None,
            },
            Unit::Fine => {
                let mut advances: SmallVec<[u32; 6]> = SmallVec::new();
                advances.push(SUBCELLS);
                advances.extend(p.sizes.classes.iter().map(|m| sub(m.grid())));
                Self {
                    unit,
                    cols: cols.saturating_mul(SUBCELLS),
                    tab: tab.saturating_mul(SUBCELLS),
                    tab_cap: tab_cap.saturating_mul(SUBCELLS),
                    grid,
                    to_px: ToPx::of(unit, grid),
                    advances,
                    wrap: p.wrap,
                    prose: None,
                }
            }
        }
    }

    pub fn of_line(elems: &[Elem], p: &LayoutParams) -> Self {
        Self::of_text(elems, None, p)
    }

    pub fn of_text(elems: &[Elem], prose: Option<ProseWidths>, p: &LayoutParams) -> Self {
        if prose.is_some() {
            return Self::new(p, Unit::Fine).with_prose(prose);
        }
        let sized = !p.sizes.classes.is_empty() && elems.iter().any(|e| p.sizes.metrics(e.size).is_some());
        Self::new(p, if sized { Unit::Fine } else { Unit::Cell })
    }

    pub fn with_prose(self, prose: Option<ProseWidths>) -> Self {
        Self { prose, ..self }
    }

    /// A truncated line's pseudo-rows must preserve the full line's tab stops.
    pub fn uncapped_tabs(self) -> Self {
        Self {
            tab_cap: u32::MAX,
            ..self
        }
    }

    pub fn unit(&self) -> Unit {
        self.unit
    }

    pub fn grid(&self) -> Advance {
        self.grid
    }

    pub fn cols(&self) -> u32 {
        self.cols
    }

    pub fn wrap(&self) -> WrapMode {
        self.wrap
    }

    pub fn wraps_by_chars(&self) -> bool {
        self.wrap == WrapMode::Char
    }

    #[inline]
    pub fn width(&self, e: &Elem, lx: u64) -> u32 {
        self.width_at(e, lx, lx)
    }

    /// `lx` is line-relative, `x` row-relative. Extend the last prose cluster to a column
    /// edge so the following grid text stays aligned with surrounding rows.
    #[inline]
    pub fn width_at(&self, e: &Elem, lx: u64, x: u64) -> u32 {
        if e.kind == ElemKind::Tab {
            return tab_cells(lx, self.tab).min(self.tab_cap);
        }
        if self.unit == Unit::Cell {
            return u32::from(e.cells);
        }
        if e.kind == ElemKind::Prose
            && let Some(w) = self.prose_width(e.start)
        {
            return if w.last {
                ((x + u64::from(w.width)).next_multiple_of(u64::from(SUBCELLS)) - x) as u32
            } else {
                w.width
            };
        }
        let advance = self
            .advances
            .get(usize::from(e.size))
            .copied()
            .unwrap_or_else(|| self.cell());
        u32::from(e.cells) * advance
    }

    fn prose_width(&self, start: u32) -> Option<ProseWidth> {
        let widths = self.prose.as_deref()?;
        let i = widths.binary_search_by_key(&start, |w| w.start).ok()?;
        Some(widths[i])
    }

    pub fn px(&self, units: u32) -> u32 {
        match self.to_px {
            ToPx::WholeCells(w) => units.saturating_mul(w),
            ToPx::Columns => self.grid.col_x(units),
            // Round half up to match the floating-point path.
            ToPx::WholeFine(w) => {
                let x = (u64::from(units) * u64::from(w) + u64::from(SUBCELLS / 2)) / u64::from(SUBCELLS);
                u32::try_from(x).unwrap_or(u32::MAX)
            }
            // A whole number of cells lands where `col_x` puts it: the division is by a power of two.
            ToPx::Fine => {
                let x = f64::from(units) * f64::from(self.grid.px()) / f64::from(SUBCELLS);
                (x + 0.5) as u32
            }
        }
    }

    /// Round both edges so neighbouring pieces meet.
    pub fn span(&self, x: u32, w: u32) -> (u32, u32) {
        let left = self.px(x);
        (left, self.px(x.saturating_add(w)) - left)
    }

    fn cell(&self) -> u32 {
        match self.unit {
            Unit::Cell => 1,
            Unit::Fine => SUBCELLS,
        }
    }

    pub fn cells(&self, units: u32) -> u32 {
        match self.unit {
            Unit::Cell => units,
            Unit::Fine => units / self.cell(),
        }
    }

    pub fn cells_up(&self, units: u32) -> u32 {
        match self.unit {
            Unit::Cell => units,
            Unit::Fine => units.div_ceil(self.cell()),
        }
    }

    /// A column from the line start. Wide TABs can take a line past 2³² fine units.
    pub(crate) fn line_units(&self, cells: u32) -> u64 {
        u64::from(cells) * u64::from(self.cell())
    }

    pub(crate) fn row_units(&self, units: u64) -> u32 {
        units.min(u64::from(self.cols)) as u32
    }

    pub(crate) fn column(&self, x: u64) -> u32 {
        if self.unit == Unit::Cell {
            return u32::try_from(x).unwrap_or(u32::MAX);
        }
        let cell = u64::from(SUBCELLS);
        let col = u32::try_from(x / cell).unwrap_or(u32::MAX);
        // A fractional advance can round to the next column's left edge.
        if !x.is_multiple_of(cell) {
            let next = col.saturating_add(1);
            let px = x as f64 * f64::from(self.grid.px()) / f64::from(SUBCELLS);
            if (px + 0.5) as u64 == (self.grid.pen(next) + 0.5) as u64 {
                return next;
            }
        }
        col
    }

    pub fn units(&self, cells: u32) -> u32 {
        match self.unit {
            Unit::Cell => cells,
            Unit::Fine => cells.saturating_mul(self.cell()),
        }
    }
}

/// Word wrap breaks before the first non-blank after a blank. If that element
/// itself overflows, break there instead of backing up to the previous word.
pub fn break_rows(elems: &[Elem], p: &LayoutParams, line_len: u32) -> LineLayout {
    break_measured(elems, &Measure::of_line(elems, p), line_len)
}

pub fn break_measured(elems: &[Elem], m: &Measure, line_len: u32) -> LineLayout {
    if m.wrap == WrapMode::None {
        let total = elems.iter().fold(0, |lx, e| lx + u64::from(m.width(e, lx)));
        let mut rows = SmallVec::new();
        rows.push(RowSpan {
            first_elem: 0,
            start: 0,
            lead: 0,
            start_lx: 0,
            cells: m.row_units(total),
        });
        return LineLayout {
            rows,
            total_cells: total,
            len: line_len,
            unit: m.unit,
        };
    }
    let mut rows = SmallVec::new();
    let broken = break_from(elems, m, line_len, RowState::default(), usize::MAX, &mut rows);
    LineLayout {
        rows,
        total_cells: broken.lx,
        len: line_len,
        unit: m.unit,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Broken {
    /// Resume here if `max_rows` stopped the walk, or `None` at end of line.
    pub next: Option<RowState>,
    pub lx: u64,
}

/// `from.first_elem` indexes this slice, but byte offsets stay line-relative.
pub fn break_from(
    elems: &[Elem],
    m: &Measure,
    line_len: u32,
    from: RowState,
    max_rows: usize,
    out: &mut SmallVec<[RowSpan; 2]>,
) -> Broken {
    if max_rows == 0 {
        return Broken {
            next: Some(from),
            lx: from.first_lx(),
        };
    }
    let cols = m.cols;
    let word = m.wrap == WrapMode::Word;
    let mut row = span_at(from);
    let mut x = from.lead;
    let mut lx = from.first_lx();
    // The remainder of a split TAB is blank.
    let mut prev_ws = from.lead > 0;
    // Save both row x and logical x so backing up to a word preserves tab stops.
    let mut break_at = None;
    let mut i = from.first_elem as usize;
    let mut appended = 0;
    while i < elems.len() || x > cols {
        if x > cols {
            // A carried TAB of a truncated line can fill several of its pseudo-rows.
            row.cells = cols;
            row.lead = cols;
            out.push(row);
            appended += 1;
            x -= cols;
            let state = RowState {
                first_elem: u32_of(i),
                start: row.start,
                lead: x,
                start_lx: lx - u64::from(x),
            };
            if appended == max_rows {
                return Broken {
                    next: Some(state),
                    lx,
                };
            }
            row = span_at(state);
            continue;
        }
        let e = &elems[i];
        let w = m.width_at(e, lx, u64::from(x));
        let end_lx = lx + u64::from(w);
        if word && prev_ws && !e.ws && i > row.first_elem as usize {
            break_at = Some((i, x, lx));
        }
        if w <= cols - x {
            x += w;
            lx = end_lx;
            prev_ws = e.ws;
            i += 1;
            continue;
        }
        let (next, lead, next_lx);
        match break_at {
            Some((at, at_x, at_lx)) if word && !(prev_ws && !e.ws) => {
                row.cells = at_x;
                (next, lead, next_lx) = (at, 0, at_lx);
            }
            _ if e.kind == ElemKind::Tab && x < cols => {
                row.cells = cols;
                (next, lead, next_lx) = (i + 1, w - (cols - x), end_lx);
            }
            _ if x == 0 => {
                row.cells = w.min(cols);
                (next, lead, next_lx) = (i + 1, 0, end_lx);
            }
            _ => {
                row.cells = x;
                (next, lead, next_lx) = (i, 0, lx);
            }
        }
        out.push(row);
        appended += 1;
        let state = RowState {
            first_elem: u32_of(next),
            start: elems.get(next).map_or(line_len, |e| e.start),
            lead,
            start_lx: next_lx - u64::from(lead),
        };
        if appended >= max_rows {
            return Broken {
                next: Some(state),
                lx: next_lx,
            };
        }
        row = span_at(state);
        x = lead;
        lx = next_lx;
        i = next;
        prev_ws = lead > 0;
        break_at = None;
    }
    row.cells = x;
    out.push(row);
    Broken { next: None, lx }
}

fn span_at(state: RowState) -> RowSpan {
    RowSpan {
        first_elem: state.first_elem,
        start: state.start,
        lead: state.lead,
        start_lx: state.start_lx,
        cells: 0,
    }
}

pub fn place_elems(
    span: &RowSpan,
    elems: impl Iterator<Item = (usize, Elem)>,
    m: &Measure,
    out: &mut Vec<Placed>,
) {
    let wraps = m.wrap != WrapMode::None;
    let mut lx = span.first_lx();
    let mut x = if wraps { u64::from(span.lead) } else { lx };
    for (i, e) in elems {
        let full = m.width_at(&e, lx, x);
        let w = if wraps && (x > 0 || e.kind == ElemKind::Tab) {
            full.min(u64::from(m.cols).saturating_sub(x) as u32)
        } else {
            full
        };
        out.push(Placed {
            index: u32_of(i),
            x,
            w,
        });
        x += u64::from(w);
        lx += u64::from(full);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::elements::elements;

    #[test]
    fn units_on_whole_columns_round_as_the_float_pens() {
        for cell_w in [1, 7, 8, 9, 16, 65_535] {
            let p = LayoutParams {
                cell_w,
                ..LayoutParams::default()
            };
            let grid = p.grid();
            let (cells, fine) = (Measure::new(&p, Unit::Cell), Measure::new(&p, Unit::Fine));
            assert_eq!(
                (cells.to_px, fine.to_px),
                (ToPx::WholeCells(cell_w), ToPx::WholeFine(cell_w))
            );
            let px = f64::from(grid.px());
            for units in [
                0,
                1,
                1023,
                1024,
                1025,
                2047,
                2048,
                3072,
                1 << 20,
                u32::MAX / 3,
                u32::MAX,
            ] {
                let float = ((f64::from(units) * px / f64::from(SUBCELLS)) + 0.5) as u32;
                assert_eq!(fine.px(units), float, "{cell_w} px, {units} units");
                assert_eq!(cells.px(units), grid.col_x(units), "{cell_w} px, {units} cells");
                assert_eq!(cells.span(units, 7).0, grid.col_x(units));
            }
        }
        for advance in [8.4, 65_536.0] {
            let p = LayoutParams {
                advance: Advance::new(advance),
                ..LayoutParams::default()
            };
            assert_eq!(Measure::new(&p, Unit::Cell).to_px, ToPx::Columns, "{advance}");
            assert_eq!(Measure::new(&p, Unit::Fine).to_px, ToPx::Fine, "{advance}");
        }
    }

    fn params(cols: u32, wrap: WrapMode) -> LayoutParams {
        LayoutParams {
            text_cols: cols,
            wrap,
            ..LayoutParams::default()
        }
    }

    fn layout(text: &str, cols: u32, wrap: WrapMode) -> (LineLayout, Vec<Elem>) {
        let mut elems = Vec::new();
        elements(text, &mut elems);
        (break_rows(&elems, &params(cols, wrap), text.len() as u32), elems)
    }

    #[test]
    fn a_tab_is_at_most_a_row_wide_so_wide_tabs_take_a_row_each() {
        const TABS: usize = 3000;
        for unit in [Unit::Cell, Unit::Fine] {
            let mut p = params(24, WrapMode::Char);
            p.tab_width = 2400;
            let m = Measure::new(&p, unit);
            let text = format!("{}b", "\t".repeat(TABS));
            let mut elems = Vec::new();
            elements(&text, &mut elems);
            let mut rows = SmallVec::new();
            let mut next = Some(RowState::default());
            while let Some(state) = next {
                next = break_from(&elems, &m, u32_of(text.len()), state, 1, &mut rows).next;
                assert!(rows.len() <= TABS + 1, "{unit:?}: rows stay bounded");
            }
            assert_eq!(rows.len(), TABS + 1, "{unit:?}: a row per TAB, then the b");
            assert!(rows[..TABS].iter().all(|r| r.cells == m.cols() && r.lead == 0));
            let mut placed = Vec::new();
            place_elems(&rows[1], [(1, elems[1])].into_iter(), &m, &mut placed);
            assert_eq!(placed[0].w, m.cols(), "{unit:?}: a TAB fills its row");
            p.wrap = WrapMode::None;
            let truncated = Measure::new(&p, unit);
            assert_eq!(
                truncated.width(&elems[0], m.line_units(5)),
                m.units(2395),
                "{unit:?}: a truncated line's TAB keeps its stop"
            );
        }
    }

    #[test]
    fn a_truncated_lines_tab_spans_multiple_whole_pseudo_rows_and_resumes() {
        for (unit, width) in [(Unit::Cell, 4), (Unit::Fine, 40)] {
            let mut p = params(1, WrapMode::Char);
            p.tab_width = width;
            let m = Measure::new(&p, unit).uncapped_tabs();
            let mut elems = Vec::new();
            elements("\tb", &mut elems);
            let mut rows = SmallVec::new();
            let mut next = Some(RowState::default());
            while let Some(state) = next {
                next = break_from(&elems, &m, 2, state, 1, &mut rows).next;
                assert!(rows.len() <= width as usize + 1);
            }
            assert_eq!(rows.len(), width as usize + 1);
            assert!(rows.iter().all(|r| r.cells == m.cols() && r.lead <= m.cols()));
            assert_eq!(rows.last().map(|r| r.start_lx), Some(m.line_units(width)));
        }
    }

    #[test]
    fn tab_split_across_rows() {
        let s = format!("{}\tb", "a".repeat(56));
        let (l, elems) = layout(&s, 57, WrapMode::Char);
        assert_eq!(l.rows.len(), 2);
        assert_eq!((l.rows[1].lead, l.rows[1].start), (3, 57));
        let m = Measure::new(&params(57, WrapMode::Char), Unit::Cell);
        let place = |row: usize| {
            let end = l.rows.get(row + 1).map_or(elems.len(), |r| r.first_elem as usize);
            let mut placed = Vec::new();
            let first = l.rows[row].first_elem as usize;
            let row_elems = elems[first..end]
                .iter()
                .copied()
                .enumerate()
                .map(|(k, e)| (first + k, e));
            place_elems(&l.rows[row], row_elems, &m, &mut placed);
            placed
        };
        assert_eq!(
            place(0).last().map(|p| (p.x, p.w)),
            Some((56, 1)),
            "the TAB fills the row"
        );
        assert_eq!(place(1).first().map(|p| p.x), Some(3), "b follows the remainder");
    }

    #[test]
    fn sized_text_keeps_its_classs_true_advance() {
        use ned_display::SizeMetrics;
        let mut p = params(10, WrapMode::Char);
        p.advance = Advance::new(8.4);
        p.sizes = std::sync::Arc::new(crate::params::SizeTable {
            classes: [SizeMetrics {
                pct: 140,
                advance: 12,
                true_advance: Advance::new(11.76),
                ascent: 20,
                descent: 6,
                row_h: 26,
            }]
            .into_iter()
            .collect(),
            ..crate::params::SizeTable::default()
        });
        let mut elems = Vec::new();
        elements(&"x".repeat(12), &mut elems);
        for e in &mut elems {
            e.size = p.sizes.class_of(140);
        }
        let l = break_rows(&elems, &p, 12);
        let starts: Vec<u32> = l.rows.iter().map(|r| r.start).collect();
        assert_eq!(starts, [0, 7]);
        let m = Measure::of_line(&elems, &p);
        assert_eq!(
            m.span(0, l.rows[0].cells),
            (0, 82),
            "seven glyphs end at 82.32 px"
        );
    }
}
