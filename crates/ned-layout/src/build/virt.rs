// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Virtual rows and fillers get no line numbers or whitespace marks. A fold can
//! show the first hidden line's number but its stop is at the end of the last one.

use std::ops::Range;

use ned_base::Pos;
use ned_display::{Advance, DisplayRow, HitTarget, RowKind, RowMap, RunFlags, StyleId};
use ned_text::{StyledText, VRow};
use smallvec::SmallVec;
use unicode_segmentation::UnicodeSegmentation;

use super::StyleMerge;
use super::runs::{RowContent, blank_stop, cell_parts, face_segments, style_over};
use crate::conv::{u16_of, u32_of};
use crate::params::LayoutParams;
use crate::view::VirtualBlock;

/// Earlier faces win. An appended face supplies only what they leave unset.
pub(crate) fn text_style(merge: &mut dyn StyleMerge, text: &StyledText, at: u32, base: StyleId) -> StyleId {
    text.faces
        .iter()
        .rev()
        .filter(|(r, _)| r.contains(&at))
        .fold(base, |under, &(_, face)| {
            let over = merge.face(face);
            style_over(merge, under, over)
        })
}

/// Cut at a cluster boundary. The ellipsis inherits the last retained character's
/// style, or `base` if none fit. Returns the cells drawn.
pub(crate) fn styled_runs(
    content: &mut RowContent,
    text: &StyledText,
    (x, max): (u32, u32),
    grid: Advance,
    base: StyleId,
    merge: &mut dyn StyleMerge,
    over: Option<(Range<usize>, StyleId)>,
) -> u32 {
    if max == 0 {
        return 0;
    }
    let total = text_cells(&text.text);
    let fits = total <= max;
    let mut kept_end = text.text.len();
    if !fits {
        let mut used = 0;
        kept_end = 0;
        for (at, cells) in cluster_spans(&text.text) {
            if used + cells > max - 1 {
                break;
            }
            used += cells;
            kept_end = at.1;
        }
    }
    let mut cx = x;
    let mut last_style = base;
    let segments = face_segments(text);
    let segments = segments
        .iter()
        .flat_map(|segment| split_by(segment, over.as_ref()))
        .map(|(segment, covered)| (segment.start..segment.end.min(kept_end), covered))
        .take_while(|(segment, _)| !segment.is_empty())
        .map(|(segment, covered)| {
            let mut style = text_style(merge, text, u32_of(segment.start), base);
            if let Some((_, over)) = over.as_ref().filter(|_| covered) {
                style = merge.merge(style, *over);
            }
            (segment, style, merge.is_graph(style))
        });
    for (segment, style, cells) in cell_parts(&text.text, segments) {
        let s = &text.text[segment];
        let (px, w) = grid.span(cx, cells);
        content.push(s, (px, w, cells), style, RunFlags::VIRTUAL);
        last_style = style;
        cx += cells;
    }
    if !fits {
        let (px, w) = grid.span(cx, 1);
        content.push(
            "…",
            (px, w, 1),
            last_style,
            RunFlags::VIRTUAL | RunFlags::ELLIPSIS,
        );
        cx += 1;
    }
    cx - x
}

fn split_by(
    segment: &Range<usize>,
    over: Option<&(Range<usize>, StyleId)>,
) -> SmallVec<[(Range<usize>, bool); 3]> {
    let clamp = |at: usize| at.clamp(segment.start, segment.end);
    let (from, to) = over.map_or((segment.end, segment.end), |(over, _)| {
        (clamp(over.start), clamp(over.end))
    });
    [
        (segment.start..from, false),
        (from..to, true),
        (to..segment.end, false),
    ]
    .into_iter()
    .filter(|(part, _)| !part.is_empty())
    .collect()
}

/// The byte range of `text` covered by `cells`, including whole clusters at both edges.
pub(crate) fn cell_bytes(text: &str, cells: &Range<u32>) -> Range<usize> {
    let mut x = 0;
    let mut from = None;
    for ((start, _), w) in cluster_spans(text) {
        if x >= cells.end {
            return from.unwrap_or(start)..start;
        }
        if from.is_none() && x + w > cells.start {
            from = Some(start);
        }
        x += w;
    }
    from.unwrap_or(text.len())..text.len()
}

/// The width of `text` in cells, counting a TAB as one cell.
pub(crate) fn text_cells(text: &str) -> u32 {
    cluster_spans(text).map(|(_, cells)| cells).sum()
}

