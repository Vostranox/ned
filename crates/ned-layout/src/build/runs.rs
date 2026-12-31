// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Build text runs and their hit map. ASCII cells can share a linear stop. Other
//! clusters need individual stops, except inline text sharing an anchor. An empty
//! row maps the whole text area to its end.

use std::ops::Range;

use ned_base::Pos;
use ned_display::{
    GRAPH_DOWN, GRAPH_STEM, GRAPH_TURN, HitTarget, MapStop, RowMap, Run, RunFlags, StyleId, cluster_cells,
};
use ned_text::{LiteralColors, StyledText};
use smallvec::SmallVec;
use unicode_segmentation::UnicodeSegmentation;

use super::virt::{text_cells, text_style};
use super::{StyleMerge, StyleSpan};
use crate::breaks::{Measure, Placed};
use crate::cache::CachedLine;
use crate::conv::{u16_of, u32_of};
use crate::elements::{Elem, ElemKind, escape_text};
use crate::params::{LayoutParams, WrapMode};
use crate::view::OverlayText;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Ascii,
    /// Other one-cell clusters (and sized text).
    Narrow,
    Wide,
    Tab,
    Escape,
    Virtual,
    Mark,
    Prose,
}

impl Class {
    #[inline]
    fn of(line: &CachedLine, e: &Elem, marks: bool) -> Self {
        match e.kind {
            ElemKind::Tab => Class::Tab,
            ElemKind::Escape => Class::Escape,
            ElemKind::Virtual => Class::Virtual,
            ElemKind::Text if marks && (e.ws || is_nbsp(line, e)) => Class::Mark,
            ElemKind::Text if e.is_ascii() => Class::Ascii,
            ElemKind::Text if e.cells >= 2 => Class::Wide,
            ElemKind::Text => Class::Narrow,
            ElemKind::Prose if marks && (e.ws || is_nbsp(line, e)) => Class::Mark,
            ElemKind::Prose => Class::Prose,
        }
    }

    /// Concealed bytes can leave a gap between neighbouring buffer elements.
    fn adjacent(self, last: &Elem, next: &Elem) -> bool {
        match self {
            Class::Virtual => next.piece == last.piece,
            _ => next.start == last.end,
        }
    }

    fn joins(self) -> bool {
        !matches!(self, Class::Tab | Class::Escape)
    }

    fn flags(self, marks: bool) -> RunFlags {
        match self {
            Class::Ascii => RunFlags::ASCII,
            Class::Narrow => RunFlags::empty(),
            Class::Wide => RunFlags::WIDE,
            Class::Tab if marks => RunFlags::TAB | RunFlags::WS_MARK,
            Class::Tab => RunFlags::TAB,
            Class::Escape => RunFlags::ESCAPE,
            Class::Virtual => RunFlags::VIRTUAL,
            Class::Mark => RunFlags::WS_MARK,
            Class::Prose => RunFlags::PROSE,
        }
    }
}

fn is_nbsp(line: &CachedLine, e: &Elem) -> bool {
    e.end - e.start == 2 && line.text_of(e.start..e.end) == "\u{a0}"
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LinePaint<'p> {
    pub(crate) face: Option<StyleId>,
    /// Sorted, disjoint ranges in absolute buffer bytes.
    pub(crate) blanks: &'p [(Range<Pos>, StyleId)],
    pub(crate) marks: bool,
    pub(crate) space: StyleId,
    pub(crate) overlays: &'p [OverlayText],
}

#[derive(Clone, Copy, Debug)]
struct Stretch {
    style: StyleId,
    colors: LiteralColors,
    /// Where the style may change.
    until: Pos,
    marks: StyleId,
    blank: bool,
}

pub(crate) struct Painter<'p> {
    highlights: &'p [StyleSpan],
    regions: &'p [Range<Pos>],
    region_style: Option<StyleId>,
    escape: StyleId,
    merge: &'p mut dyn StyleMerge,
    line: LinePaint<'p>,
    /// Last lookups in highlights, blanks, regions and non-plain blanks. Positions
    /// usually increase along a row, so resume near the last match.
    hints: [usize; 4],
}

pub(super) fn style_over(merge: &mut dyn StyleMerge, under: StyleId, over: StyleId) -> StyleId {
    if under == StyleId::DEFAULT {
        over
    } else if over == StyleId::DEFAULT {
        under
    } else {
        merge.merge(under, over)
    }
}

impl<'p> Painter<'p> {
    pub(crate) fn new(
        highlights: &'p [StyleSpan],
        regions: &'p [Range<Pos>],
        region_style: Option<StyleId>,
        escape: StyleId,
        merge: &'p mut dyn StyleMerge,
    ) -> Self {
        Self {
            highlights,
            regions,
            region_style,
            escape,
            merge,
            line: LinePaint::default(),
            hints: [0; 4],
        }
    }

    #[must_use]
    pub(crate) fn line(mut self, line: LinePaint<'p>) -> Self {
        self.line = line;
        self
    }

    pub(crate) fn merge(&mut self) -> &mut dyn StyleMerge {
        &mut *self.merge
    }

    fn plain_space(&mut self, pos: Pos) -> bool {
        self.line.marks
            && self.line.space != StyleId::DEFAULT
            && lookup(self.line.blanks, pos, &mut self.hints[1], |b| &b.0)
                .0
                .is_some_and(|(_, style)| *style == self.line.space)
    }

