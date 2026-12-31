// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Rescue rows use literal colours so they need no faces from the core's style table.

use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;

use ned_display::{
    DisplayRow, FloatSnap, FrameSnap, MetricsTable, RectPx, Rgba, RowKind, Run, RunFlags, StyleId,
    cluster_cells,
};
use unicode_segmentation::UnicodeSegmentation;

/// Above the core's popups, pickers and toasts.
pub(crate) const Z_PREEDIT: u16 = 900;

/// Above everything.
pub(crate) const Z_RESCUE: u16 = 1000;

pub(crate) fn cells(text: &str) -> u32 {
    text.graphemes(true).map(|g| u32::from(cluster_cells(g))).sum()
}

pub(crate) fn text_row(text: &str, width: u32, colors: (Rgba, Rgba), metrics: &MetricsTable) -> DisplayRow {
    let blanks = width.saturating_sub(cells(text)) as usize;
    let mut padded = String::with_capacity(text.len() + blanks);
    padded.push_str(text);
    padded.extend(std::iter::repeat_n(' ', blanks));
    let run = run(
        &padded,
        0..padded.len(),
        0,
        StyleId::DEFAULT,
        Some(colors),
        metrics,
    );
    sealed_row(padded, vec![run], metrics)
}

/// Match `decor::preedit::styled` in the core. The segment is a byte range.
pub(crate) fn styled_row(
    text: &str,
    segment: Option<Range<usize>>,
    (style, segment_style): (StyleId, StyleId),
    metrics: &MetricsTable,
) -> DisplayRow {
    let spans = match segment {
        Some(segment) if !segment.is_empty() => vec![
            (0..segment.start, style),
            (segment.clone(), segment_style),
            (segment.end..text.len(), style),
        ],
        _ => vec![(0..text.len(), style)],
    };
    let mut col = 0;
    let runs = spans
        .into_iter()
        .filter(|(range, _)| !range.is_empty())
        .map(|(range, style)| {
            let run = run(text, range, col, style, None, metrics);
            col += u32::from(run.cells);
            run
        })
        .collect();
    sealed_row(text.to_owned(), runs, metrics)
}

fn run(
    text: &str,
    range: Range<usize>,
    col: u32,
    style: StyleId,
    colors: Option<(Rgba, Rgba)>,
    metrics: &MetricsTable,
) -> Run {
    let part = &text[range.clone()];
    let used = cells(part);
    let mut flags = RunFlags::empty();
    if part.is_ascii() {
        flags |= RunFlags::ASCII;
    } else if part.graphemes(true).any(|g| cluster_cells(g) == 2) {
        flags |= RunFlags::WIDE;
    }
    let byte = |b: usize| u32::try_from(b).unwrap_or(u32::MAX);
    let (x, w) = metrics.span(col, used);
    Run {
        x,
        w,
        cells: u16::try_from(used).unwrap_or(u16::MAX),
        text: (byte(range.start), byte(range.end)),
        style,
        fg: colors.map(|c| c.0),
        bg: colors.map(|c| c.1),
        flags,
        marks: StyleId::DEFAULT,
    }
}

fn sealed_row(text: String, runs: Vec<Run>, metrics: &MetricsTable) -> DisplayRow {
    let mut row = DisplayRow::new(RowKind::Float, metrics.cell_h, metrics.baseline);
    row.runs = runs.into_boxed_slice();
    row.text = text.into_boxed_str();
    row.sealed()
}

pub(crate) fn float(z: u16, rect: RectPx, rows: Vec<DisplayRow>, border: u8) -> FloatSnap {
    FloatSnap {
        z,
        rect,
        border: (border > 0).then_some((StyleId::DEFAULT, border)),
        rows: rows.into_iter().map(Arc::new).collect(),
        scrollbar: None,
        view: None,
        source: None,
        bar: StyleId::DEFAULT,
        radius: 0,
        shadow: None,
        padding_px: 0,
        fill: StyleId::DEFAULT,
        pane: None,
        terminal: None,
        images: Vec::new(),
    }
}

pub(crate) fn with_floats<'f>(frame: &'f FrameSnap, extra: &[Arc<FloatSnap>]) -> Cow<'f, FrameSnap> {
    if extra.is_empty() {
        return Cow::Borrowed(frame);
    }
    // The clone shares the views, echo area and existing floats by Arc.
    let mut covered = frame.clone();
    covered.floats.extend(extra.iter().cloned());
    Cow::Owned(covered)
}
