// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The prompt list takes no space until its first row. It then grows for the
//! session and shrinks only when the available space does.

use ned_base::{FrameId, ViewId};
use ned_core::view::float::{FloatAnchor, Z_POPUP};
use ned_core::{Cx, Editor};

use super::Model;
use super::canvas::{Canvas, Room, Surface, echo_cols, frame_cells};
use super::render::{Align, Faces, rows_into};
use super::style::LIST_RULE_FACE;

pub const MAX_ROWS: usize = 25;

#[derive(Debug)]
pub struct List {
    surface: Option<Surface>,
    frame: FrameId,
    prompt: ViewId,
    name: &'static str,
    grown: usize,
    room: Option<Room>,
}

impl List {
    pub(crate) fn open(frame: FrameId, prompt: ViewId) -> List {
        List::named(frame, prompt, "completions")
    }

    pub(crate) fn named(frame: FrameId, prompt: ViewId, name: &'static str) -> List {
        List {
            surface: None,
            frame,
            prompt,
            name,
            grown: 0,
            room: None,
        }
    }

    pub(crate) fn resized(&self, cx: &mut Cx<'_>) -> bool {
        Room::changed(self.room, cx, self.frame)
    }

    pub(crate) fn height(&self, cx: &mut Cx<'_>) -> usize {
        let ed = cx.editor();
        let (most, percent) = (crate::session::max_rows(ed), crate::session::list_max_height(ed));
        let list = rows_for(
            usize::try_from(frame_cells(cx, self.frame).1).unwrap_or(usize::MAX),
            most,
            percent,
        );
        let Some(buffer) = cx.editor().views.get(self.prompt).map(|v| v.buffer) else {
            return list;
        };
        let room = ned_core::prompt::echo::rows_below(cx, self.frame, buffer, percent);
        list.min(usize::try_from(room).unwrap_or(usize::MAX)).max(1)
    }

    pub(crate) fn fit(&self, cx: &mut Cx<'_>) -> Fit {
        let ed = cx.editor();
        // A question stands above the input, where a list would cover it.
        let position = if ed.frames.get(self.frame).is_some_and(|f| f.echo.asks) {
            ListPosition::Below
        } else {
            crate::session::list_position(ed)
        };
        let (width, float_cols) = widths(cx, self.frame, position);
        Fit {
            position,
            width,
            float_cols,
            height: self.height(cx),
            percent: crate::session::list_max_height(cx.editor()),
            room: Room::of(cx, self.frame),
        }
    }

    pub(crate) fn render(&mut self, cx: &mut Cx<'_>, model: &Model<'_>) {
        let fit = self.fit(cx);
        let faces = Faces::of(cx.editor());
        let canvas = list(model, (fit.width, fit.height), &faces);
        self.show(cx, canvas, fit);
    }

    pub(crate) fn show(&mut self, cx: &mut Cx<'_>, canvas: Canvas, fit: Fit) {
        let Fit {
            position,
            width,
            float_cols,
            height,
            percent,
            room,
        } = fit;
        self.room = Some(room);
        self.grown = self.grown.max(canvas.line_count()).min(height);
        if self.grown == 0 {
            return;
        }
        // Keep this reversal in sync with `act::Step::mirrored` so motion follows the rows.
        let bottom_up = crate::session::lists_bottom_up(cx.editor());
        // Above the prompt line the rows end next to it: a list that grew has its blank rows first.
        let blank = match position {
            ListPosition::Below => 0,
            ListPosition::Above | ListPosition::Over => self.grown.saturating_sub(canvas.line_count()),
        };
        let canvas = if blank > 0 || bottom_up {
            canvas.arranged(blank, bottom_up)
        } else {
            canvas
        };
        let canvas = hairlined(cx.editor(), canvas, width);
        let grown = u16::try_from(self.grown).unwrap_or(u16::MAX);
        let size = (float_cols, grown);
        let ed = cx.editor();
        if let Some(f) = ed.frames.get_mut(self.frame) {
            (f.echo.below, f.echo.above) = match position {
                ListPosition::Below => (grown, 0),
                ListPosition::Above => (0, grown),
                ListPosition::Over => (0, 0),
            };
            f.echo.list_percent = (position != ListPosition::Over).then_some(percent);
        }
        if self.surface.is_none() {
            self.surface = self.open_surface(ed, size);
        }
        if let Some(surface) = &mut self.surface {
            surface.resize(ed, size);
            surface.paint(cx, canvas);
        }
    }

