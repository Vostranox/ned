// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Inline diagnostics cover visible lines. Only point's line shows every severity.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, ColumnUnit, Pos, ViewId};
use ned_core::Editor;
use ned_core::decor;
use ned_core::diagnostics::map::current;
use ned_core::diagnostics::{DiagTags, Diagnostic, Severity};
use ned_core::option::{TAB_WIDTH, opt};
use ned_text::{DecorKind, DecorScope, Decoration, EolStyle, Gravity, Placement, StyledText, Text, VRow};
use rustc_hash::FxHashMap;

use super::{Faces, INLINE, INLINE_POSITION, enabled, faces};
use crate::util::merge_lines;

pub const NAMESPACE: &str = "diagnostics-inline";

const PADDING: &str = "   ";

/// The lines around point annotated in a window that was not laid out yet.
const UNSHOWN_REACH: u32 = 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Position {
    Eol,
    Below,
    Sideline,
}

impl Position {
    fn named(name: &str) -> Position {
        match name {
            "below" => Position::Below,
            "sideline" => Position::Sideline,
            _ => Position::Eol,
        }
    }
}

#[derive(Default)]
struct PointLines(FxHashMap<BufferId, u32>);

pub(super) fn forget(ed: &mut Editor, b: BufferId) {
    if let Some(lines) = ed.ext.get_mut::<PointLines>() {
        lines.0.remove(&b);
    }
}

pub(crate) fn point_moved(ed: &mut Editor, b: BufferId) {
    let line = point_line(ed, b);
    let known = ed.ext.get_or_default::<PointLines>().0.get(&b).copied();
    if line != known {
        reannotate(ed, b);
    }
}

/// Annotations are shared across windows, so the selected window's point wins when it shows `b`.
fn point_line(ed: &Editor, b: BufferId) -> Option<u32> {
    let view = ed.views.get(ed.view_showing(b)?)?;
    let text = ed.buffers.get(b)?.text();
    Some(text.line_of(view.sels.primary().head))
}

pub(crate) fn reannotate(ed: &mut Editor, b: BufferId) {
    let ns = decor::namespace(ed, NAMESPACE);
    let faces = faces(ed);
    let line = point_line(ed, b);
    match line {
        Some(line) => ed.ext.get_or_default::<PointLines>().0.insert(b, line),
        None => ed.ext.get_or_default::<PointLines>().0.remove(&b),
    };
    let on = enabled(ed) && opt(ed, INLINE, b, ViewId::default());
    let snapshot = current(ed);
    let diags = if on { snapshot.of(b) } else { &[] };
    let position = Position::named(&opt(ed, INLINE_POSITION, b, ViewId::default()));
    let tab = opt(ed, TAB_WIDTH, b, ViewId::default()).max(1);
    let lines = shown_lines(ed, b);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let style = Style {
        faces,
        position,
        point_line: line,
        tab,
    };
    let annotations = if diags.is_empty() {
        Vec::new()
    } else {
        annotations(buffer.text(), diags, &lines, &style)
    };
    buffer.derived().decor.replace(ns, None, annotations);
}

fn shown_lines(ed: &Editor, b: BufferId) -> Vec<Range<u32>> {
    let Some(text) = ed.buffers.get(b).map(|buffer| buffer.text()) else {
        return Vec::new();
    };
    let mut lines: Vec<Range<u32>> = ed
        .views
        .iter()
        .filter(|(_, v)| v.buffer == b)
        .map(|(_, v)| match &v.visible {
            Some(visible) => visible.first_line..visible.last_line + 1,
            None => {
                let line = text.line_of(v.sels.primary().head);
                line.saturating_sub(UNSHOWN_REACH)..line + UNSHOWN_REACH
            }
        })
        .collect();
    merge_lines(&mut lines);
    lines
}

struct Style {
    faces: Faces,
    position: Position,
    point_line: Option<u32>,
    tab: u32,
}

