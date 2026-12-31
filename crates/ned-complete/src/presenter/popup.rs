// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The in-buffer completion popup shrinks only when the frame requires it.
//! The in-buffer menu shares its scrollbar calculation and sizing defaults.

use ned_base::{FrameId, ViewId};
use ned_core::view::float::{self, FloatAnchor, Z_POPUP};
use ned_core::{Cx, Editor};
use ned_match::{Highlight, Pattern};

use super::canvas::{Canvas, Surface, frame_cells, set_float};
use super::render::{Faces, Shown, match_faces};
use crate::source::Candidate;

pub const COUNT: usize = 10;

pub const MIN_WIDTH: usize = 15;

pub const MAX_WIDTH: usize = 100;

#[derive(Clone, Copy)]
pub struct PopupRows<'a> {
    pub rows: &'a [Candidate],
    /// The index of `rows[0]` among all the candidates.
    pub first: usize,
    pub total: usize,
    /// Index in the full list.
    pub selected: Option<usize>,
    pub pattern: Option<&'a Pattern>,
}

#[derive(Debug)]
pub struct Popup {
    surface: Option<Surface>,
    frame: FrameId,
    count: usize,
    width: usize,
    thumb: Option<(u16, u16)>,
}

impl Popup {
    pub fn open(cx: &mut Cx<'_>, frame: FrameId, origin: ViewId, count: usize) -> Popup {
        let ed = cx.editor();
        let current = ed.reg.faces.id("completion-popup-current");
        let border = ed.reg.faces.id("completion-popup-border");
        let surface = Surface::open(
            ed,
            frame,
            "completion-popup",
            (
                FloatAnchor::Cursor,
                Z_POPUP,
                (u16::try_from(MIN_WIDTH).unwrap_or(15), 1),
            ),
            border,
            current,
        );
        if let Some(surface) = &surface {
            set_float(ed, surface.view, |f| f.origin = Some(origin));
        }
        Popup {
            surface,
            frame,
            count: count.max(1),
            width: MIN_WIDTH,
            thumb: None,
        }
    }

    /// Include the leading space in each row when aligning text with the completed prefix.
    pub fn align(&mut self, cx: &mut Cx<'_>, cols: u16) {
        if let Some(surface) = &self.surface {
            let shift = i16::try_from(cols).map_or(i16::MIN, |cols| -cols.saturating_add(1));
            set_float(cx.editor(), surface.view, |f| f.shift = shift);
        }
    }

    pub fn show(&mut self, cx: &mut Cx<'_>, rows: PopupRows<'_>) {
        let frame_cols = usize::try_from(frame_cells(cx, self.frame).0).unwrap_or(usize::MAX);
        let max = MAX_WIDTH.min(frame_cols.saturating_sub(4)).max(1);
        let faces = Faces::of(cx.editor());
        let annotation = cx.editor().reg.faces.id("completion-popup-annotation");
        let wanted = rows
            .rows
            .iter()
            .take(self.count)
            .map(row_width)
            .max()
            .unwrap_or(0);
        self.width = self.width.max(wanted).min(max).max(MIN_WIDTH.min(max));
        let canvas = layout(&rows, self.count, self.width, &faces, annotation);
        self.thumb = thumb(rows.first, rows.total, self.count);
        let size = (
            u16::try_from(self.width).unwrap_or(u16::MAX),
            u16::try_from(canvas.line_count().max(1)).unwrap_or(1),
        );
        if let Some(surface) = &mut self.surface {
            surface.resize(cx.editor(), size);
            float::set_scrollbar(cx.editor(), surface.view, self.thumb);
            surface.paint(cx, canvas);
        }
    }

    /// The scrollbar thumb, as (first row, rows), when there are more candidates than rows.
    pub fn thumb(&self) -> Option<(u16, u16)> {
        self.thumb
    }

    pub fn view(&self) -> Option<ViewId> {
        self.surface.as_ref().map(|s| s.view)
    }

    pub fn close(self, cx: &mut Cx<'_>) {
        if let Some(surface) = self.surface {
            surface.close(cx.editor());
        }
    }

    pub fn is_open(&self, ed: &Editor) -> bool {
        self.surface
            .as_ref()
            .is_some_and(|s| ed.views.contains_key(s.view))
    }
}

fn row_width(c: &Candidate) -> usize {
    let text = unicode_width::UnicodeWidthStr::width(&*c.text);
    let annotation = c
        .annotation
        .as_deref()
        .map_or(0, |a| 2 + unicode_width::UnicodeWidthStr::width(a.trim()));
    1 + text + annotation + 1
}

fn layout(
    rows: &PopupRows<'_>,
    count: usize,
    width: usize,
    faces: &Faces,
    annotation: Option<ned_base::FaceId>,
) -> Canvas {
    let mut canvas = Canvas::new();
    let mut spans: Vec<Highlight> = Vec::new();
    let shown = rows.rows.iter().take(count).enumerate();
    let count = rows.rows.len().min(count);
    for (i, candidate) in shown {
        if Some(rows.first + i) == rows.selected {
            canvas.mark_current();
        }
        canvas.push(" ", None);
        let text = Shown::of(&candidate.text, width.saturating_sub(2), false);
        spans.clear();
        if let Some(pattern) = rows.pattern {
            pattern.highlight(&candidate.text, &mut spans);
        }
        canvas.push_styled(&text.text, match_faces(&text, &spans, faces));
        if let Some(note) = candidate.annotation.as_deref() {
            let used = canvas.line_width();
            let room = width.saturating_sub(used + 3);
            let note = Shown::of(note.trim(), room, true);
            let note_width = unicode_width::UnicodeWidthStr::width(note.text.as_str());
            if note_width > 0 {
                let gap = width.saturating_sub(used + note_width + 1).max(2);
                canvas.push(&" ".repeat(gap), None);
                canvas.push(&note.text, annotation);
            }
        }
        let pad = width.saturating_sub(canvas.line_width());
        canvas.push(&" ".repeat(pad), None);
        if i + 1 < count {
            canvas.newline();
        }
    }
    canvas
}

/// Shorten the thumb near either end to leave a gap while more rows are reachable.
pub fn thumb(first: usize, total: usize, count: usize) -> Option<(u16, u16)> {
    if total <= count {
        return None;
    }
    let count = i64::try_from(count).unwrap_or(i64::MAX);
    let total = i64::try_from(total).unwrap_or(i64::MAX);
    let scroll = i64::try_from(first).unwrap_or(i64::MAX);
    // Round the visible fraction of the track up to a whole row.
    let bar = (count * count + total - 1) / total;
    let mut lo = (count - bar - 1).min(count * scroll / total);
    if scroll != 0 {
        lo = lo.max(1);
    }
    if (scroll + count).min(total) != total {
        lo = lo.min(count - bar - 2);
    }
    let start = lo.max(0);
    let end = (lo + bar).min(count);
    Some((
        u16::try_from(start).unwrap_or(0),
        u16::try_from(end - start).unwrap_or(1).max(1),
    ))
}

pub(crate) fn install(
    _reg: &mut ned_core::registry::Registrar<'_>,
) -> Result<(), ned_core::registry::RegisterError> {
    Ok(())
}
