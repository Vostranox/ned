// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The square picker repeats the prompt line. A floating card hosts the real
//! prompt over blank rows. Focus stays in the prompt in either layout.

use ned_base::{BufferId, FrameId, ViewId};
use ned_core::buffer::{BufferFlags, BufferKind, BufferSpec};
use ned_core::prompt::echo::{self, PromptHost};
use ned_core::view::float::{self, FloatAnchor, PaneSide, Z_PICKER};
use ned_core::{Cx, Editor};

use super::Model;
use super::canvas::{Canvas, Room, Surface, frame_cells, set_float};
use super::chips;
use super::render::{Align, DOC_FACE, Faces, PATH_FACE, PICKER_PROMPT_FACE, PathProse, Shown, rows_into};
use super::style::{self, POPUP_BORDER_FACE, PreviewAt};

/// The picker's share of the frame: columns, rows.
pub const SIZE: (f64, f64) = (0.9, 0.8);

pub const LIST_RATIO: f64 = 0.45;

/// List and preview widths in logical pixels. The preview fits 90 eight-pixel columns.
pub const CARD_PX: (u32, u32) = (608, 720);

pub const CARD_ROWS_SHARE: f64 = 0.6;

/// Longer inputs scroll with the cursor unless a question needs more rows.
const PROMPT_ROWS: u32 = 3;

/// Reserve candidate rows even when a question expands the prompt.
const QUESTION_PAGE: u32 = 3;

/// Leave room for the mode line, echo area and card frame with shadow.
const BELOW_KEEP: u32 = 3;

const BELOW_MIN: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub cols: u32,
    pub rows: u32,
    pub list: u32,
    /// Preview columns exclude the divider.
    pub preview: u32,
}

/// Redisplay fits the minimum dimensions to small frames.
pub fn geometry(cols: u32, rows: u32) -> Geometry {
    let picker_cols = ((f64::from(cols) * SIZE.0).floor() as u32).max(40);
    let picker_rows = ((f64::from(rows) * SIZE.1).floor() as u32).max(6);
    let list = ((f64::from(picker_cols) * LIST_RATIO).round() as u32).max(20);
    Geometry {
        cols: picker_cols,
        rows: picker_rows,
        list,
        preview: picker_cols.saturating_sub(list + 1).max(1),
    }
}

pub fn card_geometry(frame: (u32, u32), widths: (u32, u32), preview: bool, rows: u32) -> Geometry {
    scaled_geometry(frame, widths, preview, rows, 1.0)
}

fn scaled_geometry(frame: (u32, u32), widths: (u32, u32), preview: bool, rows: u32, scale: f64) -> Geometry {
    let most = float::card_cols(frame.0);
    let share = (CARD_ROWS_SHARE * scale).min(0.9);
    let rows = rows
        .min((f64::from(frame.1) * share).floor() as u32)
        .max(3)
        .min(frame.1.max(1));
    if !preview {
        let list = widths.0.clamp(40.min(most), most);
        return Geometry {
            cols: list,
            rows,
            list,
            preview: 0,
        };
    }
    // Each pane and the divider need at least one column.
    let most = most.max(3);
    let widths = (widths.0.max(1), widths.1.max(1));
    let (list, preview) = if widths.0 + 1 + widths.1 <= most {
        widths
    } else {
        let share = ((f64::from(most) * LIST_RATIO).round() as u32).max(20.min(most - 2));
        let list = widths.0.min(most.saturating_sub(widths.1 + 1)).max(share);
        (list, most.saturating_sub(list + 1))
    };
    Geometry {
        cols: list + 1 + preview,
        rows,
        list,
        preview,
    }
}

/// Reserve at least the top margin below the card. Otherwise `FloatAnchor::Top`
/// centres the taller card and shifts the prompt when the preview opens.
fn below_room(frame_rows: u32, card_rows: u32) -> u32 {
    let top = float::top_row(frame_rows, card_rows, 0);
    frame_rows.saturating_sub(top + top.max(BELOW_KEEP) + 1)
}

fn below_card_rows(frame_rows: u32, wanted: u32) -> u32 {
    wanted
        .min(below_room(frame_rows, wanted) / 2)
        .max(3)
        .min(frame_rows.saturating_sub(2))
        .max(1)
}

fn rows_with_below(below: bool, frame_rows: u32, most: u32, head: u32, max_rows: u32) -> u32 {
    if below {
        below_card_rows(frame_rows, head.saturating_add(max_rows).min(most))
    } else {
        most
    }
}

