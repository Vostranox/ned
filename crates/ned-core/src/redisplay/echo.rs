// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;

use ned_display::{DisplayRow, MetricsTable, RectPx, RowKind, StyleId};
use ned_text::cluster_cells;
use unicode_segmentation::UnicodeSegmentation;

use super::RowParts;
use crate::prompt::echo::{EchoLook, EchoTag};
use crate::registry::{RegisterError, Registrar};

/// Leave a margin after the right-aligned count.
const RIGHT_RESERVED: u32 = 1;
const RIGHT_GAP: u32 = 2;

/// Styles over byte ranges of a message's text.
type Spans = Vec<(Range<usize>, StyleId)>;

const TAB_CELLS: u32 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WrappedRow<'a> {
    pub(crate) text: &'a str,
    /// The display column of the row's start in its line, which places the row's TAB stops.
    pub(crate) col: u32,
}

/// Always take a whole cluster, even if it exceeds the row width.
/// Both sizing (`prompt::echo`) and drawing use this iterator so they agree on row breaks.
pub(crate) fn wrap(line: &str, cols: u32) -> impl Iterator<Item = WrappedRow<'_>> {
    let cols = cols.max(1);
    let (mut rest, mut col, mut done) = (line, 0_u32, false);
    std::iter::from_fn(move || {
        if done {
            return None;
        }
        let start = col;
        let mut end = rest.len();
        for (i, cluster) in rest.grapheme_indices(true) {
            let w = cells_at(cluster, col);
            if col - start + w > cols && i > 0 {
                end = i;
                break;
            }
            col += w;
        }
        let (text, next) = rest.split_at(end);
        rest = next;
        done = rest.is_empty();
        Some(WrappedRow { text, col: start })
    })
}

fn cells_at(cluster: &str, col: u32) -> u32 {
    if cluster == "\t" {
        TAB_CELLS - col % TAB_CELLS
    } else {
        u32::from(cluster_cells(cluster))
    }
}

fn cells(text: &str) -> u32 {
    text.graphemes(true).map(|c| u32::from(cluster_cells(c))).sum()
}

/// Reserve space for the ellipsis only when truncating, so an exact fit stays whole.
pub(crate) fn one_row(mut text: String, cols: u32) -> String {
    let (mut col, mut end) = (0, 0);
    for (at, cluster) in text.grapheme_indices(true) {
        col += cells_at(cluster, col);
        if col > cols || cluster.contains(['\n', '\r']) {
            text.truncate(end);
            text.push('…');
            break;
        }
        if col < cols {
            end = at + cluster.len();
        }
    }
    text
}