    fn styled_blank_from(&mut self, from: usize) -> Pos {
        let blanks = self.line.blanks;
        let mut at = self.hints[3].max(from);
        while blanks.get(at).is_some_and(|(_, style)| *style == self.line.space) {
            at += 1;
        }
        self.hints[3] = at;
        blanks.get(at).map_or(Pos::MAX, |(range, _)| range.start)
    }

    fn style_span(&mut self, pos: Pos, class: Class, sized: Option<StyleId>) -> Stretch {
        if class == Class::Escape {
            return Stretch {
                style: self.escape,
                colors: LiteralColors::default(),
                until: pos + 1,
                marks: StyleId::DEFAULT,
                blank: false,
            };
        }
        let (span, mut until) = lookup(self.highlights, pos, &mut self.hints[0], |s| &s.range);
        let mut style = span.map_or(StyleId::DEFAULT, |s| s.style);
        let mut colors = span.map_or_else(LiteralColors::default, |s| s.colors);
        if let Some(face) = self.line.face {
            style = style_over(self.merge, face, style);
        }
        // Faces drawn over the highlight paint over its literal colours too, as the region does.
        if let Some(face) = sized {
            style = style_over(self.merge, style, face);
            colors = self.over_colors(colors, face);
        }
        let mut marks = StyleId::DEFAULT;
        let mut blank = false;
        if !self.line.blanks.is_empty() {
            let plain = self.line.marks && class == Class::Ascii && self.line.space != StyleId::DEFAULT;
            let (found, edge) = lookup(self.line.blanks, pos, &mut self.hints[1], |b| &b.0);
            match found {
                Some(&(_, mark)) if !(plain && mark == self.line.space) => {
                    until = until.min(edge);
                    style = style_over(self.merge, style, mark);
                    colors = self.over_colors(colors, mark);
                    blank = true;
                }
                // Plain spaces are the run's to draw: only a blank styled otherwise ends it.
                _ if plain => {
                    let from = self.hints[1];
                    until = until.min(self.styled_blank_from(from));
                    marks = style_over(self.merge, style, self.line.space);
                }
                _ => until = until.min(edge),
            }
        }
        if let Some(region) = self.region_style.filter(|_| !self.regions.is_empty()) {
            let (inside, edge) = lookup(self.regions, pos, &mut self.hints[2], |r| r);
            until = until.min(edge);
            if inside.is_some() {
                style = self.merge.merge(style, region);
                colors = self.over_colors(colors, region);
                if marks != StyleId::DEFAULT {
                    marks = self.merge.merge(marks, region);
                }
            }
        }
        Stretch {
            style,
            colors,
            until,
            marks,
            blank,
        }
    }

    fn over_colors(&self, colors: LiteralColors, over: StyleId) -> LiteralColors {
        if colors == LiteralColors::default() || over == StyleId::DEFAULT {
            colors
        } else {
            self.merge.on_colors(colors, over)
        }
    }

    pub(crate) fn over_region(&mut self, pos: Pos, base: StyleId) -> StyleId {
        match self.region_style {
            Some(region) if lookup(self.regions, pos, &mut self.hints[2], |r| r).0.is_some() => {
                self.merge.merge(base, region)
            }
            _ => base,
        }
    }

    pub(crate) fn text_style(&mut self, text: &StyledText, at: u32, base: StyleId) -> StyleId {
        text_style(&mut *self.merge, text, at, base)
    }
}

/// Ranges must be sorted and disjoint. The second result is where the answer changes,
/// including gaps between items, or `Pos::MAX` past the last one.
fn lookup<'s, T>(
    sorted: &'s [T],
    pos: Pos,
    hint: &mut usize,
    range: impl Fn(&T) -> &Range<Pos>,
) -> (Option<&'s T>, Pos) {
    if sorted.is_empty() {
        return (None, Pos::MAX);
    }
    // Going backwards can put `pos` in a range the hint would skip.
    let behind = hint
        .checked_sub(1)
        .and_then(|i| sorted.get(i))
        .is_some_and(|item| range(item).end > pos);
    let mut i = if behind || *hint > sorted.len() { 0 } else { *hint };
    let mut steps = 0;
    while let Some(item) = sorted.get(i) {
        if range(item).end > pos {
            break;
        }
        i += 1;
        steps += 1;
        if steps == 8 {
            i += sorted[i.min(sorted.len())..].partition_point(|item| range(item).end <= pos);
            break;
        }
    }
    *hint = i;
    match sorted.get(i) {
        Some(item) if range(item).start <= pos => (Some(item), range(item).end),
        Some(item) => (None, range(item).start),
        None => (None, Pos::MAX),
    }
}

pub(crate) struct RowContent {
    pub(crate) text: String,
    pub(crate) runs: Vec<Run>,
    pub(crate) map: RowMap,
    /// The row height and ascent of the tallest non-default size class drawn, if any.
    pub(crate) tall: Option<(u16, u16)>,
}

impl RowContent {
    pub(crate) fn push(
        &mut self,
        text: &str,
        (x, w, cells): (u32, u32, u32),
        style: StyleId,
        flags: RunFlags,
    ) {
        let begin = offset(&self.text);
        self.text.push_str(text);
        let end = offset(&self.text);
        self.runs.push(Run {
            x,
            w,
            cells: u16_of(cells),
            text: (begin, end),
            style,
            fg: None,
            bg: None,
            flags,
            marks: StyleId::DEFAULT,
        });
    }
}

pub(crate) struct RowSource<'c> {
    pub(crate) line: &'c CachedLine,
    pub(crate) start: Pos,
    pub(crate) sub: u32,
}