fn below_rows(frame_rows: u32, card_rows: u32) -> u32 {
    below_room(frame_rows, card_rows)
        .saturating_sub(card_rows)
        .max(BELOW_MIN)
        .min(frame_rows.saturating_sub(card_rows + 1))
        .max(1)
}

/// The list float spans the whole card. The preview float sits inside its pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Split {
    card: (u32, u32),
    /// The divider runs along the next column's left edge or through the next row's middle.
    pane: (PaneSide, u32),
    preview: (u32, u32),
}

fn split(g: Geometry, below: bool, frame_rows: u32) -> Split {
    if below {
        let preview = below_rows(frame_rows, g.rows);
        Split {
            card: (g.cols, g.rows + 1 + preview),
            pane: (PaneSide::Below, g.rows),
            preview: (g.cols, preview),
        }
    } else {
        Split {
            card: (g.cols, g.rows),
            pane: (PaneSide::Right, g.list),
            preview: (g.preview, g.rows),
        }
    }
}

/// Use the full page with a preview so both panes stay in place.
fn page_rows(rows: u32, head: u32, previews: bool, max_rows: u32) -> u32 {
    let left = rows.saturating_sub(head);
    if previews { left } else { left.min(max_rows) }.max(1)
}

#[derive(Debug)]
struct Card {
    prompt: (ViewId, BufferId),
    /// Whether its preview shows right of the list.
    previews: bool,
    below: bool,
    /// Keep the previous height while search results are still arriving.
    lines: u32,
}

/// Scrolling and painting use the same measurements for one render.
pub(crate) struct CardLayout {
    frame_rows: u32,
    most: Geometry,
    prompt: u32,
    page: usize,
    chips: Option<chips::ChipRows>,
}

#[derive(Debug)]
pub struct Picker {
    list: Option<Surface>,
    preview: Option<ViewId>,
    blank: BufferId,
    frame: FrameId,
    scale: f64,
    /// The card's state; `None` in the square picker.
    card: Option<Card>,
    room: Option<Room>,
}

impl Picker {
    pub(crate) fn open(
        cx: &mut Cx<'_>,
        frame: FrameId,
        prompt: ViewId,
        previews: Option<PreviewAt>,
        card: bool,
    ) -> Picker {
        let ed = cx.editor();
        let mut spec = BufferSpec::new("picker-preview", BufferKind::Special)
            .internal(crate::preview::PREVIEW_KIND)
            .with_flags(BufferFlags::READ_ONLY | BufferFlags::NO_LINE_NUMBERS);
        spec.history = ned_text::undo::HistoryPolicy::None;
        let blank = ed.create_buffer(spec);
        let card = card.then(|| Card {
            prompt: (
                prompt,
                ed.views.get(prompt).map_or_else(BufferId::default, |v| v.buffer),
            ),
            previews: previews == Some(PreviewAt::Right),
            below: previews == Some(PreviewAt::Below),
            lines: 0,
        });
        let scale = ed
            .views
            .get(prompt)
            .and_then(|v| ed.buffers.get(v.buffer)?.ext.get::<crate::session::FloatScale>())
            .map_or_else(|| crate::session::float_scale(ed), |s| s.0);
        let mut picker = Picker {
            scale,
            list: None,
            preview: None,
            blank,
            frame,
            card,
            room: None,
        };
        let (cols, rows) = frame_cells(cx, frame);
        let g = match &picker.card {
            Some(card) => {
                let mut g = scaled_geometry(
                    (cols, rows),
                    card_widths(cx, frame, scale),
                    card.previews,
                    rows,
                    scale,
                );
                g.rows = rows_with_below(card.below, rows, g.rows, 0, u32::MAX);
                g
            }
            None => geometry(cols, rows),
        };
        picker.open_floats(cx.editor(), g, rows);
        picker
    }