fn expand_tabs(row: WrappedRow<'_>) -> Cow<'_, str> {
    if !row.text.contains('\t') {
        return Cow::Borrowed(row.text);
    }
    let mut out = String::with_capacity(row.text.len() + 8);
    let mut col = row.col;
    for cluster in row.text.graphemes(true) {
        let w = cells_at(cluster, col);
        if cluster == "\t" {
            out.extend(std::iter::repeat_n(' ', w as usize));
        } else {
            out.push_str(cluster);
        }
        col += w;
    }
    Cow::Owned(out)
}

pub(crate) fn message_rows(
    message: Option<&str>,
    look: Option<&EchoLook>,
    rect: RectPx,
    rows: u32,
    style: StyleId,
    metrics: &MetricsTable,
) -> Vec<Arc<DisplayRow>> {
    let width = metrics.cols_in(rect.w).max(1);
    let rows = usize::try_from(rows.max(1)).unwrap_or(1);
    let mut message = Cow::Borrowed(message.unwrap_or(""));
    let mut spans: Spans = look
        .map(|look| {
            look.faces
                .iter()
                .map(|(range, face)| (range.clone(), crate::face::single(*face)))
                .collect()
        })
        .unwrap_or_default();
    let tag = look.and_then(|look| Some((look.right?, look.tag?)));
    if let Some((right, tag)) = tag {
        match tagged(&message, (right, tag), &spans, (style, width), metrics) {
            Some(Ok(drawn)) => return drawn.into_iter().take(rows).map(Arc::new).collect(),
            Some(Err((text, moved))) => (message, spans) = (Cow::Owned(text), moved),
            None => {}
        }
    } else if let Some(row) = look.and_then(|look| right_aligned(&message, look.right?, &spans, width)) {
        return vec![Arc::new(super::styled_row(
            RowKind::Echo,
            &row.0,
            &row.1,
            style,
            width,
            metrics,
        ))];
    }
    let mut line_start = 0;
    let shown = message
        .split('\n')
        .flat_map(|line| {
            let mut at = line_start;
            line_start += line.len() + 1;
            wrap(line, width).map(move |row| {
                let from = at;
                at += row.text.len();
                (from, row)
            })
        })
        .take(rows);
    shown
        .map(|(from, row)| {
            let text = expand_tabs(row);
            // Expanding tabs invalidates byte offsets, so draw those rows plain.
            let row_spans: Spans = match &text {
                Cow::Borrowed(shown) if !spans.is_empty() => {
                    let to = from + shown.len();
                    clipped(&spans, from..to, 0)
                }
                Cow::Borrowed(_) | Cow::Owned(_) => Vec::new(),
            };
            Arc::new(super::styled_row(
                RowKind::Echo,
                &text,
                &row_spans,
                style,
                width,
                metrics,
            ))
        })
        .collect()
}

/// Keep the count whole, even if it needs its own row. Omit a tag that cannot fit.
/// `Err` supplies text and adjusted spans to wrap without the tag. Invalid ranges give `None`.
fn tagged(
    message: &str,
    (right, tag): (usize, EchoTag),
    spans: &[(Range<usize>, StyleId)],
    (style, width): (StyleId, u32),
    metrics: &MetricsTable,
) -> Option<Result<Vec<DisplayRow>, (String, Spans)>> {
    let (before, tag_text, rest) = (
        message.get(..right)?,
        message.get(right..tag.end)?,
        message.get(tag.end..)?,
    );
    let left = before.trim_end();
    let count = rest.trim_start();
    let count_at = message.len() - count.len();
    let (left_cells, count_cells) = (cells(left), cells(count));
    let count_room = if count.is_empty() {
        0
    } else {
        RIGHT_GAP + count_cells
    };
    let prose = tag
        .prose
        .zip(metrics.prose.as_deref())
        .map(|(style, prose)| (prose, style, tag.pct));
    let width_of = ned_layout::tag_width(tag_text, prose, metrics.grid());
    let single = !message.contains(['\n', '\t']);
    let mut drawn = Vec::new();
    let mut last = 0;
    if single && left_cells + count_room + RIGHT_RESERVED > width {
        let mut from = 0;
        for row in wrap(left, width) {
            if from > 0 {
                let before = &left[last..from];
                let row_spans = clipped(spans, last..from, 0);
                drawn.push(super::styled_row(
                    RowKind::Echo,
                    before,
                    &row_spans,
                    style,
                    width,
                    metrics,
                ));
            }
            last = from;
            from += row.text.len();
        }
    }
    let last_cells = cells(&left[last..]);
    let room = |left: u32, tag: u32| {
        left + if tag > 0 { RIGHT_GAP + tag } else { 0 } + count_room + RIGHT_RESERVED <= width
    };
    let own = single && !count.is_empty() && !room(last_cells, 0) && count_cells + RIGHT_RESERVED <= width;
    let last_cells = if own { 0 } else { last_cells };
    let with_tag = single && !tag_text.is_empty() && room(last_cells, width_of.cells);
    if !own && !with_tag && !(single && room(last_cells, 0)) {
        let mut text = left.to_owned();
        let mut moved = clipped(spans, 0..left.len(), 0);
        if !count.is_empty() {
            text.push_str("  ");
            moved.extend(clipped(spans, count_at..message.len(), text.len()));
            text.push_str(count);
        }
        return Some(Err((text, moved)));
    }
    let mut parts = RowParts::default();
    if own {
        let row_spans = clipped(spans, last..left.len(), 0);
        drawn.push(super::styled_row(
            RowKind::Echo,
            &left[last..],
            &row_spans,
            style,
            width,
            metrics,
        ));
    } else {
        parts.push(
            &left[last..],
            &clipped(spans, last..left.len(), 0),
            style,
            (0, last_cells),
            metrics,
        );
    }
    if with_tag {
        let end = width - RIGHT_RESERVED - count_room;
        let tag_spans = clipped(spans, right..tag.end, 0);
        match prose {
            Some(_) => {
                let tag_style = tag_spans.last().map_or(style, |(_, style)| *style);
                let right_px = metrics.col_x(end);
                let w = (f64::from(width_of.px) + 0.5) as u32;
                let x = right_px.saturating_sub(w);
                parts.push_prose(tag_text, tag_style, (x, w, width_of.cells));
            }
            None => {
                let at = end - width_of.cells;
                parts.push(tag_text, &tag_spans, style, (at, width_of.cells), metrics);
            }
        }
    }
    if !count.is_empty() {
        let at = width - RIGHT_RESERVED - count_cells;
        let count_spans = clipped(spans, count_at..message.len(), 0);
        parts.push(count, &count_spans, style, (at, count_cells), metrics);
    }
    drawn.push(parts.into_row(RowKind::Echo, style, metrics));
    Some(Ok(drawn))
}

fn clipped(spans: &[(Range<usize>, StyleId)], from: Range<usize>, to: usize) -> Spans {
    spans
        .iter()
        .filter(|(range, _)| range.start < from.end && range.end > from.start)
        .map(|(range, style)| {
            let (start, end) = (range.start.max(from.start), range.end.min(from.end));
            (start - from.start + to..end - from.start + to, *style)
        })
        .collect()
}

fn right_aligned(
    message: &str,
    right: usize,
    spans: &[(Range<usize>, StyleId)],
    width: u32,
) -> Option<(String, Spans)> {
    let (left, tail) = (message.get(..right)?, message.get(right..)?);
    if message.contains(['\n', '\t']) {
        return None;
    }
    let left = left.trim_end();
    let (left_cells, tail_cells) = (cells(left), cells(tail));
    let used = left_cells + RIGHT_GAP + tail_cells + RIGHT_RESERVED;
    if used > width {
        return None;
    }
    let pad = width - RIGHT_RESERVED - left_cells - tail_cells;
    let shift = left.len() + pad as usize;
    let mut row = String::with_capacity(shift + tail.len());
    row.push_str(left);
    row.extend(std::iter::repeat_n(' ', pad as usize));
    row.push_str(tail);
    let moved = spans
        .iter()
        .flat_map(|(range, style)| {
            let before = (range.start < left.len()).then(|| (range.start..range.end.min(left.len()), *style));
            let after = (range.end > right).then(|| {
                (
                    range.start.max(right) - right + shift..range.end - right + shift,
                    *style,
                )
            });
            [before, after]
        })
        .flatten()
        .collect();
    Some((row, moved))
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_row_respects_echo_tab_stops_clusters_and_line_breaks() {
        assert_eq!(one_row("a\tb".into(), 9), "a\tb");
        assert_eq!(one_row("a\tb".into(), 8), "a…");
        assert_eq!(one_row("a界b".into(), 3), "a…");
        assert_eq!(one_row("e\u{301}ab".into(), 2), "e\u{301}…");
        assert_eq!(one_row("one\ntwo".into(), 8), "one…");
    }

    #[test]
    fn messages_are_drawn_on_the_rows_they_are_measured_to_take() {
        let metrics = MetricsTable::fixed(8, 20, 15);
        let rect = |cols: u32| RectPx {
            x: 0,
            y: 0,
            w: cols * 8,
            h: 200,
        };
        let rows: Vec<&str> = wrap("ab本本", 3).map(|row| row.text).collect();
        assert_eq!(
            rows,
            ["ab", "本", "本"],
            "a wide cluster that does not fit starts a row"
        );
        for (message, cols) in [
            ("ab本本", 3),
            ("a\tb\tc", 9),
            ("\tx", 8),
            ("", 4),
            ("x\u{1b}y", 2),
        ] {
            let measured = wrap(message, cols).count();
            let drawn = message_rows(Some(message), None, rect(cols), 10, StyleId::DEFAULT, &metrics);
            assert_eq!(drawn.len(), measured, "{message:?} at {cols}");
            let cells: u32 = drawn
                .iter()
                .flat_map(|row| row.runs.iter())
                .map(|run| u32::from(run.cells))
                .sum();
            let expected: u32 = wrap(message, cols)
                .map(|row| {
                    expand_tabs(row)
                        .graphemes(true)
                        .map(|g| cells_at(g, 0))
                        .sum::<u32>()
                })
                .sum();
            assert_eq!(cells, expected, "{message:?}: every cluster drawn");
        }
        let tabs = message_rows(Some("a\tb"), None, rect(20), 1, StyleId::DEFAULT, &metrics);
        assert_eq!(
            &*tabs[0].text, "a       b",
            "a TAB is drawn as the spaces to its stop"
        );
    }
}