/// Fully visible elements and the position to hit past the last one.
pub(crate) fn visible(src: &RowSource<'_>, m: &Measure, hscroll: u32) -> (Vec<Placed>, Pos) {
    let mut placed = Vec::new();
    if m.wrap() != WrapMode::None {
        src.line.place(src.sub, m, &mut placed);
        let end = if src.line.is_last(src.sub) {
            src.line.len()
        } else {
            // A row holding only the rest of a TAB maps to the byte after it, as in motion.
            placed.last().map_or_else(
                || src.line.row_start(src.sub),
                |p| src.line.elem(p.index as usize).start,
            )
        };
        return (placed, src.start + end as usize);
    }
    let left = m.line_units(hscroll);
    let right = left + u64::from(m.cols());
    // Include the first omitted cluster even when the preceding one fits exactly.
    src.line.place_span(m, left, right + 1, &mut placed);
    let mut end = src.line.text_range().end;
    placed.retain_mut(|p| {
        if p.end() > right {
            end = src.line.elem(p.index as usize).start;
            return false;
        }
        if p.x < left {
            return false;
        }
        p.x -= left;
        true
    });
    (placed, src.start + end as usize)
}

/// Hit testing passes `None` for `painter` and uses just the map.
pub(crate) fn paint_row(
    src: &RowSource<'_>,
    (params, m): (&LayoutParams, &Measure),
    hscroll: u32,
    painter: Option<&mut Painter<'_>>,
) -> RowContent {
    let overlays = painter.as_ref().is_some_and(|p| !p.line.overlays.is_empty());
    if src.line.ascii && !overlays {
        paint_ascii_row(src, (params, m), hscroll, painter)
    } else {
        paint_elements(src, (params, m), hscroll, painter)
    }
}

fn paint_ascii_row(
    src: &RowSource<'_>,
    (params, m): (&LayoutParams, &Measure),
    hscroll: u32,
    mut painter: Option<&mut Painter<'_>>,
) -> RowContent {
    let line = src.line;
    let Some(span) = line.span(src.sub).copied() else {
        return RowBuilder::new(0, m).finish(src.start + line.len() as usize);
    };
    let (from, to) = if params.wrap == WrapMode::None {
        let held = line.text_range();
        // The window starts at or before the left edge, with one byte per cell.
        let skip = u64::from(hscroll) - span.start_lx;
        let from = (u64::from(span.start) + skip).min(u64::from(held.end)) as u32;
        let to = from.saturating_add(params.text_cols).min(held.end);
        (from, to)
    } else {
        (span.start, line.next_start(src.sub))
    };
    let marks = painter.as_ref().is_some_and(|p| p.line.marks);
    let mut out = RowBuilder::new((to - from) as usize, m);
    let base = line.text_range().start;
    let bytes = line.text_of(from..to);
    let (from_at, to_at) = ((from - base) as usize, (to - base) as usize);
    let line_start = src.start + base as usize;
    let mut at = 0;
    while at < bytes.len() {
        let pos = src.start + from as usize + at;
        let stretch = match painter.as_deref_mut() {
            Some(painter) => painter.style_span(pos, Class::Ascii, None),
            None => Stretch {
                style: StyleId::DEFAULT,
                colors: LiteralColors::default(),
                until: Pos::MAX,
                marks: StyleId::DEFAULT,
                blank: false,
            },
        };
        let end = stretch
            .until
            .saturating_sub(line_start)
            .clamp(from_at + at + 1, to_at)
            - from_at;
        let text = &bytes[at..end];
        let x = u32_of(at);
        if marks && stretch.blank && text.starts_with(' ') {
            out.push_marks(text, x, pos, stretch);
        } else {
            out.push_ascii(text, x, pos, stretch);
        }
        at = end;
    }
    let end = if line.is_last(src.sub) {
        src.start + to as usize
    } else {
        // Right of a continued row lies its last character.
        src.start + to.saturating_sub(1).max(from) as usize
    };
    out.finish(end)
}

