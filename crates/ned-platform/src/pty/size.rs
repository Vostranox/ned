// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

/// Pixel dimensions are zero when unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PtySize {
    pub rows: u16,
    pub cols: u16,
    pub pixel_width: u16,
    pub pixel_height: u16,
}

impl PtySize {
    pub fn of_cells(cols: u16, rows: u16, cell_w: u16, cell_h: u16) -> Self {
        Self {
            rows,
            cols,
            pixel_width: cols.saturating_mul(cell_w),
            pixel_height: rows.saturating_mul(cell_h),
        }
    }
}
