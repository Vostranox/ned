// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Inline candidates wrap at the echo area's text width. Only the current row
//! shows its directory or documentation.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, FaceId, FrameId, ViewId};
use ned_core::decor::namespace;
use ned_core::view::frame::{ECHO_MAX_PERCENT, echo_rows};
use ned_core::view::window::MIN_ROWS;
use ned_core::{Cx, Editor};
use ned_match::Highlight;
use ned_text::{CursorRel, DecorKind, DecorScope, Decoration, Gravity, Side, StyledText};

use super::Model;
use super::canvas::{Canvas, Room, echo_cols, frame_cells};
use super::render::{self, DIR_GAP, Faces, FileRow, Shown, Styled, row_faces};
use crate::session::Decorated;
use crate::source::Candidate;

pub const MAX_LINES: usize = 1;

const ELLIPSIS: &str = "…";

/// Reserve room for other candidates by limiting the current item's details to a third.
const DIR_SHARE: usize = 3;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Marks {
    open: &'static str,
    separator: &'static str,
    pad: &'static str,
    /// The face of the ellipsis.
    face: Option<FaceId>,
    /// The face of `No match`.
    quiet: Option<FaceId>,
    current: Option<FaceId>,
}

impl Marks {
    pub(crate) fn of(faces: &Faces) -> Marks {
        Marks {
            open: " ",
            separator: " ",
            pad: " ",
            face: faces.dimmed,
            quiet: faces.dimmed,
            current: faces.current,
        }
    }

    /// Cells reserved for marks and the ellipsis.
    pub(crate) fn kept(&self) -> usize {
        self.open.len() + self.separator.len() + self.pad.len() + 1
    }

    pub(crate) fn gap(&self) -> usize {
        self.separator.len() + 2 * self.pad.len()
    }

    pub(crate) fn rim(&self) -> usize {
        2 * self.pad.len()
    }

    pub(crate) fn open(&self, canvas: &mut Canvas) {
        canvas.push(self.open, self.face);
    }

    pub(crate) fn separate(&self, canvas: &mut Canvas) {
        canvas.push(self.separator, self.face);
    }

    pub(crate) fn item(
        &self,
        canvas: &mut Canvas,
        icon: Option<(&str, Option<FaceId>)>,
        text: &str,
        faces: impl IntoIterator<Item = (Range<usize>, FaceId)>,
        current: bool,
    ) {
        let (icon, icon_face) = icon.unwrap_or(("", None));
        let pad = self.pad.len();
        let lead = pad + icon.len();
        let mut styled: Vec<_> = icon_face
            .map(|face| (pad..lead, face))
            .into_iter()
            .chain(
                faces
                    .into_iter()
                    .map(|(range, face)| (range.start + lead..range.end + lead, face)),
            )
            .collect();
        let item = format!("{0}{icon}{text}{0}", self.pad);
        if current && let Some(band) = self.current {
            // The last span paints underneath the others so match colours stay visible.
            styled.push((0..item.len(), band));
        }
        canvas.push_styled(&item, styled);
    }

    pub(crate) fn close(&self, canvas: &mut Canvas, more: bool) {
        if more {
            canvas.push(self.separator, self.face);
            canvas.push(self.pad, None);
            canvas.push(ELLIPSIS, self.face);
        }
    }

    fn message(&self, canvas: &mut Canvas, message: &str, face: Option<FaceId>) {
        canvas.push(self.open, None);
        canvas.push(self.pad, None);
        canvas.push(message, face);
    }

    fn sole(
        &self,
        canvas: &mut Canvas,
        text: &str,
        after: Option<(usize, Option<FaceId>)>,
        name_face: Option<FaceId>,
    ) {
        let name = after.map_or(text.len(), |(at, _)| at - DIR_GAP);
        let named = name_face.map(|face| (0..name, face));
        let dimmed = after.and_then(|(at, face)| Some((at..text.len(), face?)));
        canvas.push(self.open, None);
        self.item(canvas, None, text, named.into_iter().chain(dimmed), true);
    }
}

