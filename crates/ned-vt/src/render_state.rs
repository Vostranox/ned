// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! libghostty consumes dirty flags during an update. If another render state
//! updated the same terminal, rebuild every row.

#![expect(
    unsafe_code,
    reason = "libghostty-vt render state; every block states its SAFETY"
)]

use std::ptr;
use std::sync::OnceLock;

use ned_vt_sys as ffi;

use crate::backend::{RenderBackend, Rgb, VtError};
use crate::extract::{self, FrameColors, FrameSink, VtCell, VtCellFlags, VtCursor};
use crate::ghostty::check;
use crate::layout_json::CellLayout;
use crate::terminal::VtTerminal;

/// A base plus page.zig's grapheme_max_len suffix code points, each up to four UTF-8 bytes.
const GRAPHEME_LIMIT: usize = (1 + 64) * 4;

#[derive(Debug)]
pub struct VtRenderState {
    pub(crate) raw: ffi::GhosttyRenderState,
    pub(crate) rows: ffi::GhosttyRenderStateRowIterator,
    pub(crate) cells: ffi::GhosttyRenderStateRowCells,
    pub(crate) layout: CellLayout,
    pub(crate) presentation: u64,
    /// The decoded rows, packed in extraction order until the whole update succeeds.
    pub(crate) cells_out: Vec<VtCell>,
    /// Each decoded row's number and range in `spans`.
    pub(crate) decoded: Vec<(u16, std::ops::Range<usize>)>,
    pub(crate) styles: StyleCache,
    /// Whether `cells` points at the current row.
    pub(crate) cells_ready: bool,
    pub(crate) delivered: Option<Delivered>,
    /// The terminal (by address) and its update count as of this render state's last update.
    seen_update: Option<(usize, u64)>,
    /// The decoded rows' clusters, concatenated, and their `(column, start, end)`.
    pub(crate) graphemes: String,
    pub(crate) spans: Vec<(u16, u32, u32)>,
    pub(crate) grapheme_buf: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CachedStyle {
    pub(crate) fg: Option<Rgb>,
    pub(crate) bg: Option<Rgb>,
    pub(crate) flags: VtCellFlags,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Delivered {
    pub(crate) size: (u16, u16),
    pub(crate) colors: FrameColors,
    pub(crate) cursor: VtCursor,
}

/// The slots of a [`StyleCache`]: a power of two, so a style id maps to its slot with a mask.
const STYLE_SLOTS: usize = 256;

/// Style IDs are page-local, so each row starts a new cache generation.
#[derive(Debug)]
pub(crate) struct StyleCache {
    /// Per slot: style id, the generation that stored it, the style.
    slots: Box<[(u64, u32, CachedStyle); STYLE_SLOTS]>,
    generation: u32,
}

impl Default for StyleCache {
    fn default() -> Self {
        Self {
            slots: Box::new([(0, 0, CachedStyle::default()); STYLE_SLOTS]),
            generation: 1,
        }
    }
}

impl StyleCache {
    pub(crate) fn next_row(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            // Wrapped: stale slots must not match the restarted generations.
            self.slots.fill((0, 0, CachedStyle::default()));
            self.generation = 1;
        }
    }

    pub(crate) fn get(&self, id: u64) -> Option<CachedStyle> {
        let (slot_id, generation, style) = self.slots[slot(id)];
        (slot_id == id && generation == self.generation).then_some(style)
    }

    pub(crate) fn put(&mut self, id: u64, style: CachedStyle) {
        self.slots[slot(id)] = (id, self.generation, style);
    }
}

fn slot(id: u64) -> usize {
    (id as usize) & (STYLE_SLOTS - 1)
}

// SAFETY: the handles belong to this value alone and libghostty has no thread affinity; the UI thread
// owns a render state.
unsafe impl Send for VtRenderState {}

impl Drop for VtRenderState {
    fn drop(&mut self) {
        // SAFETY: the handles are ours and freed once; freeing null is allowed.
        unsafe {
            ffi::ghostty_render_state_row_cells_free(self.cells);
            ffi::ghostty_render_state_row_iterator_free(self.rows);
            ffi::ghostty_render_state_free(self.raw);
        }
    }
}

fn layout() -> Result<CellLayout, VtError> {
    static LAYOUT: OnceLock<Result<CellLayout, VtError>> = OnceLock::new();
    LAYOUT
        .get_or_init(|| {
            // SAFETY: libghostty returns a static NUL-terminated manifest (or null).
            let manifest = unsafe { ffi::ghostty_type_json() };
            if manifest.is_null() {
                return Err(VtError::Layout("ghostty_type_json returned nothing".into()));
            }
            // SAFETY: as above.
            let text = unsafe { std::ffi::CStr::from_ptr(manifest) }.to_string_lossy();
            CellLayout::parse(&text)
        })
        .clone()
}

impl VtRenderState {
    fn start_over(&mut self) -> Result<(), VtError> {
        let mut fresh = ptr::null_mut();
        // SAFETY: an out pointer to a fresh handle; a null allocator selects libghostty's default.
        check(unsafe { ffi::ghostty_render_state_new(ptr::null(), &raw mut fresh) })?;
        // SAFETY: the old handle is ours and freed once; the row iterator and row cells are pointed at
        // the new one before they are read again (`extract`, `cells_ready`).
        unsafe { ffi::ghostty_render_state_free(self.raw) };
        self.raw = fresh;
        self.cells_ready = false;
        Ok(())
    }

