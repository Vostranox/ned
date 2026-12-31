// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::sync::Arc;

use ned_base::{FrameId, ViewId};
use smallvec::SmallVec;

use crate::float::FloatSnap;
use crate::row::DisplayRow;
use crate::style::{Rgba, StyleId};
use crate::view::{RectPx, ViewSnap};

/// An inline prompt replaces messages and can grow to 25 % of the frame.
/// The echo area never shrinks while the prompt is open.
#[derive(Clone, Debug, Default)]
pub struct EchoSnap {
    pub rect: RectPx,
    pub rows: Vec<Arc<DisplayRow>>,
    pub prompt: Option<Arc<ViewSnap>>,
    /// The host float's z. Draw the prompt above that layer and hit it first.
    /// The echo area then shows messages. `None` keeps the prompt in the echo area.
    pub over: Option<u16>,
}

impl EchoSnap {
    pub fn own_prompt(&self) -> Option<&Arc<ViewSnap>> {
        self.prompt.as_ref().filter(|_| self.over.is_none())
    }

    pub fn hosted_prompt(&self) -> Option<(&Arc<ViewSnap>, u16)> {
        Some((self.prompt.as_ref()?, self.over?))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ImePurpose {
    #[default]
    Normal,
    Terminal,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ImeRequest {
    /// Allowed only in states that insert text (insert, prompt input, terminal char).
    pub allowed: bool,
    pub purpose: ImePurpose,
    /// The cursor or preedit rectangle (`set_ime_cursor_area`).
    pub area: Option<RectPx>,
    /// Style for terminal composition drawn by the UI at the program's cursor.
    pub style: StyleId,
    /// Overrides `style` on the segment being converted.
    pub segment: StyleId,
}

/// The full-width mode line belongs to the selected window, including for hit testing.
#[derive(Clone, Debug, PartialEq)]
pub struct FrameModeLine {
    pub view: ViewId,
    pub rect: RectPx,
    pub row: Arc<DisplayRow>,
    pub hairline: RectPx,
    pub hairline_style: StyleId,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Backdrop {
    #[default]
    None,
    Blur,
    /// System glass where available, otherwise blur.
    Glass,
}

impl Backdrop {
    pub const NAMES: [&'static str; 3] = ["none", "blur", "glass"];

    pub fn from_name(name: &str) -> Self {
        match name {
            "blur" => Self::Blur,
            "glass" => Self::Glass,
            _ => Self::None,
        }
    }
}

pub const DEFAULT_BLUR: f64 = 30.0;

/// A nonnegative radius in logical pixels. Keep the float bits so window specs compare and hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BlurRadius(u32);

impl BlurRadius {
    pub fn new(pixels: f64) -> Self {
        Self((pixels.max(0.0) as f32).to_bits())
    }

    pub fn pixels(self) -> f32 {
        f32::from_bits(self.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct WindowSpec {
    /// Which attachment of the frame this window must acknowledge.
    pub attachment: u64,
    /// Opacity in percent (100 is opaque).
    pub opacity: u8,
    pub backdrop: Backdrop,
    pub blur: BlurRadius,
    pub decorations: bool,
    pub maximized: bool,
    /// The Wayland app id and X11 class (`frame.class`), read when the window is made.
    pub class: Arc<str>,
    /// Unmaximized size in logical pixels, used only until the first frame shows.
    pub size: Option<(u32, u32)>,
    /// Horizontal and vertical padding per side in logical pixels.
    pub padding: (u16, u16),
    /// Center whole cells in the space left after padding.
    pub balance: bool,
    /// `None` follows the shared font size.
    pub font_size: Option<PointSize>,
    /// Create the surface but hold drawing and input until the core finishes setup.
    pub pending_content: bool,
    pub quick: Option<QuickSpec>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum QuickEdge {
    #[default]
    Top,
    Bottom,
    Left,
    Right,
}

impl QuickEdge {
    pub const ALL: [QuickEdge; 4] = [
        QuickEdge::Top,
        QuickEdge::Bottom,
        QuickEdge::Left,
        QuickEdge::Right,
    ];

    pub fn name(self) -> &'static str {
        match self {
            QuickEdge::Top => "top",
            QuickEdge::Bottom => "bottom",
            QuickEdge::Left => "left",
            QuickEdge::Right => "right",
        }
    }

    pub fn from_name(name: &str) -> Option<QuickEdge> {
        QuickEdge::ALL.into_iter().find(|edge| edge.name() == name)
    }
}

/// Slides in on the screen under the pointer, over full-screen applications on every Space.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct QuickSpec {
    pub shown: bool,
    pub edge: QuickEdge,
    /// Its height (top, bottom) or width (left, right) in percent of the screen (`quick_terminal.size`).
    pub size: u8,
    pub autohide: bool,
}

impl Default for WindowSpec {
    fn default() -> Self {
        Self {
            attachment: 0,
            opacity: 100,
            backdrop: Backdrop::None,
            blur: BlurRadius::new(DEFAULT_BLUR),
            decorations: true,
            maximized: false,
            class: Arc::from("ned"),
            size: None,
            padding: (0, 0),
            balance: false,
            font_size: None,
            pending_content: false,
            quick: None,
        }
    }
}

impl WindowSpec {
    pub fn padding_px(&self, scale: f64) -> (u32, u32) {
        let px = |logical: u16| (f64::from(logical) * scale).round() as u32;
        (px(self.padding.0), px(self.padding.1))
    }

    /// The space around the cells in physical pixels, as (left, right, top, bottom). `size_px`
    /// excludes the configured padding and `echo` is the echo rectangle between its fringes.
    pub fn cell_padding(&self, scale: f64, size_px: (u32, u32), echo: RectPx) -> (u32, u32, u32, u32) {
        let (x, y) = self.padding_px(scale);
        // Both fringes belong to the grid. Only the space past its last whole cell is spare.
        let width = echo.w.saturating_add((echo.x.max(0) as u32).saturating_mul(2));
        let spare_x = size_px.0.saturating_sub(width);
        let spare_y = size_px.1.saturating_sub(echo.bottom().max(0) as u32);
        let (before_x, before_y) = if self.balance {
            (spare_x / 2, spare_y / 2)
        } else {
            (0, 0)
        };
        (
            x + before_x,
            x + (spare_x - before_x),
            y + before_y,
            y + (spare_y - before_y),
        )
    }
}

/// A font size in points, to a hundredth of a point, so that a [`WindowSpec`] compares and hashes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PointSize(u32);

impl PointSize {
    pub fn new(points: f64) -> PointSize {
        PointSize((points.max(0.0) * 100.0).round() as u32)
    }

    pub fn points(self) -> f32 {
        self.0 as f32 / 100.0
    }
}

#[derive(Clone, Debug)]
pub struct FrameSnap {
    pub id: FrameId,
    /// Physical pixels excluding the window padding.
    pub size_px: (u32, u32),
    pub clear: Rgba,
    pub title: Arc<str>,
    pub views: Vec<Arc<ViewSnap>>,
    /// Window dividers in cell-origin coordinates, including their ends in the frame padding.
    pub dividers: SmallVec<[RectPx; 4]>,
    /// Drawn under dividers. Absent if the frame is too small.
    pub mode_line: Option<FrameModeLine>,
    pub echo: Arc<EchoSnap>,
    /// Floats, in drawing order.
    pub floats: Vec<Arc<FloatSnap>>,
    pub ime: ImeRequest,
    /// Use the background or, if absent, the foreground. [`StyleId::DEFAULT`] lets the
    /// renderer derive a colour from the default style.
    pub divider: StyleId,
    /// Width in logical pixels.
    pub vc_bar_width: u8,
    /// Minimize on each increase. The window manager can restore the window without the core.
    pub minimize: u32,
    /// Raise and focus on each increase, as for [`Self::minimize`].
    pub raise: u32,
    /// Pass the requesting client's activation token to the compositor at window creation.
    pub activation: Option<Arc<str>>,
    pub window: WindowSpec,
    /// Shared spinner position in steps of one turn divided by [`crate::icon::SPINNER_STEPS`].
    pub spinner: Option<u8>,
    /// Wait for a frame laid out with the new metrics before switching fonts.
    pub metrics_epoch: u64,
}

impl FrameSnap {
    pub fn origin(&self, scale: f64) -> (u32, u32) {
        let (left, _, top, _) = self.window.cell_padding(scale, self.size_px, self.echo.rect);
        (left, top)
    }
}