pub(crate) fn cluster_spans(s: &str) -> impl Iterator<Item = ((usize, usize), u32)> + '_ {
    s.grapheme_indices(true)
        .map(|(i, g)| ((i, i + g.len()), u32::from(ned_display::cluster_cells(g).max(1))))
}

/// Each row start is a byte offset and an x in cells. Only the first row is indented.
pub(crate) fn wrapped_rows(row: &VRow, cols: u32) -> SmallVec<[(usize, u32); 2]> {
    let cols = cols.max(1);
    let indent = u32::from(row.indent).min(cols.saturating_sub(1));
    let mut starts: SmallVec<[(usize, u32); 2]> = SmallVec::new();
    starts.push((0, indent));
    let mut x = indent;
    for ((at, _), cells) in cluster_spans(&row.text.text) {
        if x + cells > cols && x > 0 {
            starts.push((at, 0));
            x = 0;
        }
        x += cells;
    }
    starts
}

pub fn virtual_rows(row: &VRow, cols: u32) -> u32 {
    u32_of(wrapped_rows(row, cols).len())
}

pub(crate) fn block_rows_of(block: &VirtualBlock, cols: u32) -> u32 {
    if !block.wrap {
        return u32_of(block.rows.len());
    }
    block.rows.iter().map(|row| virtual_rows(row, cols)).sum()
}

pub(crate) fn block_at_row(blocks: &[VirtualBlock], mut n: u32, cols: u32) -> Option<(&VirtualBlock, u32)> {
    for block in blocks {
        let rows = block_rows_of(block, cols);
        if n < rows {
            return Some((block, n));
        }
        n -= rows;
    }
    None
}

pub(crate) struct VirtualPlace {
    pub(crate) line: u32,
    pub(crate) idx: u32,
    /// The anchor line's end, where a click lands by default.
    pub(crate) anchor: Pos,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RowRegion {
    pub(crate) cells: Range<u32>,
    pub(crate) past_end: bool,
    pub(crate) style: StyleId,
}

/// `k` counts wrapped rows within this decoration. `place.idx` counts from the block start.
pub(crate) fn virtual_row(
    block: &VirtualBlock,
    mut k: u32,
    place: &VirtualPlace,
    params: &LayoutParams,
    merge: &mut dyn StyleMerge,
    over: Option<&RowRegion>,
) -> DisplayRow {
    let kind = RowKind::Virtual {
        line: place.line,
        idx: place.idx,
        decor_row: k,
    };
    let cols = params.text_cols;
    let mut content = empty_content();
    let mut extend = None;
    for row in block.rows.iter() {
        let starts = if block.wrap {
            wrapped_rows(row, cols)
        } else {
            SmallVec::from_slice(&[(0, u32::from(row.indent))])
        };
        let n = u32::try_from(starts.len()).unwrap_or(1);
        if k >= n {
            k -= n;
            continue;
        }
        let base = row.face.map_or(StyleId::DEFAULT, |f| merge.face(f));
        let (from, x) = starts[k as usize];
        let to = starts.get(k as usize + 1).map_or(row.text.text.len(), |s| s.0);
        let piece = sub_text(&row.text, from..to);
        let covered = over.map(|r| (cell_bytes(&piece.text, &r.cells), r.style));
        styled_runs(
            &mut content,
            &piece,
            (x, cols.saturating_sub(x)),
            params.grid(),
            base,
            merge,
            covered,
        );
        if row.extend && row.face.is_some() {
            extend = Some(base);
        }
        if let Some(region) = over.filter(|r| r.past_end) {
            extend = Some(match extend {
                Some(under) => merge.merge(under, region.style),
                None => region.style,
            });
        }
        break;
    }
    let target = HitTarget::Virtual {
        decor: block.decor,
        idx: place.idx,
        anchor: place.anchor,
        col: 0,
    };
    finish(content, kind, params, target, extend)
}

pub(crate) fn placeholder_row(
    (first, last): (u32, u32),
    text: Option<&StyledText>,
    stop: Pos,
    params: &LayoutParams,
    merge: &mut dyn StyleMerge,
) -> DisplayRow {
    let mut content = empty_content();
    if let Some(text) = text {
        styled_runs(
            &mut content,
            text,
            (0, params.text_cols),
            params.grid(),
            StyleId::DEFAULT,
            merge,
            None,
        );
    }
    for run in &mut content.runs {
        // Clicks on the placeholder target the hidden lines, not decoration text.
        run.flags.remove(RunFlags::VIRTUAL);
    }
    finish(
        content,
        RowKind::Fold { first, last },
        params,
        HitTarget::Pos(stop),
        None,
    )
}

/// `u32::MAX` means before the first line.
pub(crate) fn filler_row(after_line: u32, style: StyleId, target: Pos, params: &LayoutParams) -> DisplayRow {
    let extend = (style != StyleId::DEFAULT).then_some(style);
    finish(
        empty_content(),
        RowKind::Filler { after_line },
        params,
        HitTarget::Pos(target),
        extend,
    )
}

fn empty_content() -> RowContent {
    RowContent {
        text: String::new(),
        runs: Vec::new(),
        map: RowMap::default(),
        tall: None,
    }
}

fn finish(
    content: RowContent,
    kind: RowKind,
    params: &LayoutParams,
    target: HitTarget,
    extend: Option<StyleId>,
) -> DisplayRow {
    let mut row = DisplayRow::new(kind, u16_of(params.cell_h), u16_of(params.baseline));
    row.text = content.text.into_boxed_str();
    row.runs = content.runs.into_boxed_slice();
    row.extend = extend;
    row.map = RowMap {
        stops: Box::new([blank_stop(params, target)]),
        end: match target {
            HitTarget::Pos(p) => Some(p),
            _ => None,
        },
        grid: Some(params.grid().into()),
    };
    row.sealed()
}

pub(crate) fn sub_text(text: &StyledText, range: Range<usize>) -> StyledText {
    if range.start == 0 && range.end == text.text.len() {
        return text.clone();
    }
    let (from, to) = (
        u32::try_from(range.start).unwrap_or(0),
        u32::try_from(range.end).unwrap_or(0),
    );
    let faces: Vec<_> = text
        .faces
        .iter()
        .filter(|(r, _)| r.start < to && r.end > from)
        .map(|(r, f)| (r.start.max(from) - from..r.end.min(to) - from, *f))
        .collect();
    StyledText {
        text: text.text[range].into(),
        faces: faces.into(),
    }
}

#[cfg(test)]
mod tests {
    use ned_base::FaceId;