const NAMESPACE: &str = "complete.inline";

#[derive(Debug)]
pub struct Inline {
    frame: FrameId,
    prompt: ViewId,
    room: Option<Room>,
}

impl Inline {
    pub(crate) fn open(_cx: &mut Cx<'_>, frame: FrameId, prompt: ViewId) -> Inline {
        Inline {
            frame,
            prompt,
            room: None,
        }
    }

    pub(crate) fn resized(&self, cx: &mut Cx<'_>) -> bool {
        Room::changed(self.room, cx, self.frame)
    }

    pub(crate) fn render(&mut self, cx: &mut Cx<'_>, model: &Model<'_>, page: usize) {
        self.room = Some(Room::of(cx, self.frame));
        let cols = usize::try_from(echo_cols(cx, self.frame)).unwrap_or(usize::MAX);
        let most = echo_most(cx, self.frame);
        let metrics = ned_core::view::frame::metrics_of(cx, self.frame);
        let ed = cx.editor();
        let Some(buffer) = ed.views.get(self.prompt).map(|v| v.buffer) else {
            return;
        };
        let faces = Faces::of(ed);
        let decorated = crate::session::decorated_cells(ed, buffer, &metrics);
        let used = last_row_cells(ed, self.prompt, decorated.ghost, cols);
        let lines = crate::session::inline_max_lines(ed).min(most);
        let canvas = fitted(
            model,
            (used, (lines * cols).saturating_sub(used)),
            (cols, most, decorated),
            page,
            &faces,
        );
        let shown = (!canvas.text().is_empty()).then_some(&canvas);
        show(ed, buffer, shown);
    }

    pub(crate) fn close(self, cx: &mut Cx<'_>) {
        show_after(cx.editor(), self.prompt, None);
    }
}

/// The input's last row counts toward `prompt.inline_max_lines`. Omit the tag
/// unless it leaves at least half a row for candidates.
pub(crate) fn room(cx: &mut Cx<'_>, frame: FrameId, prompt: ViewId) -> usize {
    let cols = usize::try_from(echo_cols(cx, frame)).unwrap_or(usize::MAX);
    let most = echo_most(cx, frame);
    let metrics = ned_core::view::frame::metrics_of(cx, frame);
    let ed = cx.editor();
    let Some(buffer) = ed.views.get(prompt).map(|v| v.buffer) else {
        return 0;
    };
    let decorated = crate::session::decorated_cells(ed, buffer, &metrics);
    let used = last_row_cells(ed, prompt, decorated.ghost, cols);
    let lines = crate::session::inline_max_lines(ed).min(most);
    let total = (lines * cols).saturating_sub(used);
    let kept = if total.saturating_sub(decorated.status) >= cols / 2 {
        decorated.status
    } else {
        decorated.least
    };
    total.saturating_sub(kept)
}

pub(crate) fn show_after(ed: &mut Editor, prompt: ViewId, canvas: Option<&Canvas>) {
    if let Some(buffer) = ed.views.get(prompt).map(|v| v.buffer) {
        show(ed, buffer, canvas);
    }
}

/// Cap wrapping at the echo area's height so the ellipsis stays visible.
fn echo_most(cx: &mut Cx<'_>, frame: FrameId) -> usize {
    let rows = frame_cells(cx, frame).1;
    let metrics = ned_core::view::frame::metrics_of(cx, frame);
    let windows_min = cx
        .editor()
        .frames
        .get(frame)
        .map_or(MIN_ROWS + 1, |f| f.windows_min(f.tab(), &metrics));
    usize::try_from(echo_rows(u16::MAX, rows, windows_min, ECHO_MAX_PERCENT)).unwrap_or(usize::MAX)
}

pub fn shown(ed: &Editor) -> Option<Arc<str>> {
    shown_styled(ed).map(|styled| Arc::from(styled.text.trim()))
}