    fn open_floats(&mut self, ed: &mut Editor, g: Geometry, frame_rows: u32) {
        let faces = Faces::of(ed);
        let shows = self
            .card
            .as_ref()
            .map(|card| (card.previews || card.below, card.below));
        let split = split(g, shows.is_some_and(|(_, below)| below), frame_rows);
        let size = match shows {
            Some((true, _)) => (cell(split.card.0), cell(split.card.1)),
            _ => (cell(g.cols), cell(g.rows)),
        };
        let (anchor, border) = match self.card {
            Some(_) => (FloatAnchor::Top, ed.reg.faces.id(POPUP_BORDER_FACE)),
            None => (FloatAnchor::Frame, faces.border),
        };
        let place = (anchor, Z_PICKER, size);
        self.list = Surface::open(ed, self.frame, "picker", place, border, faces.current);
        let Some(list) = &mut self.list else {
            return;
        };
        if self.card.is_some() {
            list.round_current();
            let look = float::card_look(ed);
            float::set_card(ed, list.view, look);
            list.set_base(style::popup_fill(ed));
        }
        let list_view = list.view;
        let (anchor, preview, border) = match shows {
            Some((false, _)) => return,
            Some((true, below)) => {
                let pane = (split.pane.0, cell(split.pane.1));
                float::set_pane(ed, list_view, Some(pane));
                let anchor = if below {
                    FloatAnchor::Below
                } else {
                    FloatAnchor::View
                };
                (anchor, split.preview, None)
            }
            // The square picker's preview has its own border, the divider on its left.
            None => (FloatAnchor::View, (g.preview, g.rows), faces.border),
        };
        let Some(view) = float::open_sized(
            ed,
            self.frame,
            self.blank,
            anchor,
            Z_PICKER + 1,
            (cell(preview.0), cell(preview.1)),
        ) else {
            return;
        };
        set_float(ed, view, |f| {
            f.origin = Some(list_view);
            f.border = border;
        });
        self.preview = Some(view);
    }

    pub(super) fn measure(&self, cx: &mut Cx<'_>, narrowed: Option<&str>) -> (usize, Option<CardLayout>) {
        if let Some(card) = &self.card {
            let chips = chips::of_prompt(cx.editor(), card.prompt.0, narrowed);
            let layout = self.rows_geometry(cx, card, chips);
            return (layout.page, Some(layout));
        }
        let (cols, rows) = frame_cells(cx, self.frame);
        (geometry(cols, rows).rows.saturating_sub(1).max(1) as usize, None)
    }

    pub(crate) fn preview_view(&self) -> Option<ViewId> {
        self.preview
    }

    pub(crate) fn preview_place(&self) -> PreviewAt {
        match (&self.preview, &self.card) {
            (None, _) => PreviewAt::Off,
            (Some(_), Some(card)) if card.below => PreviewAt::Below,
            (Some(_), _) => PreviewAt::Right,
        }
    }

    pub(crate) fn list_view(&self) -> Option<ViewId> {
        self.list.as_ref().map(|list| list.view)
    }

    pub(crate) fn blank(&self) -> BufferId {
        self.blank
    }

    /// The card hosts the prompt's own count. Only the square picker draws a copy.
    pub(crate) fn counts(&self) -> bool {
        self.card.is_none()
    }

    pub(crate) fn prompt_fill(&self, ed: &Editor) -> Option<ned_base::FaceId> {
        self.card.as_ref().and_then(|_| style::popup_fill(ed))
    }

    pub(crate) fn resized(&self, cx: &mut Cx<'_>) -> bool {
        Room::changed(self.room, cx, self.frame)
    }

    pub(crate) fn room(&self) -> Option<Room> {
        self.room
    }

    pub(super) fn render(&mut self, cx: &mut Cx<'_>, model: &Model<'_>, layout: Option<CardLayout>) {
        self.room = Some(Room::of(cx, self.frame));
        if let Some(layout) = layout {
            self.render_card(cx, model, layout);
            return;
        }
        let (cols, rows) = frame_cells(cx, self.frame);
        let g = geometry(cols, rows);
        let faces = Faces::of(cx.editor()).with_drawn_rule(cx.editor());
        let prompt_face = cx.editor().reg.faces.id(PICKER_PROMPT_FACE);
        let ed = cx.editor();
        if let Some(view) = self.preview {
            float::resize(ed, view, (cell(g.preview), cell(g.rows)));
        }
        let Some(list) = &mut self.list else {
            return;
        };
        list.resize(ed, (cell(g.cols), cell(g.rows)));
        let width = usize::try_from(g.list).unwrap_or(usize::MAX);
        let height = usize::try_from(g.rows).unwrap_or(usize::MAX).saturating_sub(1);
        let mut canvas = prompt_line(model, width, &faces, prompt_face);
        canvas.newline();
        rows_into(&mut canvas, model, (width, height), &faces, Align::Column);
        list.paint(cx, canvas);
    }

    fn render_card(&mut self, cx: &mut Cx<'_>, model: &Model<'_>, layout: CardLayout) {
        let Some(card) = &self.card else {
            return;
        };
        let least = if model.settled { 0 } else { card.lines };
        let prose_path = PathProse::of(cx, self.frame, PATH_FACE);
        let prose_doc = PathProse::of(cx, self.frame, DOC_FACE);
        let ed = cx.editor();
        let faces = Faces {
            group_separator: None,
            prose_path,
            prose_doc,
            ..Faces::of(ed)
        };
        let (mut canvas, rows_width) = card_head(ed, layout.most.list, layout.prompt, card.previews);
        let size = (rows_width, layout.page);
        let list = self.list.as_ref().map(|l| l.view);
        match (&layout.chips, list) {
            (Some(chips), Some(list)) => {
                let views = (list, card.prompt.0);
                let rule = rule(ed, layout.most.list);
                chips.write(&mut canvas, model, size, &faces, (views, &rule));
            }
            _ => rows_into(&mut canvas, model, size, &faces, Align::Right),
        }
        self.place_card(cx, canvas, layout, least);
    }