fn paint_elements(
    src: &RowSource<'_>,
    (params, m): (&LayoutParams, &Measure),
    hscroll: u32,
    mut painter: Option<&mut Painter<'_>>,
) -> RowContent {
    let line = src.line;
    let (placed, end) = visible(src, m, hscroll);
    let bytes = match (placed.first(), placed.last()) {
        (Some(first), Some(last)) => {
            let (first, last) = (line.elem(first.index as usize), line.elem(last.index as usize));
            last.end.saturating_sub(first.start) as usize
        }
        _ => 0,
    };
    let mut out = RowBuilder::new(bytes, m);
    let marks = painter.as_ref().is_some_and(|p| p.line.marks);
    let covers = painter
        .as_ref()
        .map(|p| overlay_covers(line, &placed, p.line.overlays, m))
        .unwrap_or_default();
    let hidden = |p: &Placed| covers.iter().any(|c| c.hides(p));
    let stored = line.stored();
    let elem_of = |p: &Placed| {
        if line.ascii {
            line.elem(p.index as usize)
        } else {
            stored[p.index as usize]
        }
    };
    let mut drawn = 0;
    let mut i = 0;
    while i < placed.len() {
        if !covers.is_empty() {
            while drawn < covers.len() && covers[drawn].x <= placed[i].row_x() {
                if let Some(painter) = painter.as_deref_mut() {
                    out.push_overlay(&covers[drawn], painter);
                }
                drawn += 1;
            }
            // An overlay replaces the drawing but keeps the hidden cells' hit positions.
            if hidden(&placed[i]) {
                out.push_stops(src, &placed[i..=i]);
                i += 1;
                continue;
            }
        }
        let first = elem_of(&placed[i]);
        let pos = src.start + first.start as usize;
        let plain = first.is_ascii() && painter.as_deref_mut().is_some_and(|p| p.plain_space(pos));
        let class = Class::of(line, &first, marks && !plain);
        let stretch = match painter.as_deref_mut() {
            Some(painter) if class == Class::Virtual => Stretch {
                style: virtual_style(src, &first, painter),
                colors: LiteralColors::default(),
                until: Pos::MAX,
                marks: StyleId::DEFAULT,
                blank: false,
            },
            Some(painter) => {
                let sized = sized_face(line, first.start, painter);
                let mut stretch = painter.style_span(pos, class, sized);
                // A size boundary can change the face even at the same height.
                if let Some(edge) = next_sized_edge(line, first.start) {
                    stretch.until = stretch.until.min(src.start + edge as usize);
                }
                stretch
            }
            None => Stretch {
                style: StyleId::DEFAULT,
                colors: LiteralColors::default(),
                until: Pos::MAX,
                marks: StyleId::DEFAULT,
                blank: false,
            },
        };
        let mut last = first;
        let mut j = i + 1;
        if class == Class::Ascii {
            let edge = stretch.until.saturating_sub(src.start);
            while let Some(next) = placed.get(j) {
                let e = elem_of(next);
                // Before `edge` a space is a plain one when the stretch draws marks.
                if !e.is_ascii()
                    || e.start != last.end
                    || e.start as usize >= edge
                    || (marks && e.ws && stretch.marks == StyleId::DEFAULT)
                    || (!covers.is_empty() && hidden(next))
                {
                    break;
                }
                last = e;
                j += 1;
            }
        }
        while class.joins() && class != Class::Ascii && j < placed.len() {
            let (prev, next) = (placed[j - 1], placed[j]);
            let e = elem_of(&next);
            let continues = next.x == prev.end()
                && e.size == first.size
                && class.adjacent(&last, &e)
                && Class::of(line, &e, marks) == class
                && (covers.is_empty() || !hidden(&next));
            let same_style = if class == Class::Virtual {
                painter
                    .as_deref_mut()
                    .is_none_or(|p| virtual_style(src, &e, p) == stretch.style)
            } else {
                src.start + (e.start as usize) < stretch.until
            };
            if !continues || !same_style {
                break;
            }
            last = e;
            j += 1;
        }
        out.push(src, &placed[i..j], class, stretch, (marks, params));
        i = j;
    }
    if let Some(painter) = painter {
        for cover in &covers[drawn..] {
            out.push_overlay(cover, painter);
        }
    }
    out.finish(end)
}

/// A replacement inherits the region style if its first concealed byte is selected.
fn virtual_style(src: &RowSource<'_>, e: &Elem, painter: &mut Painter<'_>) -> StyleId {
    let base = painter.line.face.unwrap_or(StyleId::DEFAULT);
    let Some(piece) = src.line.pieces().get(usize::from(e.piece)) else {
        return base;
    };
    let style = painter.text_style(&piece.text, u32::from(e.offset), base);
    match piece.cursor {
        None => painter.over_region(src.start + piece.start as usize, style),
        Some(_) => style,
    }
}

fn next_sized_edge(line: &CachedLine, rel: u32) -> Option<u32> {
    line.sized()
        .iter()
        .flat_map(|s| [s.start, s.end])
        .filter(|&edge| edge > rel)
        .min()
}

fn sized_face(line: &CachedLine, rel: u32, painter: &mut Painter<'_>) -> Option<StyleId> {
    let sized = line
        .sized()
        .iter()
        .rev()
        .find(|s| s.start <= rel && rel < s.end)?;
    Some(painter.merge().face(sized.face))
}

struct Cover<'o> {
    x: u32,
    w: u32,
    text: &'o StyledText,
}

impl Cover<'_> {
    fn hides(&self, p: &Placed) -> bool {
        p.row_x() < self.x + self.w && self.x < p.row_x() + p.w.max(1)
    }
}

/// An empty overlay range covers its anchor byte for this lookup.
fn overlay_covers<'o>(
    line: &CachedLine,
    placed: &[Placed],
    overlays: &'o [OverlayText],
    m: &Measure,
) -> SmallVec<[Cover<'o>; 2]> {
    let mut covers: SmallVec<[Cover<'o>; 2]> = SmallVec::new();
    for overlay in overlays {
        let at = placed.iter().find(|p| {
            let e = line.elem(p.index as usize);
            e.is_buffer() && e.start >= overlay.start
        });
        if let Some(p) = at
            && line.elem(p.index as usize).start < overlay.end.max(overlay.start + 1)
        {
            covers.push(Cover {
                x: p.row_x(),
                w: m.units(text_cells(&overlay.text.text)),
                text: &overlay.text,
            });
        }
    }
    covers.sort_by_key(|c| c.x);
    covers
}

pub(crate) fn blank_stop(params: &LayoutParams, target: HitTarget) -> MapStop {
    MapStop {
        x: 0,
        w: params.grid().col_x(params.text_cols),
        cells: u16_of(params.text_cols),
        bytes: 0,
        target,
    }
}

struct RowBuilder<'m> {
    text: String,
    runs: Vec<Run>,
    stops: Vec<MapStop>,
    last_class: Option<Class>,
    m: &'m Measure,
    tall: Option<(u16, u16)>,
    /// A one-byte prose cluster can occupy one cell but still have a different pixel width.
    linear_tail: bool,
    cell_units: u32,
}