fn shown_styled(ed: &Editor) -> Option<&StyledText> {
    let frame = ed.focused_frame()?;
    let prompt = ed.frames.get(frame)?.echo.prompts.last()?;
    let buffer = ed.prompts.get(*prompt)?.buffer;
    let ns = ed.reg.namespaces.id(NAMESPACE)?;
    let b = ed.buffers.get(buffer)?;
    let end = b.text().len();
    let filter = ned_text::DecorFilter {
        namespaces: Some(vec![ns]),
        ..ned_text::DecorFilter::default()
    };
    b.decor()
        .query(end..end, &filter)
        .find_map(|(_, _, d)| match &d.kind {
            DecorKind::Inline { text, .. } => Some(text),
            _ => None,
        })
}

/// The label is hidden, but the placeholder still takes space after the input.
fn last_row_cells(ed: &Editor, view: ViewId, ghost: usize, cols: usize) -> usize {
    let (Some(b), Some(input)) = (
        ed.views.get(view).and_then(|v| ed.buffers.get(v.buffer)),
        ned_core::prompt::buffer::input_start(ed, view),
    ) else {
        return 0;
    };
    let text = b.text();
    let last = text.line_of(text.len());
    let mut range = text.line_range(last);
    range.start = range.start.max(input);
    let line = text.slice(range).to_cow();
    let cells = unicode_width::UnicodeWidthStr::width(line.as_ref()) + ghost;
    match cols {
        0 => cells,
        cols => cells % cols,
    }
}

/// The tag must fit whole. The count alone may wrap past `prompt.inline_max_lines`,
/// which limits only the candidates.
fn fitted(
    model: &Model<'_>,
    (used, room): (usize, usize),
    (cols, rows, decorated): (usize, usize, Decorated),
    page: usize,
    faces: &Faces,
) -> Canvas {
    let Laid {
        mut canvas,
        more: cut,
        ..
    } = layout(model, room, cols, page, faces);
    let cells = unicode_width::UnicodeWidthStr::width(canvas.text());
    let free = free_after(used + cells, cols);
    if cells == 0 || cols == 0 || free >= decorated.status {
        return canvas;
    }
    // At an exact wrap boundary the last candidate still belongs to the preceding row.
    let row = (used + cells - 1) / cols * cols;
    if !cut && cells + free + 1 + decorated.status <= room {
        // The blanks to the next row's first cell, where the tag and the count go.
        canvas.push(&" ".repeat(free + 1), None);
        return canvas;
    }
    let most = row + cols - used.max(row);
    let fewer_for = |keep: usize, whole: bool| {
        ((cut || model.keep_label) && keep <= most)
            .then(|| {
                fewer(
                    model,
                    (cells, free),
                    (keep, whole),
                    (used, row, cols),
                    (page, faces),
                )
            })
            .flatten()
    };
    // The count and progress can justify shortening the first name. An ordinary tag cannot.
    if let Some(fewer) = fewer_for(decorated.status, !model.keep_label) {
        return fewer;
    }
    if free >= decorated.least {
        return canvas;
    }
    match fewer_for(decorated.least, false) {
        Some(fewer) => fewer,
        None if row / cols + 1 < rows => {
            canvas.push(&" ".repeat(free + 1), None);
            canvas
        }
        None => canvas,
    }
}

/// Leave `keep` cells free without moving the last candidate to an earlier row.
fn fewer(
    model: &Model<'_>,
    (cells, free): (usize, usize),
    (keep, whole_only): (usize, bool),
    (used, row, cols): (usize, usize, usize),
    (page, faces): (usize, &Faces),
) -> Option<Canvas> {
    let (mut cells, mut free) = (cells, free);
    let mut shown = None;
    while free < keep {
        let room = cells.saturating_sub(keep - free);
        let Laid {
            canvas: fewer, whole, ..
        } = layout(model, room, cols, page, faces);
        let width = unicode_width::UnicodeWidthStr::width(fewer.text());
        if (whole_only && !whole) || width == 0 || width >= cells || used + width <= row {
            return None;
        }
        (cells, free) = (width, free_after(used + width, cols));
        shown = Some(fewer);
    }
    shown
}

