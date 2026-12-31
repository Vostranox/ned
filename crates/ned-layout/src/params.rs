// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The shared L2 cache keys layouts by parameter set and line content.

use std::sync::Arc;

use ned_display::metrics::{ProseMetrics, scaled_class};
use ned_display::{Advance, FringeBitmap, SizeClasses, SizeMetrics};

use crate::conv::u16_of;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WrapMode {
    None,
    #[default]
    Char,
    Word,
}

impl WrapMode {
    /// At zero horizontal offset, `partial_width` is the total width in columns of a split.
    /// Pass `None` for visual-line buffers so narrow splits still wrap.
    pub fn for_view(truncate_lines: bool, visual_line: bool, partial_width: Option<u32>) -> Self {
        let narrow = partial_width.is_some_and(|cols| cols < PARTIAL_WIDTH);
        if truncate_lines || narrow {
            WrapMode::None
        } else if visual_line {
            WrapMode::Word
        } else {
            WrapMode::Char
        }
    }
}

/// Split width threshold in columns, matching Emacs' `truncate-partial-width-windows`.
pub const PARTIAL_WIDTH: u32 = 50;

/// Metrics per size class. The default size (100 %) is class 0 even when `classes` is empty.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SizeTable {
    pub classes: SizeClasses,
    /// Prose stays on the grid until the UI supplies variable-pitch advances.
    pub prose: Option<Arc<ProseMetrics>>,
    /// Compose this scale with the prose size as the renderer does.
    pub scale: u16,
}

impl Default for SizeTable {
    fn default() -> Self {
        Self {
            classes: SizeClasses::new(),
            prose: None,
            scale: 100,
        }
    }
}

impl SizeTable {
    /// Missing sizes fall back to class 0.
    pub fn class_of(&self, pct: u16) -> u8 {
        if pct == 100 {
            return 0;
        }
        self.classes
            .iter()
            .position(|m| m.pct == pct)
            .and_then(|i| u8::try_from(i + 1).ok())
            .unwrap_or(0)
    }

    pub fn prose_pct(&self, pct: u16) -> u16 {
        if self.scale == 100 {
            pct
        } else {
            scaled_class(self.scale, pct)
        }
    }

    pub fn metrics(&self, class: u8) -> Option<&SizeMetrics> {
        usize::from(class)
            .checked_sub(1)
            .and_then(|i| self.classes.get(i))
            .filter(|m| m.pct != 100)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LayoutParams {
    pub text_cols: u32,
    /// Cell width in pixels: the advance rounded, for what is not a column.
    pub cell_w: u32,
    /// Use the unrounded advance for column edges. `None` uses whole cells of `cell_w`.
    pub advance: Option<Advance>,
    pub cell_h: u32,
    /// Baseline from the cell's top.
    pub baseline: u32,
    pub tab_width: u32,
    pub wrap: WrapMode,
    pub marks: Option<WrapMarks>,
    pub sizes: Arc<SizeTable>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WrapMarks {
    pub wrap_end: FringeBitmap,
    pub wrap_start: FringeBitmap,
    pub trunc_left: FringeBitmap,
    pub trunc_right: FringeBitmap,
}

impl WrapMarks {
    /// Keep these bitmap IDs in sync with `ned-render` starting at `sprite::shapes::SHAPE_BASE`.
    pub const SHAPES: WrapMarks = WrapMarks {
        wrap_end: FringeBitmap::Custom(0xff00),
        wrap_start: FringeBitmap::Custom(0xff01),
        trunc_left: FringeBitmap::Custom(0xff02),
        trunc_right: FringeBitmap::Custom(0xff03),
    };
}

impl LayoutParams {
    pub fn grid(&self) -> Advance {
        self.advance
            .unwrap_or_else(|| Advance::whole(u16_of(self.cell_w)))
    }
}

impl Default for LayoutParams {
    fn default() -> Self {
        Self {
            text_cols: 80,
            cell_w: 8,
            advance: None,
            cell_h: 20,
            baseline: 15,
            tab_width: 4,
            wrap: WrapMode::Char,
            marks: Some(WrapMarks::SHAPES),
            sizes: Arc::default(),
        }
    }
}