    pub(crate) fn rows_room(&mut self, cx: &mut Cx<'_>) -> Option<(usize, usize)> {
        let card = self.card.as_ref()?;
        let layout = self.rows_geometry(cx, card, None);
        let (_, width) = card_head(cx.editor(), layout.most.list, layout.prompt, card.previews);
        Some((width, layout.page))
    }

    pub(crate) fn render_rows(&mut self, cx: &mut Cx<'_>, rows: &Canvas) {
        self.room = Some(Room::of(cx, self.frame));
        let Some(card) = &self.card else {
            return;
        };
        let layout = self.rows_geometry(cx, card, None);
        let (mut canvas, _) = card_head(cx.editor(), layout.most.list, layout.prompt, card.previews);
        canvas.append(rows);
        self.place_card(cx, canvas, layout, 0);
    }

    fn rows_geometry(&self, cx: &mut Cx<'_>, card: &Card, chips: Option<chips::Chips>) -> CardLayout {
        let (cols, rows) = frame_cells(cx, self.frame);
        let widths = card_widths(cx, self.frame, self.scale);
        let max_rows = (crate::session::max_rows(cx.editor()) as f64 * self.scale).round() as u32;
        let mut most = scaled_geometry((cols, rows), widths, card.previews, rows, self.scale);
        let tall = rows.saturating_sub(BELOW_KEEP);
        let asks = cx.editor().frames.get(self.frame).is_some_and(|f| f.echo.asks);
        let prompt_most = if asks {
            tall.saturating_sub(1 + QUESTION_PAGE).max(PROMPT_ROWS)
        } else {
            PROMPT_ROWS
        };
        let prompt = echo::line_rows(cx.editor(), card.prompt.1, most.list, prompt_most);
        let width = most.list as usize - usize::from(card.previews);
        let chips = chips.map(|chips| chips.layout(width));
        let head = prompt + 1 + chips.as_ref().map_or(0, |c| c.height() as u32);
        if asks {
            most.rows = most.rows.max((head + QUESTION_PAGE).min(tall));
        }
        most.rows = rows_with_below(card.below, rows, most.rows, head, max_rows);
        let page = page_rows(most.rows, head, card.previews || card.below, max_rows);
        CardLayout {
            frame_rows: rows,
            most,
            prompt,
            page: page as usize,
            chips,
        }
    }

    fn place_card(&mut self, cx: &mut Cx<'_>, canvas: Canvas, layout: CardLayout, least: u32) {
        let CardLayout {
            frame_rows,
            most,
            prompt,
            ..
        } = layout;
        let Some(card) = &mut self.card else {
            return;
        };
        let shown = u32::try_from(canvas.line_count()).unwrap_or(u32::MAX).max(least);
        let g = if card.previews || card.below {
            most
        } else {
            Geometry {
                rows: shown.max(prompt + 2).min(most.rows),
                ..most
            }
        };
        card.lines = g.rows;
        let ed = cx.editor();
        let split = split(g, card.below, frame_rows);
        if let Some(view) = self.preview {
            float::resize(ed, view, (cell(split.preview.0), cell(split.preview.1)));
        }
        let Some(list) = &mut self.list else {
            return;
        };
        if card.previews || card.below {
            list.resize(ed, (cell(split.card.0), cell(split.card.1)));
            float::set_pane(ed, list.view, Some((split.pane.0, cell(split.pane.1))));
        } else {
            list.resize(ed, (cell(g.cols), cell(g.rows)));
        }
        let host = PromptHost {
            prompt: card.prompt.0,
            float: list.view,
            size: (cell(g.list), cell(prompt)),
        };
        echo::set_host(ed, self.frame, Some(host));
        list.paint(cx, canvas);
    }

    pub(crate) fn render_text(&mut self, cx: &mut Cx<'_>) {
        self.room = Some(Room::of(cx, self.frame));
        let (width, most) = text_room(cx, self.frame, self.scale);
        let Some(card) = &self.card else {
            return;
        };
        let ed = cx.editor();
        let prompt = echo::line_rows(ed, card.prompt.1, width, most);
        let size = (cell(width), cell(prompt));
        let Some(list) = &mut self.list else {
            return;
        };
        list.resize(ed, size);
        let host = PromptHost {
            prompt: card.prompt.0,
            float: list.view,
            size,
        };
        echo::set_host(ed, self.frame, Some(host));
        let mut canvas = Canvas::new();
        for _ in 1..prompt {
            canvas.newline();
        }
        list.paint(cx, canvas);
    }