fn free_after(end: usize, cols: usize) -> usize {
    match cols {
        0 => usize::MAX,
        cols => (cols - end % cols) % cols,
    }
}

fn detail_room(room: usize, name: &str, share: bool) -> usize {
    let left = room.saturating_sub(render::cells(name) + DIR_GAP);
    if share { left.min(room / DIR_SHARE) } else { left }
}

fn show(ed: &mut Editor, buffer: BufferId, canvas: Option<&Canvas>) {
    let ns = namespace(ed, NAMESPACE);
    ed.flush(buffer);
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let end = b.text().len();
    let after = canvas.map(|canvas| Decoration {
        range: end..end,
        kind: DecorKind::Inline {
            text: styled(canvas),
            side: Side::After,
            cursor: CursorRel::BeforeText,
        },
        priority: 0,
        scope: DecorScope::Buffer,
        // The input typed at the end goes before the candidates.
        gravity: (Gravity::Right, Gravity::Right),
        evaporate: false,
        data: None,
    });
    b.derived().decor.replace(ns, None, after.into_iter().collect());
}

fn styled(canvas: &Canvas) -> StyledText {
    let at = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    StyledText {
        text: Arc::from(canvas.text()),
        faces: canvas
            .faces()
            .iter()
            .map(|(range, face)| (at(range.start)..at(range.end), *face))
            .collect(),
    }
}

pub(crate) struct Laid {
    pub(crate) canvas: Canvas,
    pub(crate) more: bool,
    /// Whether the first name survived clipping. Messages and sole selections count as whole.
    pub(crate) whole: bool,
}

pub(crate) fn layout(model: &Model<'_>, room: usize, width: usize, page: usize, faces: &Faces) -> Laid {
    match laid(model, room, width, page, faces, true) {
        (_, true) => laid(model, room, width, page, faces, false).0,
        (laid, false) => laid,
    }
}

/// Retry without the share limit if several matches exist but only the current one fits.
fn laid<'a>(
    model: &Model<'a>,
    room: usize,
    width: usize,
    page: usize,
    faces: &Faces,
    share: bool,
) -> (Laid, bool) {
    let mut canvas = Canvas::new();
    let rows = &model.rows;
    let marks = Marks::of(faces);
    if rows.is_empty() {
        match rows.note() {
            // An empty note suppresses `No match` before reveal or while the count shows the search state.
            Some("") => {}
            Some(note) => marks.message(&mut canvas, note, rows.note_face(faces)),
            None => marks.message(&mut canvas, "No match", marks.quiet),
        }
        return (
            Laid {
                canvas,
                more: false,
                whole: true,
            },
            false,
        );
    }
    let file = |candidate: &'a Candidate| {
        FileRow::of(
            candidate,
            &candidate.text,
            matches!(
                model.category,
                crate::source::Category::File | crate::source::Category::Directory
            ),
        )
    };
    if rows.len() == 1 && model.selected == Some(0) {
        if let Some(candidate) = rows.get(0) {
            // A sole match can use the full row, with one third for its details.
            let room = width.saturating_sub(2);
            let name_face = if candidate.dimmed {
                faces.dimmed
            } else {
                faces.success
            };
            match file(candidate) {
                Some(file) => {
                    let (item, _, dir, _) = file_item(&file, room, (true, true), &[], faces);
                    marks.sole(&mut canvas, &item, dir.map(|at| (at, faces.path)), name_face);
                }
                None => {
                    let shown = Shown::of(&candidate.text, room, true);
                    let (item, _, doc) =
                        doc_item(candidate, (shown.text, Styled::new()), room, (true, true), faces);
                    marks.sole(&mut canvas, &item, doc.map(|at| (at, faces.doc)), name_face);
                }
            }
        }
        return (
            Laid {
                canvas,
                more: false,
                whole: true,
            },
            false,
        );
    }
    marks.open(&mut canvas);
    let first = model.selected.unwrap_or(0);
    // Reserve a cell for the ellipsis.
    let mut used = marks.kept() + 1;
    let mut spans: Vec<Highlight> = Vec::new();
    let mut shown_any = false;
    let (mut cut, mut whole, mut alone) = (false, true, false);
    for k in first..rows.len().min(first + page) {
        let Some(candidate) = rows.get(k) else {
            break;
        };
        let icon = candidate
            .icon
            .filter(|_| model.icons)
            .map(|icon| format!("{} ", icon.glyph));
        let lead = icon.as_deref().map_or(0, render::cells);
        let current = Some(k) == model.selected;
        let fits = room.saturating_sub(used + marks.rim() + lead);
        let (item, styled, name_cut) = match file(candidate) {
            Some(file) => {
                file.highlights(rows, &mut spans);
                let (item, styled, _, cut) = file_item(&file, fits, (current, share), &spans, faces);
                (item, styled, cut)
            }
            None => {
                rows.highlights(&candidate.text, &mut spans);
                let shown = Shown::of(&candidate.text, fits, true);
                let cut = shown.cut();
                let styled = row_faces(&shown, (candidate, &candidate.text), &spans, faces);
                let (item, styled, _) =
                    doc_item(candidate, (shown.text, styled), fits, (current, share), faces);
                (item, styled, cut)
            }
        };
        let cells = lead + render::cells(&item);
        if shown_any && used + marks.gap() + cells > room {
            cut = true;
            break;
        }
        if shown_any {
            marks.separate(&mut canvas);
        }
        used += if shown_any { marks.gap() } else { marks.rim() } + cells;
        let styled = if rows.is_dimmed() {
            faces
                .dimmed
                .map(|face| (0..item.len(), face))
                .into_iter()
                .collect()
        } else {
            styled
        };
        let icon = icon
            .as_deref()
            .map(|icon| (icon, candidate.icon_face.or(faces.icon)));
        marks.item(&mut canvas, icon, &item, styled, current);
        if !shown_any {
            whole = !name_cut;
            alone = share && current;
        } else {
            alone = false;
        }
        shown_any = true;
    }
    let more = cut || rows.len() > first + page;
    marks.close(&mut canvas, more);
    (Laid { canvas, more, whole }, alone)
}

