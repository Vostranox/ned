// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::sync::Arc;

use ned_base::{BufferId, Version, ViewId};
use smallvec::SmallVec;

use crate::image::Image;
use crate::metrics::Advance;
use crate::row::DisplayRow;
use crate::style::StyleId;
use crate::term::{TermHandle, TermOverlay, TermState};

/// A rectangle in frame pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct RectPx {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

impl RectPx {
    pub fn right(&self) -> i32 {
        self.x.saturating_add(i32::try_from(self.w).unwrap_or(i32::MAX))
    }

    pub fn bottom(&self) -> i32 {
        self.y.saturating_add(i32::try_from(self.h).unwrap_or(i32::MAX))
    }

    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
}

/// From left to right, margin, fringe, gutter, text, fringe, margin.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ViewGeom {
    /// The whole view, mode line included, divider excluded.
    pub rect: RectPx,
    pub fringe_w: [u16; 2],
    pub margin_w: [u16; 2],
    pub gutter_w: u16,
    /// The cell width in pixels: the advance rounded, for what is not a column (a bar's thickness).
    pub cell_w: u16,
    /// Use snapped column edges for layout. `None` means whole cells of `cell_w`.
    pub advance: Option<Advance>,
    pub cell_h: u16,
    /// Percentage of the frame's font size. Cell dimensions already include this scale.
    pub text_scale: Option<u16>,
    pub scaled_header: bool,
}

impl ViewGeom {
    /// The text area's left edge, relative to the view.
    pub fn text_x(&self) -> u32 {
        u32::from(self.margin_w[0]) + u32::from(self.fringe_w[0]) + u32::from(self.gutter_w)
    }

    pub fn grid(&self) -> Advance {
        self.advance.unwrap_or_else(|| Advance::whole(self.cell_w))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CursorShape {
    Box,
    /// A bar of this many pixels (insert state).
    Bar(u8),
    Hollow,
    /// An underline of this many pixels (terminals).
    Underline(u8),
    Hidden,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CursorDraw {
    pub row: u32,
    /// Left edge in pixels from the text area's origin.
    pub x: u32,
    /// Width in pixels: the element under it (2 cells on wide glyphs).
    pub w: u32,
    pub shape: CursorShape,
    /// The cursor's style (its background is the cursor colour).
    pub style: StyleId,
    pub primary: bool,
}

#[derive(Clone, Debug)]
pub struct TextView {
    pub buffer: BufferId,
    pub version: Version,
    pub rows: Vec<Arc<DisplayRow>>,
    /// Pixel offset of the first row during smooth scrolling, otherwise 0.
    pub top_px: i32,
    pub cursors: SmallVec<[CursorDraw; 1]>,
    /// Draw over the text area after the rows.
    pub images: Vec<Image>,
}

#[derive(Clone)]
pub struct TermView {
    /// Mirror the real grid at its native size, cropping it to this pane.
    pub preview: bool,
    pub term: TermHandle,
    /// The terminal's buffer: input aimed at this view names the program it was meant for.
    pub buffer: BufferId,
    pub cols: u16,
    pub rows: u16,
    pub state: TermState,
    pub overlay: Arc<TermOverlay>,
}

impl PartialEq for TermView {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.term, &other.term)
            && self.buffer == other.buffer
            && self.preview == other.preview
            && self.cols == other.cols
            && self.rows == other.rows
            && self.state == other.state
            && self.overlay == other.overlay
    }
}
impl Eq for TermView {}

impl std::fmt::Debug for TermView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TermView")
            .field("cols", &self.cols)
            .field("rows", &self.rows)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub enum ViewContent {
    Text(TextView),
    Terminal(TermView),
}

#[derive(Clone, Debug)]
pub struct ViewSnap {
    pub id: ViewId,
    pub geom: ViewGeom,
    pub selected: bool,
    pub content: ViewContent,
    pub header: Option<Arc<DisplayRow>>,
    pub mode_line: Option<Arc<DisplayRow>>,
}

impl ViewSnap {
    /// The top-left corner is the origin for images.
    pub fn text_area(&self) -> RectPx {
        let (left, top, right, bottom) = self.text_edges();
        RectPx {
            x: left,
            y: top,
            w: u32::try_from(right - left).unwrap_or(0),
            h: u32::try_from(bottom - top).unwrap_or(0),
        }
    }

    /// The body's left, top, right and bottom edges, inside the margins, header and mode line.
    pub fn text_edges(&self) -> (i32, i32, i32, i32) {
        let geom = &self.geom;
        let rect = geom.rect;
        let top = rect
            .y
            .saturating_add(self.header.as_ref().map_or(0, |h| i32::from(h.height)));
        let bottom = self.mode_line.as_ref().map_or(rect.bottom(), |m| {
            rect.bottom().saturating_sub(i32::from(m.height))
        });
        let left = rect
            .x
            .saturating_add(i32::try_from(geom.text_x()).unwrap_or(i32::MAX));
        let right = rect
            .right()
            .saturating_sub(i32::from(geom.fringe_w[1]) + i32::from(geom.margin_w[1]));
        (left, top, right, bottom)
    }
}