    use super::*;

    const GRAPH_FACE: FaceId = FaceId(99);

    struct Tagged;

    impl StyleMerge for Tagged {
        fn merge(&mut self, under: StyleId, over: StyleId) -> StyleId {
            StyleId(under.0 * 100 + over.0)
        }

        fn is_graph(&self, style: StyleId) -> bool {
            style == StyleId(GRAPH_FACE.0)
        }
    }

    #[test]
    fn a_face_from_inside_a_cluster_keeps_the_cells_of_the_letters_after_it() {
        type Run<'a> = (&'a str, u32, u32);
        type Case<'a> = (&'a str, FaceId, &'a [Run<'a>], &'a str);
        let cases: [Case<'_>; 3] = [
            (
                "x\u{329}y",
                GRAPH_FACE,
                &[("x", 0, 1), ("\u{329}", 8, 0), ("y", 8, 1)],
                "the graph stroke takes no cell, the y its own",
            ),
            (
                "x\u{329}y",
                FaceId(7),
                &[("x\u{329}", 0, 1), ("y", 8, 1)],
                "in ordinary text the same mark stays with the x",
            ),
            (
                "x\u{301}y",
                FaceId(7),
                &[("x\u{301}", 0, 1), ("y", 8, 1)],
                "the accent stays in the x's cluster, the y keeps its cell",
            ),
        ];
        for (text, face, expected, why) in cases {
            let text = StyledText {
                text: text.into(),
                faces: [(1..4, face)].into(),
            };
            let mut content = empty_content();
            let drawn = styled_runs(
                &mut content,
                &text,
                (0, 2),
                LayoutParams::default().grid(),
                StyleId::DEFAULT,
                &mut Tagged,
                None,
            );
            assert_eq!(drawn, 2, "{why}");
            let runs: Vec<Run<'_>> = content
                .runs
                .iter()
                .map(|r| {
                    (
                        &content.text[r.text.0 as usize..r.text.1 as usize],
                        r.x,
                        u32::from(r.cells),
                    )
                })
                .collect();
            assert_eq!(runs, expected, "{why}");
        }
    }
}