impl<'m> RowBuilder<'m> {
    fn new(bytes: usize, m: &'m Measure) -> Self {
        Self {
            text: String::with_capacity(bytes.min(4096)),
            runs: Vec::new(),
            stops: Vec::new(),
            last_class: None,
            m,
            tall: None,
            linear_tail: false,
            cell_units: m.units(1),
        }
    }

    fn push(
        &mut self,
        src: &RowSource<'_>,
        group: &[Placed],
        class: Class,
        stretch: Stretch,
        (marks, params): (bool, &LayoutParams),
    ) {
        let (Some(head), Some(tail)) = (group.first(), group.last()) else {
            return;
        };
        let line = src.line;
        let first = line.elem(head.index as usize);
        if class == Class::Ascii {
            let last = line.elem(tail.index as usize);
            let text = line.text_of(first.start..last.end);
            self.push_ascii(text, head.row_x(), src.start + first.start as usize, stretch);
            return;
        }
        if let Some(metrics) = params.sizes.metrics(first.size)
            && self.tall.is_none_or(|(h, _)| metrics.row_h > h)
        {
            self.tall = Some((metrics.row_h, metrics.ascent));
        }
        let units = tail.row_x() + tail.w - head.row_x();
        let begin = offset(&self.text);
        match class {
            Class::Tab => {
                let cells = self.m.cells_up(units) as usize;
                if marks {
                    self.text.push('»');
                    self.text
                        .extend(std::iter::repeat_n(' ', cells.saturating_sub(1)));
                } else {
                    self.text.extend(std::iter::repeat_n(' ', cells));
                }
            }
            Class::Escape => escape_text(line.text_of(first.start..first.end), &mut self.text),
            Class::Mark => {
                for p in group {
                    let nbsp = is_nbsp(line, &line.elem(p.index as usize));
                    self.text.push(if nbsp { '¤' } else { '·' });
                }
            }
            Class::Virtual => self
                .text
                .push_str(line.virtual_text(head.index as usize, tail.index as usize)),
            Class::Ascii | Class::Narrow | Class::Wide | Class::Prose => {
                let last = line.elem(tail.index as usize);
                self.text.push_str(line.text_of(first.start..last.end));
            }
        }
        let end = offset(&self.text);
        let (x, w) = self.m.span(head.row_x(), units);
        let cells = self.m.cells_up(units);
        self.push_run(class, marks, (x, w, cells), (begin, end), stretch);
        let spaces = class == Class::Mark
            && units == u32_of(group.len())
            && line.elem(tail.index as usize).end - first.start == units;
        if spaces {
            // A linear stop assumes one byte per cell, as for ASCII spaces.
            self.push_linear(x, w, u16_of(cells), src.start + first.start as usize);
        } else {
            self.push_stops(src, group);
        }
    }

    fn push_stops(&mut self, src: &RowSource<'_>, group: &[Placed]) {
        self.linear_tail = false;
        for p in group {
            let e = src.line.elem(p.index as usize);
            let bytes = u16_of(e.end - e.start);
            let (x, w) = self.m.span(p.row_x(), p.w);
            // Even an enlarged cluster has a single hit position.
            let cells = u16_of(self.m.cells_up(p.w));
            // Equal byte and cell counts would make this look like a linear ASCII stop.
            let cells = if bytes > 1 && bytes == cells { 1 } else { cells };
            let target = HitTarget::Pos(src.start + e.start as usize);
            match self.stops.last_mut() {
                Some(stop)
                    if bytes == 0 && stop.bytes == 0 && stop.target == target && stop.x + stop.w == x =>
                {
                    stop.w += w;
                    stop.cells = stop.cells.saturating_add(cells);
                }
                _ => self.stops.push(MapStop {
                    x,
                    w,
                    cells,
                    bytes,
                    target,
                }),
            }
        }
    }

    #[inline]
    fn push_ascii(&mut self, text: &str, x: u32, pos: Pos, mut stretch: Stretch) {
        let cells = u32_of(text.len());
        let (px, w) = self.m.span(x, cells * self.cell_units);
        let begin = offset(&self.text);
        self.text.push_str(text);
        let end = offset(&self.text);
        if stretch.marks != StyleId::DEFAULT && !text.contains(' ') {
            stretch.marks = StyleId::DEFAULT;
        }
        self.push_run(Class::Ascii, false, (px, w, cells), (begin, end), stretch);
        self.push_linear(px, w, u16_of(cells), pos);
    }

    fn push_marks(&mut self, text: &str, x: u32, pos: Pos, stretch: Stretch) {
        let cells = u32_of(text.len());
        let (px, w) = self.m.span(x, cells * self.cell_units);
        let begin = offset(&self.text);
        self.text.extend(std::iter::repeat_n('·', text.len()));
        let end = offset(&self.text);
        self.push_run(Class::Mark, true, (px, w, cells), (begin, end), stretch);
        self.push_linear(px, w, u16_of(cells), pos);
    }

    fn push_overlay(&mut self, cover: &Cover<'_>, painter: &mut Painter<'_>) {
        let mut x = cover.x;
        let text = cover.text;
        let segments = face_segments(text).into_iter().map(|segment| {
            let style = painter.text_style(text, u32_of(segment.start), StyleId::DEFAULT);
            (segment, style, painter.merge.is_graph(style))
        });
        for (segment, style, cells) in cell_parts(&text.text, segments) {
            let s = &text.text[segment];
            let begin = offset(&self.text);
            self.text.push_str(s);
            let end = offset(&self.text);
            let units = self.m.units(cells);
            let (px, w) = self.m.span(x, units);
            self.runs.push(Run {
                x: px,
                w,
                cells: u16_of(cells),
                text: (begin, end),
                style,
                fg: None,
                bg: None,
                flags: RunFlags::VIRTUAL,
                marks: StyleId::DEFAULT,
            });
            self.last_class = None;
            x += units;
        }
    }

