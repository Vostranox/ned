// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A reading interval belongs to one uninterrupted display of one answer target.

use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

use ned_base::{Pos, SessionId, ViewId};
use ned_core::Editor;
use ned_core::prompt::choice;
use ned_display::snapshot::Presentation;
use ned_display::{DisplayRow, FloatSnap, FrameSnap, HitTarget, RectPx, RowKind, ViewContent, ViewSnap};
use rustc_hash::FxHashMap;

use crate::{hub, list_buffer, notify};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Part {
    Option(usize),
    Task,
    Banner,
}

#[derive(PartialEq, Eq, Hash)]
struct Target {
    id: SessionId,
    question: (u64, u64),
    /// A visit to an already visible question starts a new interval.
    changed: Option<Instant>,
    view: ViewId,
    part: Part,
}

struct Shown {
    presentation: Presentation,
    scroll: u64,
}

#[derive(Default)]
struct Visible(FxHashMap<Target, Shown>);

/// None means the command must reveal the option. A pending presentation, like
/// a recent one, leaves point alone and waits for a fresh answer.
pub(super) fn ready(ed: &Editor, id: SessionId, view: ViewId, part: Part, now: Instant) -> Option<bool> {
    let target = Target {
        id,
        question: super::identity(ed, id)?,
        changed: hub::acp_ref(ed, id)?.question_changed,
        view,
        part,
    };
    let seen = ed.ext.get::<Visible>()?.0.get(&target)?;
    let frame = seen.presentation.frame;
    let v = ed.views.get(view)?;
    if ed.focused_frame() != Some(frame)
        || !ed.frames.get(frame)?.focused
        || v.layout.scroll_generation() != seen.scroll
        || v.visible?.version != ed.buffers.get(v.buffer)?.version()
    {
        return None;
    }
    Some(
        seen.presentation
            .first_shown()
            .is_some_and(|at| now.saturating_duration_since(at) >= choice::REST),
    )
}

pub(crate) fn observe(ed: &mut Editor, frame: Option<&FrameSnap>) -> Vec<Presentation> {
    let mut previous = ed.ext.remove::<Visible>().unwrap_or_default();
    let Some(frame) = frame else { return Vec::new() };
    let mut visible = Visible::default();
    let mut pending = Vec::new();
    for view in &frame.views {
        let ViewContent::Text(text) = &view.content else {
            continue;
        };
        let b = text.buffer;
        let thread = hub::session_in(ed, b);
        let Some(id) = thread.or_else(|| list_buffer::target_at(ed, view.id, b).map(|row| row.session))
        else {
            continue;
        };
        let Some(link) = hub::acp_ref(ed, id) else {
            continue;
        };
        let Some(q) = super::open(ed, id) else { continue };
        let Some(buf) = ed.buffers.get(b) else { continue };
        let Some(v) = ed.views.get(view.id) else { continue };
        if v.buffer != b || buf.version() != text.version {
            continue;
        }
        let mut record = |part| {
            let target = Target {
                id,
                question: (link.conn, q.number),
                changed: link.question_changed,
                view: view.id,
                part,
            };
            let presentation = previous
                .0
                .remove(&target)
                .map(|seen| seen.presentation)
                .filter(|p| p.frame == frame.id)
                .unwrap_or_else(|| Presentation::new(frame.id));
            if presentation.first_shown().is_none() {
                pending.push(presentation.clone());
            }
            visible.0.insert(
                target,
                Shown {
                    presentation,
                    scroll: v.layout.scroll_generation(),
                },
            );
        };
        if thread.is_some() {
            if banner_visible(ed, frame, id, view.id) {
                record(Part::Banner);
            }
            // Only a visible first row can start a complete option. A long
            // preview or an agent offering many choices needn't be walked.
            let Some(block) = q.block.as_ref().and_then(|block| block.range(ed, b)) else {
                continue;
            };
            let end = buf.text().line_of(block.end);
            for shown in &text.rows {
                let RowKind::Text { line, sub: 0 } = shown.kind else {
                    continue;
                };
                if line < end
                    && let Some(index) = q.labels.len().checked_sub((end - line) as usize)
                    && let Some(row) = q.option_row(ed, b, index)
                    && row_visible(ed, frame, view, row)
                {
                    record(Part::Option(index));
                }
            }
        } else if let Some(task) = list_buffer::task_range(ed, view.id, id, &q.summary())
            && row_visible(ed, frame, view, task)
        {
            record(Part::Task);
        }
    }
    if !visible.0.is_empty() {
        ed.ext.insert(visible);
    }
    pending
}

fn banner_visible(ed: &Editor, frame: &FrameSnap, id: SessionId, window: ViewId) -> bool {
    let Some((view, end)) = notify::banner_task(ed, id, window) else {
        return false;
    };
    let Some(index) = frame.floats.iter().position(|f| f.view == Some(view)) else {
        return false;
    };
    let banner = &frame.floats[index];
    unobscured(
        &banner.rows,
        banner.rows_box(),
        0,
        0..end,
        &frame.floats[index + 1..],
    )
}

fn row_visible(ed: &Editor, frame: &FrameSnap, view: &ViewSnap, range: Range<Pos>) -> bool {
    let ViewContent::Text(text) = &view.content else {
        return false;
    };
    let Some(v) = ed.views.get(view.id) else {
        return false;
    };
    v.shown
        .iter()
        .any(|r| r.start <= range.start && range.end <= r.end)
        && unobscured(&text.rows, view.text_area(), text.top_px, range, &frame.floats)
}

/// The layout's byte ranges include partially visible rows and text under floats.
/// Use the hit map for the actual pixels, including every continuation of a wrapped label.
fn unobscured(
    rows: &[Arc<DisplayRow>],
    area: RectPx,
    offset: i32,
    range: Range<Pos>,
    above: &[Arc<FloatSnap>],
) -> bool {
    let mut y = area.y.saturating_add(offset);
    let mut covered = 0;
    for row in rows {
        let bottom = y.saturating_add(i32::from(row.height));
        for stop in row.map.stops.iter() {
            let HitTarget::Pos(pos) = stop.target else {
                continue;
            };
            let start = range.start.max(pos);
            let end = range.end.min(pos + usize::from(stop.bytes));
            if start >= end {
                continue;
            }
            let left = area.x.saturating_add_unsigned(stop.x);
            let right = left.saturating_add_unsigned(stop.w);
            if y < area.y
                || bottom > area.bottom()
                || right > area.right()
                || above.iter().any(|f| {
                    let r = f.rect;
                    r.y < bottom && r.bottom() > y && r.x < right && r.right() > left
                })
            {
                return false;
            }
            covered += end - start;
        }
        y = bottom;
    }
    covered != 0 && covered == range.len()
}