    /// Float placement flips above the prompt when no rows fit below it.
    fn open_surface(&self, ed: &mut Editor, size: (u16, u16)) -> Option<Surface> {
        let surface = Surface::open(
            ed,
            self.frame,
            self.name,
            (FloatAnchor::Cursor, Z_POPUP, size),
            None,
            Faces::of(ed).current,
        )?;
        super::canvas::set_float(ed, surface.view, |f| f.origin = Some(self.prompt));
        Some(surface)
    }

    pub(crate) fn view(&self) -> Option<ViewId> {
        self.surface.as_ref().map(|surface| surface.view)
    }

    pub(crate) fn close(self, ed: &mut Editor) {
        if let Some(f) = ed.frames.get_mut(self.frame) {
            f.echo.below = 0;
            f.echo.above = 0;
            f.echo.list_percent = None;
        }
        if let Some(surface) = self.surface {
            surface.close(ed);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Fit {
    pub(crate) position: ListPosition,
    pub(crate) width: usize,
    pub(crate) float_cols: u16,
    pub(crate) height: usize,
    /// Maximum share of frame height for the list and prompt together.
    pub(crate) percent: u8,
    pub(crate) room: Room,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ListPosition {
    Below,
    Above,
    /// Cover the windows' last rows without resizing them.
    Over,
}

impl ListPosition {
    pub(crate) fn named(name: &str) -> ListPosition {
        match name {
            "above" => ListPosition::Above,
            "over" => ListPosition::Over,
            _ => ListPosition::Below,
        }
    }
}

/// Rows end under the prompt count. Over windows, extend the float to the
/// frame edges so window text cannot show through.
pub(crate) fn widths(cx: &mut Cx<'_>, frame: FrameId, position: ListPosition) -> (usize, u16) {
    let cols = frame_cells(cx, frame).0;
    let rows = echo_cols(cx, frame).saturating_sub(1);
    let float = match position {
        ListPosition::Below | ListPosition::Above => rows,
        ListPosition::Over => cols,
    };
    (
        usize::try_from(rows).unwrap_or(usize::MAX),
        u16::try_from(float).unwrap_or(u16::MAX),
    )
}

/// The height budget includes one row for the prompt itself.
pub(crate) fn rows_for(frame_rows: usize, most: usize, percent: u8) -> usize {
    (frame_rows * usize::from(percent) / 100)
        .saturating_sub(1)
        .clamp(3.min(most), most.max(1))
}

pub(crate) fn list(model: &Model<'_>, (width, height): (usize, usize), faces: &Faces) -> Canvas {
    let mut canvas = Canvas::new();
    let faces = Faces {
        group_separator: None,
        ..faces.clone()
    };
    rows_into(&mut canvas, model, (width, height), &faces, Align::Info);
    canvas
}

pub(crate) fn hairlined(ed: &Editor, canvas: Canvas, width: usize) -> Canvas {
    let rule = ed.reg.faces.id(LIST_RULE_FACE);
    let shows = !canvas.text().trim().is_empty();
    match rule.filter(|_| shows) {
        Some(face) => canvas.ruled(width, face),
        None => canvas,
    }
}

pub(crate) fn install(
    _reg: &mut ned_core::registry::Registrar<'_>,
) -> Result<(), ned_core::registry::RegisterError> {
    Ok(())
}