    fn push_run(
        &mut self,
        class: Class,
        marks: bool,
        (x, w, cells): (u32, u32, u32),
        text: (u32, u32),
        stretch: Stretch,
    ) {
        let Stretch {
            style,
            colors,
            marks: space_marks,
            ..
        } = stretch;
        match self.runs.last_mut() {
            Some(run)
                if class.joins()
                    && self.last_class == Some(class)
                    && run.style == style
                    && run.fg == colors.fg
                    && run.bg == colors.bg
                    && run.x + run.w == x
                    && run.text.1 == text.0
                    && (space_marks == StyleId::DEFAULT
                        || run.marks == StyleId::DEFAULT
                        || run.marks == space_marks) =>
            {
                run.w += w;
                run.cells = u16_of(u32::from(run.cells) + cells);
                run.text.1 = text.1;
                if space_marks != StyleId::DEFAULT {
                    run.marks = space_marks;
                    run.flags |= RunFlags::WS_MARK;
                }
            }
            _ => self.runs.push(Run {
                x,
                w,
                cells: u16_of(cells),
                text,
                style,
                fg: colors.fg,
                bg: colors.bg,
                flags: if space_marks == StyleId::DEFAULT {
                    class.flags(marks)
                } else {
                    class.flags(marks) | RunFlags::WS_MARK
                },
                marks: space_marks,
            }),
        }
        self.last_class = Some(class);
    }

    #[inline]
    fn push_linear(&mut self, x: u32, w: u32, cells: u16, pos: Pos) {
        if let Some(stop) = self.stops.last_mut()
            && stop.bytes == stop.cells
            && stop.x + stop.w == x
            && pos.checked_sub(usize::from(stop.bytes)).map(HitTarget::Pos) == Some(stop.target)
            && self.linear_tail
        {
            stop.w += w;
            stop.cells = stop.cells.saturating_add(cells);
            stop.bytes = stop.bytes.saturating_add(cells);
            return;
        }
        self.linear_tail = true;
        self.stops.push(MapStop {
            x,
            w,
            cells,
            bytes: cells,
            target: HitTarget::Pos(pos),
        });
    }

    fn finish(mut self, end: Pos) -> RowContent {
        if self.stops.is_empty() {
            self.stops.push(MapStop {
                x: 0,
                w: self.m.px(self.m.cols()),
                cells: u16_of(self.m.cells(self.m.cols())),
                bytes: 0,
                target: HitTarget::Pos(end),
            });
        }
        RowContent {
            text: self.text,
            runs: self.runs,
            map: RowMap {
                stops: self.stops.into_boxed_slice(),
                end: Some(end),
                grid: Some(self.m.grid().into()),
            },
            tall: self.tall,
        }
    }
}

pub(crate) fn face_segments(text: &StyledText) -> SmallVec<[Range<usize>; 2]> {
    let len = text.text.len();
    let mut cuts: SmallVec<[usize; 6]> = SmallVec::new();
    cuts.push(0);
    for (r, _) in text.faces.iter() {
        cuts.push((r.start as usize).min(len));
        cuts.push((r.end as usize).min(len));
    }
    cuts.push(len);
    cuts.sort_unstable();
    cuts.dedup();
    cuts.retain(|&mut c| text.text.is_char_boundary(c));
    cuts.windows(2).map(|w| w[0]..w[1]).collect()
}

/// Move face boundaries to cluster ends so letters shape with their marks.
/// Graph strokes keep their own face over the preceding cell.
pub(crate) fn cell_parts(
    text: &str,
    segments: impl IntoIterator<Item = (Range<usize>, StyleId, bool)>,
) -> impl Iterator<Item = (Range<usize>, StyleId, u32)> {
    let mut clusters = text.grapheme_indices(true).peekable();
    let mut segments = segments.into_iter().peekable();
    // A graph stroke can put `drawn` behind `counted` until its own run is emitted.
    let (mut counted, mut drawn) = (0, 0);
    std::iter::from_fn(move || {
        loop {
            let (segment, style, _) = segments.peek()?;
            let start = segment.start.max(drawn);
            if start >= segment.end {
                segments.next();
                continue;
            }
            if start < counted {
                // Only the stroke shares the previous cell. The same face may cover more letters.
                drawn = counted.min(segment.end);
                return Some((start..drawn, *style, 0));
            }
            let (segment, style, graph) = segments.next()?;
            let mut cells = 0;
            while let Some((at, cluster)) = clusters.next_if(|&(at, _)| at < segment.end) {
                cells += u32::from(cluster_cells(cluster).max(1));
                counted = at + cluster.len();
            }
            let stroke = counted > segment.end
                && (graph || segments.peek().is_some_and(|&(_, _, mark_graph)| mark_graph))
                && text[segment.end..counted]
                    .chars()
                    .all(|c| matches!(c, GRAPH_STEM | GRAPH_DOWN | GRAPH_TURN));
            drawn = if stroke { segment.end } else { counted };
            return Some((start..drawn, style, cells));
        }
    })
}

fn offset(text: &str) -> u32 {
    u32_of(text.len())
}

#[cfg(test)]
mod tests {
    use ned_text::Text;

