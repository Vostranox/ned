// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::ops::Range;

use ned_base::{BufferId, ItemKey, Pos, ViewId};
use ned_core::command::args::Args;
use ned_core::mode::activate;
use ned_core::option::store::opt;
use ned_core::value::{Handle, Value};
use ned_core::{CmdError, CmdResult, Cx, Editor, Invocation};
use ned_text::{Selection, Text};

use super::{ALWAYS, NEVER, SIDE_BY_SIDE, SIDE_BY_SIDE_MIN_WIDTH, SIDE_BY_SIDE_MODE};
use crate::sections;
use crate::split::{self, Split};

fn u32_from(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// A buffer's explicit layout choice. Once the option selects the same layout, it takes over again.
#[derive(Clone, Copy, Debug)]
struct Chosen {
    side_by_side: bool,
}

struct KeptPoints(Vec<KeptSelection>);

struct KeptSelection {
    view: ViewId,
    head: Option<KeptPoint>,
    mark: Option<KeptPoint>,
}

/// Save the hunk body line and side because one split row can represent two unified lines.
#[derive(Clone, Copy, Debug)]
struct KeptPoint {
    key: ItemKey,
    body: u32,
    new: bool,
    column: usize,
}

fn shows_diffs(ed: &Editor, b: BufferId) -> bool {
    sections::ui_buffer(ed, b)
        .and_then(|git| git.view().side_by_side())
        .is_some()
}

pub(super) fn in_place(ed: &Editor, b: BufferId) -> bool {
    split::shows_rows_in(ed, b)
}

/// The automatic layout uses the current window tree, even before redisplay has drawn the resized panes.
fn by_option(cx: &mut Cx<'_>, b: BufferId) -> Option<bool> {
    let metrics = cx.services().metrics.load_full();
    let ed = cx.editor();
    let width = |view: &ViewId| {
        ned_core::view::ops::body_grid(ed, *view, &metrics).map_or(0, |(cols, _)| {
            cols.saturating_sub(ed.views.get(*view).map_or(0, |v| v.layout.gutter_cols()))
        })
    };
    let view = split::deciding_view(ed, b, width)?;
    Some(match &*opt(ed, SIDE_BY_SIDE, b, view) {
        ALWAYS => true,
        NEVER => false,
        _ => width(&view) >= opt(ed, SIDE_BY_SIDE_MIN_WIDTH, b, view),
    })
}

/// Returns whether the layout change needs a new render.
pub(crate) fn settle_layout(cx: &mut Cx<'_>, b: BufferId) -> bool {
    let ed = cx.editor();
    if !shows_diffs(ed, b) {
        return false;
    }
    let chosen = ed
        .buffers
        .get(b)
        .and_then(|buffer| buffer.ext.get::<Chosen>().copied());
    let auto = by_option(cx, b);
    let on = match (chosen, auto) {
        (Some(chosen), Some(auto)) if auto == chosen.side_by_side => {
            if let Some(buffer) = cx.editor().buffers.get_mut(b) {
                buffer.ext.remove::<Chosen>();
            }
            auto
        }
        (Some(chosen), _) => chosen.side_by_side,
        (None, Some(auto)) => auto,
        (None, None) => return false,
    };
    sections::set_diff_layout(cx.editor(), b, on)
}

fn relayout(cx: &mut Cx<'_>, b: BufferId) {
    if settle_layout(cx, b) {
        sections::request_render(cx.editor(), b);
    }
}

pub(super) fn relayout_all(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let diffs: Vec<BufferId> = ed
        .buffers
        .iter()
        .map(|(b, _)| b)
        .filter(|&b| shows_diffs(ed, b))
        .collect();
    for b in diffs {
        relayout(cx, b);
    }
    Ok(Value::Nil)
}

fn kept_points(ed: &Editor, b: BufferId) -> Vec<KeptSelection> {
    ed.views
        .iter()
        .filter(|(_, v)| v.buffer == b)
        .filter_map(|(view, v)| {
            let sel = v.sels.primary();
            let head = kept_point(ed, b, sel.head);
            let mark = sel.mark.and_then(|at| kept_point(ed, b, at));
            (head.is_some() || mark.is_some()).then_some(KeptSelection { view, head, mark })
        })
        .collect()
}

fn kept_point(ed: &Editor, b: BufferId, head: Pos) -> Option<KeptPoint> {
    let (key, section) = ned_core::section::section_at(ed, b, head)?;
    if &*section.ty != "hunk" {
        return None;
    }
    let buffer = ed.buffers.get(b)?;
    let text = buffer.text();
    let heading = text.line_of(buffer.items.range(key)?.start);
    let line = text.line_of(head);
    let index = line.checked_sub(heading + 1)?;
    if let Some(rows) = split::hunk_rows_at(ed, b, key) {
        let (old, new) = *rows.get(index as usize)?;
        let (row, range) = Split::of_line(text, line)?;
        let on_new = split::side_of(&row, range.start, head);
        let (body, new) = match (on_new, old, new) {
            (true, _, Some(n)) | (false, None, Some(n)) => (n, true),
            (_, Some(o), _) => (o, false),
            (_, None, None) => return None,
        };
        let side = row.side(new, range.start, range.end);
        return Some(KeptPoint {
            key,
            body,
            new,
            column: head.saturating_sub(side.start),
        });
    }
    let start = text.line_range(line).start;
    let removed = text.slice(start..(start + 1).min(text.len())).to_cow() == "-";
    Some(KeptPoint {
        key,
        body: index,
        new: !removed,
        column: head.saturating_sub(start + 1),
    })
}

fn kept_pos(ed: &Editor, b: BufferId, p: &KeptPoint) -> Option<Pos> {
    let buffer = ed.buffers.get(b)?;
    let text = buffer.text();
    let heading = text.line_of(buffer.items.range(p.key)?.start);
    if let Some(rows) = split::hunk_rows_at(ed, b, p.key) {
        let on_side = |(old, new): &(Option<u32>, Option<u32>)| {
            if p.new {
                *new == Some(p.body)
            } else {
                *old == Some(p.body)
            }
        };
        let row = rows.iter().position(on_side)?;
        let (split, range) = Split::of_line(text, heading + 1 + u32_from(row))?;
        let side = split.side(p.new, range.start, range.end);
        return Some((side.start + p.column).min(side.end));
    }
    let line = text.line_range(heading + 1 + p.body);
    Some((line.start + 1 + p.column).min(line.end))
}

/// Keeps the cursor from the text the patch will replace, including any motion during the build.
pub(crate) fn before_render(ed: &mut Editor, b: BufferId, on: bool) {
    ed.flush(b);
    let points = (in_place(ed, b) != on).then(|| KeptPoints(kept_points(ed, b)));
    if let Some(buffer) = ed.buffers.get_mut(b) {
        // A streamed patch can temporarily contain both layouts. The shaper recognizes each row by its text.
        if on {
            buffer.ext.insert(split::GIT_SHAPE);
        }
        buffer.ext.remove::<KeptPoints>();
        if let Some(points) = points {
            buffer.ext.insert(points);
        }
    }
}

pub(crate) fn rendered(cx: &mut Cx<'_>, b: BufferId, on: bool) {
    let changed = in_place(cx.editor(), b) != on;
    split::set_shows_rows(cx.editor(), b, on);
    if changed && let Some(mode) = ned_core::mode::named(cx.editor(), SIDE_BY_SIDE_MODE) {
        let _ = activate::set_minor(cx, b, mode, on, Default::default());
    }
    let ed = cx.editor();
    ed.flush(b);
    let Some(KeptPoints(points)) = ed
        .buffers
        .get_mut(b)
        .and_then(|buffer| buffer.ext.remove::<KeptPoints>())
    else {
        return;
    };
    for kept in points {
        // The section renderer already mapped endpoints outside the hunk bodies.
        let resolve = |point: KeptPoint| kept_pos(ed, b, &point);
        let head = kept.head.and_then(resolve);
        let mark = kept.mark.and_then(resolve);
        if let Some(view) = ed.views.get_mut(kept.view).filter(|v| v.buffer == b) {
            let mut sel = *view.sels.primary();
            sel.head = head.unwrap_or(sel.head);
            sel.mark = mark.or(sel.mark);
            view.sels.set(view.sels.primary_index(), sel);
        }
    }
}

pub(super) fn toggle(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let b = inv.buffer;
    let ed = cx.editor();
    let current = sections::ui_buffer(ed, b)
        .and_then(|git| git.view().side_by_side())
        .ok_or_else(|| CmdError::user("No diff to show side by side here"))?;
    let on = !current;
    let auto = by_option(cx, b);
    let chosen = (auto != Some(on)).then_some(Chosen { side_by_side: on });
    let ed = cx.editor();
    if let Some(buffer) = ed.buffers.get_mut(b) {
        match chosen {
            Some(chosen) => buffer.ext.insert(chosen),
            None => buffer.ext.remove::<Chosen>(),
        };
    }
    relayout(cx, b);
    cx.editor().message(if on { "Side by side" } else { "Unified" });
    Ok(())
}

pub(super) fn on_git_event(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::Buffer(b))) = args.first() {
        relayout(cx, *b);
    }
    Ok(Value::Nil)
}

