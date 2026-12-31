// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Folds and pins use Emacs's bitmaps.

use ned_display::FringeBitmap;
pub use ned_layout::WrapMarks;

/// Must match `ned-render`'s `sprite::shapes::SHAPE_BASE`. Offsets 0–3 follow `WrapMarks` order.
pub const SHAPE_BASE: u16 = 0xff00;

pub const WRAP_MARKS: WrapMarks = WrapMarks::SHAPES;

pub const ELLIPSIS_MARK: FringeBitmap = FringeBitmap::Custom(SHAPE_BASE + 4);

/// Error, warning and info, in that order.
pub const SEVERITY_MARKS: [FringeBitmap; 3] = [
    FringeBitmap::Custom(SHAPE_BASE + 5),
    FringeBitmap::Custom(SHAPE_BASE + 6),
    FringeBitmap::Custom(SHAPE_BASE + 7),
];

/// Continuation bar first, then the inset bar that starts a run.
pub const BAR_MARKS: [FringeBitmap; 2] = [
    FringeBitmap::Custom(SHAPE_BASE + 8),
    FringeBitmap::Custom(SHAPE_BASE + 9),
];