    use super::*;
    use crate::build::TopWins;
    use crate::cache::LineCache;
    use crate::view::Doc;

    fn rng(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }

    fn same(a: &RowContent, b: &RowContent) -> bool {
        a.text == b.text && a.runs == b.runs && a.map == b.map
    }

    #[test]
    fn the_plain_path_matches_the_element_path() {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let alphabet = b"ab  cdefg hij  k";
        for case in 0..2_000 {
            let len = (rng(&mut seed) % 300) as usize;
            let line: String = (0..len)
                .map(|_| alphabet[(rng(&mut seed) % alphabet.len() as u64) as usize] as char)
                .collect();
            let mut spans = Vec::new();
            let mut at = 100;
            while at < 100 + len {
                let gap = (rng(&mut seed) % 5) as usize;
                let width = 1 + (rng(&mut seed) % 9) as usize;
                let style = StyleId((rng(&mut seed) % 3) as u32);
                spans.push(StyleSpan {
                    range: at + gap..at + gap + width,
                    style,
                    colors: LiteralColors {
                        fg: at.is_multiple_of(2).then_some(ned_text::Rgba::rgb(10, 20, 30)),
                        bg: None,
                    },
                });
                at += gap + width;
            }
            let region = 100 + len / 3..100 + len / 2;
            let regions = std::slice::from_ref(&region);
            let wrap = [WrapMode::Char, WrapMode::Word, WrapMode::None][case % 3];
            let params = LayoutParams {
                text_cols: 1 + (rng(&mut seed) % 80) as u32,
                wrap,
                ..LayoutParams::default()
            };
            let hscroll = if wrap == WrapMode::None {
                (rng(&mut seed) % 40) as u32
            } else {
                0
            };
            let text = Text::from(format!("{}\n{line}", "x".repeat(99)).as_str());
            let doc = Doc::new(ned_base::BufferId::default(), &text, ned_base::Version(1));
            let mut cache = LineCache::default();
            let plain = cache.line(&doc, &params, 1).cached;
            assert!(plain.ascii);
            for sub in plain.held() {
                let src = RowSource {
                    line: &plain,
                    start: 100,
                    sub,
                };
                let (mut m1, mut m2) = (TopWins, TopWins);
                let mut p1 = Painter::new(&spans, regions, Some(StyleId(7)), StyleId(9), &mut m1);
                let mut p2 = Painter::new(&spans, regions, Some(StyleId(7)), StyleId(9), &mut m2);
                let m = plain.measure(&params);
                let fast = paint_ascii_row(&src, (&params, &m), hscroll, Some(&mut p1));
                let slow = paint_elements(&src, (&params, &m), hscroll, Some(&mut p2));
                assert!(
                    same(&fast, &slow),
                    "{line:?} row {sub} of {params:?} hscroll {hscroll}"
                );
                let fast = paint_ascii_row(&src, (&params, &m), hscroll, None);
                let slow = paint_elements(&src, (&params, &m), hscroll, None);
                assert!(same(&fast, &slow), "map only: {line:?} row {sub}");
            }
        }
    }
}

pub mod guides {
    //! Indent guides and paragraph direction (UAX #9 P2–P3). Continuation rows
    //! start at the left edge, where guides would cross the text. Extend the same
    //! scan through successive blank lines to keep work linear in the rows shown.

    use std::ops::Range;

    use ned_display::StyleId;
    use ned_display::row::Guide;
    use ned_text::Text;
    use rustc_hash::FxHashMap;
    use swash::text::{BidiClass, Codepoint};

    use crate::conv::u16_of;

    /// Maximum lines to search in each direction for blank-line guides and the active block.
    const NEIGHBOURS: u32 = 200;

    /// The most bytes of a line read for its leading blanks or its first strong character.
    pub(crate) const SCAN: usize = 512;

    const MEMO_LINES: usize = 4096;

    /// The active guide's cell and the lines of the block it runs along.
    pub(crate) type ActiveBlock = (u32, Range<u32>);

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct GuideStyles {
        pub guide: StyleId,
        pub active: StyleId,
    }

    #[derive(Clone, Debug, Default)]
    struct BlankRun {
        blank: Range<u32>,
        above: Option<u32>,
        below: Option<u32>,
    }

    /// The paint memo must clear this when the text or TAB width changes.
    #[derive(Clone, Debug, Default)]
    pub(crate) struct Memo {
        /// A line's leading blanks in cells; `None` for a blank line.
        indents: FxHashMap<u32, Option<u32>>,
        rtl: FxHashMap<u32, bool>,
        run: Option<BlankRun>,
        /// The active block for point's line and the guide step: `(line, step, block)`.
        active: Option<(u32, u32, Option<ActiveBlock>)>,
    }

    impl Memo {
        pub(crate) fn clear(&mut self) {
            *self = Self::default();
        }

        fn indent(&mut self, text: &Text, line: u32, tab_width: u32) -> Option<u32> {
            if let Some(known) = self.indents.get(&line) {
                return *known;
            }
            if self.indents.len() >= MEMO_LINES {
                self.indents.clear();
            }
            let indent = indent_of(text, line, tab_width);
            self.indents.insert(line, indent);
            indent
        }

        pub(crate) fn rtl(&mut self, text: &Text, line: u32) -> bool {
            if let Some(known) = self.rtl.get(&line) {
                return *known;
            }
            if self.rtl.len() >= MEMO_LINES {
                self.rtl.clear();
            }
            let rtl = is_rtl(text, line);
            self.rtl.insert(line, rtl);
            rtl
        }

