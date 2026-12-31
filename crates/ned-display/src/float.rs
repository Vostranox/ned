// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Floats: layers drawn over the windows in z order. They never take keyboard focus.

use std::sync::Arc;

use ned_base::{BufferId, Version, ViewId};

use crate::image::Image;
use crate::row::DisplayRow;
use crate::style::StyleId;
use crate::view::RectPx;

pub const Z_POPUP: u16 = 10;
pub const Z_DOCS: u16 = 11;
pub const Z_PICKER: u16 = 20;
pub const Z_TOASTS: u16 = 30;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FloatSnap {
    pub z: u16,
    /// Its rectangle in frame pixels, border included.
    pub rect: RectPx,
    /// Border style and width in pixels.
    pub border: Option<(StyleId, u8)>,
    pub rows: Vec<Arc<DisplayRow>>,
    /// Scrollbar thumb as (first row, rows).
    pub scrollbar: Option<(u16, u16)>,
    pub view: Option<ViewId>,
    /// The text revision that supplied the row hit targets.
    pub source: Option<(BufferId, Version)>,
    /// Use the background or, if absent, the foreground. [`StyleId::DEFAULT`] uses
    /// the border's foreground or, without a border, the default foreground.
    pub bar: StyleId,
    /// Corner radius in physical pixels.
    pub radius: u16,
    pub shadow: Option<FloatShadow>,
    pub padding_px: u16,
    /// The background covers the padding too.
    pub fill: StyleId,
    /// Divider offset in pixels from the left or top of the content box.
    /// Rows stop at the divider. The pane background extends to the border.
    pub pane: Option<(PaneSide, u32)>,
    /// A live screen cropped to the pane, with its cell dimensions in pixels.
    pub terminal: Option<(crate::TermView, (u16, u16))>,
    /// Drawn over the rows in the content box.
    pub images: Vec<Image>,
}

impl FloatSnap {
    pub fn rows_box(&self) -> RectPx {
        let mut rows = self.content_box();
        match self.pane {
            Some((PaneSide::Right, x)) => rows.w = rows.w.min(x),
            Some((PaneSide::Below, y)) => rows.h = rows.h.min(y),
            None => {}
        }
        rows
    }

    pub fn content_box(&self) -> RectPx {
        let inset = u32::from(self.border.map_or(0, |(_, width)| width)) + u32::from(self.padding_px);
        let shift = i32::try_from(inset).unwrap_or(i32::MAX);
        RectPx {
            x: self.rect.x.saturating_add(shift),
            y: self.rect.y.saturating_add(shift),
            w: self.rect.w.saturating_sub(2 * inset),
            h: self.rect.h.saturating_sub(2 * inset),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PaneSide {
    Right,
    Below,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FloatShadow {
    /// Its colour: the style's background, or its foreground when it has none (`popup-shadow`).
    pub style: StyleId,
    pub blur_px: u16,
    pub offset_px: (i16, i16),
}