/// Returns text, faces, the directory's byte offset and whether the name was cut.
fn file_item(
    file: &FileRow<'_>,
    room: usize,
    (current, share): (bool, bool),
    spans: &[Highlight],
    faces: &Faces,
) -> (String, Styled, Option<usize>, bool) {
    let (name, mut styled) = file.name(room, spans, faces);
    let cut = name.cut();
    let mut item = name.text;
    if !current {
        return (item, styled, None, cut);
    }
    let left = detail_room(room, &item, share);
    let Some((dir, matched)) = file.dir(left, spans, faces) else {
        return (item, styled, None, cut);
    };
    item.push_str(&" ".repeat(DIR_GAP));
    let at = item.len();
    item.push_str(&dir.text);
    styled.extend(
        matched
            .into_iter()
            .map(|(r, face)| (r.start + at..r.end + at, face)),
    );
    // The last span lies under the others: the matches over the directory's dim face.
    styled.extend(faces.path.map(|face| (at..item.len(), face)));
    (item, styled, Some(at), cut)
}

/// Returns text, faces and the documentation's byte offset.
fn doc_item(
    candidate: &Candidate,
    (mut item, mut styled): (String, Styled),
    room: usize,
    (current, share): (bool, bool),
    faces: &Faces,
) -> (String, Styled, Option<usize>) {
    let left = detail_room(room, &item, share);
    let doc = current
        .then(|| render::doc_text(candidate))
        .flatten()
        .and_then(|doc| render::whole_words(&doc, left));
    let Some(doc) = doc else {
        return (item, styled, None);
    };
    item.push_str(&" ".repeat(DIR_GAP));
    let at = item.len();
    item.push_str(&doc);
    styled.extend(faces.doc.map(|face| (at..item.len(), face)));
    (item, styled, Some(at))
}

pub(crate) fn install(
    _reg: &mut ned_core::registry::Registrar<'_>,
) -> Result<(), ned_core::registry::RegisterError> {
    Ok(())
}