        /// Use the smaller neighbouring indent across blank lines. A missing neighbour
        /// within the scan limit counts as zero.
        pub(crate) fn guide_indent(&mut self, text: &Text, line: u32, tab_width: u32) -> u32 {
            if let Some(own) = self.indent(text, line, tab_width) {
                return own;
            }
            let mut run = self.run.take().unwrap_or_default();
            let joins = run.blank.contains(&line)
                || (line == run.blank.end && run.below.is_none())
                || (line + 1 == run.blank.start && run.above.is_none());
            if joins {
                run.blank = run.blank.start.min(line)..run.blank.end.max(line + 1);
            } else {
                run = BlankRun {
                    blank: line..line + 1,
                    above: None,
                    below: None,
                };
            }
            while run.above.is_none() && run.blank.start > 0 && line + 1 - run.blank.start <= NEIGHBOURS {
                let up = run.blank.start - 1;
                match self.indent(text, up, tab_width) {
                    Some(indent) => run.above = Some(indent),
                    None => run.blank.start = up,
                }
            }
            let lines = text.line_count();
            while run.below.is_none() && run.blank.end < lines && run.blank.end - line <= NEIGHBOURS {
                match self.indent(text, run.blank.end, tab_width) {
                    Some(indent) => run.below = Some(indent),
                    None => run.blank.end += 1,
                }
            }
            let above = run.above.filter(|_| line + 1 - run.blank.start <= NEIGHBOURS);
            let below = run.below.filter(|_| run.blank.end - line <= NEIGHBOURS);
            self.run = Some(run);
            above.unwrap_or(0).min(below.unwrap_or(0))
        }

        /// The innermost guide at point extends over blank lines and lines indented past it.
        pub(crate) fn active_block(
            &mut self,
            text: &Text,
            at: u32,
            (tab_width, step): (u32, u32),
        ) -> Option<ActiveBlock> {
            if let Some((line, s, block)) = &self.active
                && (*line, *s) == (at, step)
            {
                return block.clone();
            }
            let block = self.find_block(text, at, (tab_width, step));
            self.active = Some((at, step, block.clone()));
            block
        }

        fn find_block(&mut self, text: &Text, at: u32, (tab_width, step): (u32, u32)) -> Option<ActiveBlock> {
            let step = step.max(1);
            let indent = self.guide_indent(text, at, tab_width);
            if indent == 0 {
                return None;
            }
            let col = (indent.div_ceil(step) - 1) * step;
            let deep =
                |memo: &mut Self, line: u32| memo.indent(text, line, tab_width).is_none_or(|i| i > col);
            let mut first = at;
            while first > 0 && at - first < NEIGHBOURS && deep(self, first - 1) {
                first -= 1;
            }
            let lines = text.line_count();
            let mut last = at;
            while last + 1 < lines && last - at < NEIGHBOURS && deep(self, last + 1) {
                last += 1;
            }
            Some((col, first..last + 1))
        }
    }

    fn indent_of(text: &Text, line: u32, tab_width: u32) -> Option<u32> {
        let range = text.line_range(line);
        // The byte limit can split a character, but a rope slice must end on a boundary.
        let end = text.floor_char_boundary(range.end.min(range.start + SCAN));
        let tab = tab_width.max(1);
        let mut cells = 0u32;
        for chunk in text.chunks(range.start..end) {
            for b in chunk.bytes() {
                match b {
                    b' ' => cells += 1,
                    b'\t' => cells = (cells / tab + 1) * tab,
                    b'\n' | b'\r' => return None,
                    _ => return Some(cells),
                }
            }
        }
        // If the scan stopped short, the line may have text beyond the blanks counted so far.
        (end < range.end).then_some(cells)
    }

    pub(crate) fn guides(
        line: u32,
        indent: u32,
        (step, hscroll, text_cols): (u32, u32, u32),
        active: Option<&(u32, Range<u32>)>,
        styles: GuideStyles,
    ) -> Option<Box<[Guide]>> {
        let step = step.max(1);
        let shown: Vec<Guide> = (0..indent.div_ceil(step))
            .map(|level| level * step)
            .filter(|col| *col >= hscroll && col - hscroll < text_cols)
            .map(|col| {
                let on = active.is_some_and(|(at, lines)| *at == col && lines.contains(&line));
                Guide {
                    col: u16_of(col - hscroll),
                    active: on,
                    style: if on { styles.active } else { styles.guide },
                }
            })
            .collect();
        (!shown.is_empty()).then(|| shown.into_boxed_slice())
    }

    /// Default to left-to-right if the scan ends before the first strong character.
    pub(crate) fn is_rtl(text: &Text, line: u32) -> bool {
        let range = text.line_range(line);
        let end = text.floor_char_boundary(range.end.min(range.start + SCAN));
        text.chunks(range.start..end)
            .find_map(first_strong_rtl)
            .unwrap_or(false)
    }

    /// ASCII letters are L. All other ASCII characters are weak or neutral.
    pub(crate) fn first_strong_rtl(s: &str) -> Option<bool> {
        let bytes = s.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if b.is_ascii() {
                if b.is_ascii_alphabetic() {
                    return Some(false);
                }
                i += 1;
                continue;
            }
            let rest = s.get(i..).unwrap_or_default();
            for c in rest.chars() {
                match c.bidi_class() {
                    BidiClass::L => return Some(false),
                    BidiClass::R | BidiClass::AL => return Some(true),
                    _ => {}
                }
            }
            return None;
        }
        None
    }
}