pub(super) fn on_windows_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    relayout_all(cx, args)
}

pub(super) fn point(ed: &Editor, inv: &Invocation) -> Result<Pos, CmdError> {
    Ok(ed
        .views
        .get(inv.view)
        .ok_or_else(|| CmdError::user("No window"))?
        .sels
        .primary()
        .head)
}

/// For a filler, use the nearest line on the requested side within this hunk.
pub(super) fn other_side(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let head = point(ed, inv)?;
    let buffer = ed
        .buffers
        .get(inv.buffer)
        .ok_or_else(|| CmdError::user("No buffer"))?;
    let text = buffer.text();
    if !ned_core::section::section_at(ed, inv.buffer, head)
        .is_some_and(|(key, _)| split::hunk_split(buffer, key))
        || Split::of_line(text, text.line_of(head)).is_none()
    {
        let one_column = !split::shows_rows_in(ed, inv.buffer);
        return Err(CmdError::user(if one_column {
            "One column: there is no other side to go to"
        } else {
            "Point is on no row of a side-by-side diff"
        }));
    }
    let to =
        split::other_side(text, head).ok_or_else(|| CmdError::user("The other side has no line here"))?;
    set_point(cx, inv, to)
}

pub(super) fn set_point(cx: &mut Cx<'_>, inv: &Invocation, at: Pos) -> CmdResult {
    let view = cx
        .editor()
        .views
        .get_mut(inv.view)
        .ok_or_else(|| CmdError::user("No window"))?;
    let primary = view.sels.primary_index();
    view.sels.set(primary, Selection::at(at));
    Ok(())
}

pub(crate) fn line_span(text: &Text, lines: Range<u32>) -> Range<Pos> {
    let start = text.line_range(lines.start).start;
    start..text.line_range(lines.end).start.max(start)
}