    pub(crate) fn dirty(&self) -> Result<ffi::GhosttyRenderStateDirty, VtError> {
        let mut dirty = ffi::GhosttyRenderStateDirty_GHOSTTY_RENDER_STATE_DIRTY_FALSE;
        // SAFETY: `dirty` is the enum this datum writes.
        check(unsafe {
            ffi::ghostty_render_state_get(
                self.raw,
                ffi::GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_DIRTY,
                (&raw mut dirty).cast(),
            )
        })?;
        Ok(dirty)
    }

    pub(crate) fn grid_size(&self) -> Result<(u16, u16), VtError> {
        let mut cols = 0u16;
        let mut rows = 0u16;
        // SAFETY: both data are u16 values.
        unsafe {
            check(ffi::ghostty_render_state_get(
                self.raw,
                ffi::GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_COLS,
                (&raw mut cols).cast(),
            ))?;
            check(ffi::ghostty_render_state_get(
                self.raw,
                ffi::GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_ROWS,
                (&raw mut rows).cast(),
            ))?;
        }
        Ok((cols, rows))
    }
}

impl RenderBackend for VtRenderState {
    type Backend = VtTerminal;

    fn new() -> Result<Self, VtError> {
        let layout = layout()?;
        let mut raw = ptr::null_mut();
        let mut rows = ptr::null_mut();
        let mut cells = ptr::null_mut();
        // SAFETY: out pointers to fresh handles; a null allocator selects libghostty's default.
        let created = unsafe {
            [
                ffi::ghostty_render_state_new(ptr::null(), &raw mut raw),
                ffi::ghostty_render_state_row_iterator_new(ptr::null(), &raw mut rows),
                ffi::ghostty_render_state_row_cells_new(ptr::null(), &raw mut cells),
            ]
        };
        // Built first so that a failure frees what was created (freeing null is a no-op).
        let state = Self {
            raw,
            rows,
            cells,
            layout,
            presentation: layout.presentation_mask(),
            cells_out: Vec::new(),
            decoded: Vec::new(),
            styles: StyleCache::default(),
            cells_ready: false,
            delivered: None,
            seen_update: None,
            graphemes: String::new(),
            spans: Vec::new(),
            grapheme_buf: vec![0; GRAPHEME_LIMIT],
        };
        for code in created {
            check(code)?;
        }
        Ok(state)
    }

    fn begin_update(&mut self, terminal: &VtTerminal) -> Result<(), VtError> {
        let identity = terminal.raw().addr();
        let before = terminal.count_update();
        let consumed_elsewhere = self.seen_update.is_some_and(|seen| seen != (identity, before));
        if consumed_elsewhere {
            self.start_over()?;
        }
        self.seen_update = Some((identity, before.wrapping_add(1)));
        // SAFETY: both handles are live; the caller holds the terminal's lock (`&VtTerminal`).
        check(unsafe { ffi::ghostty_render_state_begin_update(self.raw, terminal.raw()) })
    }

    fn end_update(&mut self) -> Result<(), VtError> {
        // SAFETY: the render state is ours; phase 2 touches only its memory.
        check(unsafe { ffi::ghostty_render_state_end_update(self.raw) })
    }

    fn extract<S: FrameSink>(&mut self, sink: &mut S, full: bool) -> Result<bool, VtError> {
        extract::extract(self, sink, full)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "a test stops at its first broken expectation")]

    use serde_json::Value;

    use super::*;

    const CHECKED_IN: &str = include_str!("../../../tests/data/vt/cell-layout.json");

    #[test]
    fn the_checked_in_cell_layout_is_the_linked_builds() {
        // SAFETY: libghostty returns a static NUL-terminated manifest.
        let manifest = unsafe { std::ffi::CStr::from_ptr(ffi::ghostty_type_json()) };
        let linked: Value = serde_json::from_str(&manifest.to_string_lossy()).unwrap();
        let checked_in: Value = serde_json::from_str(CHECKED_IN).unwrap();
        assert_eq!(
            linked["types"]["GhosttyCell"], checked_in["types"]["GhosttyCell"],
            "tests/data/vt/cell-layout.json is stale"
        );
    }
}