/// Diagnostics must be sorted by position.
fn annotations(text: &Text, diags: &[Diagnostic], lines: &[Range<u32>], style: &Style) -> Vec<Decoration> {
    let mut out = Vec::new();
    for shown in lines {
        let start = text.line_range(shown.start).start;
        let first = diags.partition_point(|d| d.range.start < start);
        let mut rest = &diags[first..];
        while let Some(head) = rest.first().filter(|d| text.line_of(d.range.start) < shown.end) {
            let line = text.line_of(head.range.start);
            let on_line = rest.partition_point(|d| text.line_of(d.range.start) == line);
            let (here, after) = rest.split_at(on_line);
            rest = after;
            let at_point = style.point_line == Some(line);
            let shown: Vec<&Diagnostic> = here
                .iter()
                .filter(|d| at_point || d.severity >= Severity::Warning)
                .collect();
            if shown.is_empty() {
                continue;
            }
            let line_end = text.line_range(line).end;
            let position = if at_point { style.position } else { Position::Eol };
            out.push(match position {
                Position::Below => below(text, line_end, &shown, style),
                Position::Eol | Position::Sideline => eol(line_end, &shown, style, position),
            });
        }
    }
    out
}

pub(crate) fn summary_message(d: &Diagnostic) -> String {
    let mut out = String::with_capacity(d.message.len());
    if d.tags.contains(DiagTags::STALE) {
        out.push_str("[stale]");
    }
    for word in d.message.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

pub(crate) fn summary(d: &Diagnostic) -> String {
    let mut out = summary_message(d);
    if let Some(code) = &d.code {
        out.push_str(" [");
        out.push_str(code);
        out.push(']');
    }
    out
}

/// On a tie, keep the first message in display order.
fn most_severe<'a>(shown: &[&'a Diagnostic]) -> Option<&'a Diagnostic> {
    shown
        .iter()
        .copied()
        .reduce(|best, d| if d.severity > best.severity { d } else { best })
}

fn eol(line_end: Pos, shown: &[&Diagnostic], style: &Style, position: Position) -> Decoration {
    let mut text = String::from(PADDING);
    let mut faces = Vec::with_capacity(2);
    let len = |s: &str| u32::try_from(s.len()).unwrap_or(u32::MAX);
    faces.push((0..len(&text), style.faces.padding));
    if let Some(d) = most_severe(shown) {
        let from = len(&text);
        text.push_str(&summary(d));
        if shown.len() > 1 {
            text.push_str(&format!(" (+{})", shown.len() - 1));
        }
        faces.push((from..len(&text), style.faces.level(d.severity).annotate));
    }
    let eol_style = match position {
        Position::Sideline => EolStyle::RightAligned {
            reserved: 1,
            min_room: 10,
        },
        Position::Eol | Position::Below => EolStyle::Trailing { gap: 0 },
    };
    anchored(
        line_end,
        DecorKind::Eol {
            text: StyledText {
                text: Arc::from(text),
                faces: Arc::from(faces),
            },
            style: eol_style,
        },
    )
}

fn below(text: &Text, line_end: Pos, shown: &[&Diagnostic], style: &Style) -> Decoration {
    let rows: Vec<VRow> = shown
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let (_, column) = text.to_line_col(d.range.start, ColumnUnit::Display { tab: style.tab });
            let connector = if i + 1 == shown.len() {
                "└─ "
            } else {
                "├─ "
            };
            let message = summary(d);
            let split = u32::try_from(connector.len()).unwrap_or(u32::MAX);
            let end = split + u32::try_from(message.len()).unwrap_or(u32::MAX);
            VRow {
                indent: u16::try_from(column).unwrap_or(u16::MAX),
                text: StyledText {
                    text: Arc::from(format!("{connector}{message}")),
                    faces: Arc::from([
                        (0..split, style.faces.shadow),
                        (split..end, style.faces.level(d.severity).annotate),
                    ]),
                },
                face: None,
                extend: false,
            }
        })
        .collect();
    anchored(
        line_end,
        DecorKind::VirtualLines {
            placement: Placement::Below,
            rows: Arc::from(rows),
            wrap: false,
            embed: None,
        },
    )
}

fn anchored(at: Pos, kind: DecorKind) -> Decoration {
    Decoration {
        range: at..at,
        kind,
        priority: 100,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: None,
    }
}