    /// The preview may still show `blank`, and the list may still host the live prompt.
    pub(crate) fn close(self, cx: &mut Cx<'_>) {
        let ed = cx.editor();
        if let Some(view) = self.preview {
            float::close(ed, view);
        }
        if let Some(list) = self.list {
            echo::release_host(ed, self.frame, list.view);
            list.close(ed);
        }
        ed.kill_buffer(self.blank);
    }
}

pub(crate) fn text_room(cx: &mut Cx<'_>, frame: FrameId, scale: f64) -> (u32, u32) {
    let cells = frame_cells(cx, frame);
    let widths = card_widths(cx, frame, scale);
    (card_geometry(cells, widths, false, 1).list, PROMPT_ROWS)
}

fn card_widths(cx: &mut Cx<'_>, frame: FrameId, scale: f64) -> (u32, u32) {
    let (cols, _) = frame_cells(cx, frame);
    let (list, preview) = style::width_cells(cx, frame, CARD_PX);
    let cells = |px: u32, cells: usize, min_cols: u32| {
        // Keep names readable at large fonts and use a proportional width on wide displays.
        let base = (cells as f64)
            .max(f64::from(min_cols))
            .max(f64::from(cols) * f64::from(px) / 1920.0);
        (base * scale).round() as u32
    };
    (cells(CARD_PX.0, list, 64), cells(CARD_PX.1, preview, 80))
}

/// The rule meets the right divider, but rows leave a blank column before it.
fn card_head(ed: &Editor, list: u32, prompt: u32, previews: bool) -> (Canvas, usize) {
    let width = usize::try_from(list).unwrap_or(usize::MAX);
    let mut canvas = Canvas::new();
    for _ in 0..prompt {
        canvas.newline();
    }
    canvas.append(&rule(ed, list));
    (canvas, width - usize::from(previews))
}

fn rule(ed: &Editor, list: u32) -> Canvas {
    let border = ed.reg.faces.id(POPUP_BORDER_FACE);
    let mut canvas = Canvas::new();
    canvas.push(&"─".repeat(usize::try_from(list).unwrap_or(usize::MAX)), border);
    canvas.newline();
    canvas
}

fn cell(n: u32) -> u16 {
    u16::try_from(n).unwrap_or(u16::MAX)
}

fn prompt_line(model: &Model<'_>, width: usize, faces: &Faces, input: Option<ned_base::FaceId>) -> Canvas {
    let mut canvas = Canvas::new();
    canvas.push(model.count, model.count_face);
    let room = width.saturating_sub(canvas.line_width());
    match model.narrowed {
        Some(narrowed) => canvas.push(
            &Shown::of(&format!("{narrowed}: "), room, true).text,
            faces.narrow,
        ),
        None => canvas.push(&Shown::of(model.label, room, true).text, faces.prompt),
    }
    let room = width.saturating_sub(canvas.line_width());
    let shown = Shown::of(model.input, room, false);
    let start = canvas.text().len();
    canvas.push(&shown.text, input);
    if let (Some(range), Some(face)) = (model.shadow.as_ref().and_then(|r| shown.range(r)), faces.dimmed) {
        canvas.overlay(start + range.start..start + range.end, face);
    }
    canvas
}

pub(crate) fn install(
    _reg: &mut ned_core::registry::Registrar<'_>,
) -> Result<(), ned_core::registry::RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_preview_below_keeps_the_card_within_a_small_frame() {
        for frame in 1..=40 {
            let card = below_card_rows(frame, 27);
            let preview = below_rows(frame, card);
            assert!(card >= 1 && preview >= 1, "{frame} rows");
            if frame >= 3 {
                assert!(
                    card + 1 + preview <= frame,
                    "{frame} rows: {card} + 1 + {preview}"
                );
            }
        }
        assert_eq!((below_card_rows(6, 27), below_rows(6, 3)), (3, 2), "a tiny frame");
        assert_eq!(
            (below_card_rows(4, 27), below_rows(4, 2)),
            (2, 1),
            "too short for both: the list and a row of the preview"
        );
        let g = Geometry {
            rows: below_card_rows(4, 27),
            ..card_geometry((60, 4), (76, 90), false, 4)
        };
        assert_eq!(split(g, true, 4).card, (54, 4), "the whole card within the frame");
    }
}
