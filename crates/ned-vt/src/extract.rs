// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Extract cells with resolved colours. libghostty marks no rows dirty for cursor or default
//! colour changes, so compare both separately and redraw all rows for a colour change.

use crate::backend::Rgb;

bitflags::bitflags! {
    /// Attributes of a cell, with the bit values of `ned_display::CellFlags`.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct VtCellFlags: u16 {
        const BOLD = 1;
        const ITALIC = 1 << 1;
        /// Underlined (any underline style).
        const UNDERLINE = 1 << 2;
        /// Foreground and background swapped (already applied to the colours).
        const INVERSE = 1 << 3;
        const DIM = 1 << 4;
        const STRIKE = 1 << 5;
        /// The first half of a wide character.
        const WIDE = 1 << 6;
        /// The second half of a wide character: draw nothing.
        const SPACER = 1 << 7;
        /// Part of an OSC 8 hyperlink.
        const HYPERLINK = 1 << 8;
        const INVISIBLE = 1 << 9;
        /// The row's cluster at this column includes the first code point in `ch`.
        const CLUSTER = 1 << 10;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VtCell {
    /// The character (the first code point of a cluster; a space for an empty cell).
    pub ch: char,
    pub fg: Rgb,
    pub bg: Rgb,
    pub flags: VtCellFlags,
}

impl Default for VtCell {
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: Rgb::default(),
            bg: Rgb::default(),
            flags: VtCellFlags::empty(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CursorShape {
    #[default]
    Block,
    Bar,
    Underline,
    /// A hollow block (the window is unfocused).
    HollowBlock,
}

/// The program's cursor in viewport coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct VtCursor {
    pub col: u16,
    pub row: u16,
    /// The position is valid even if the program has hidden the cursor.
    pub in_viewport: bool,
    /// Shown (DECTCEM, and inside the viewport).
    pub visible: bool,
    pub blinking: bool,
    pub shape: CursorShape,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FrameColors {
    pub foreground: Rgb,
    pub background: Rgb,
    pub cursor: Option<Rgb>,
}

impl FrameColors {
    pub(crate) fn blank_cell(&self) -> VtCell {
        VtCell {
            fg: self.foreground,
            bg: self.background,
            ..VtCell::default()
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RowClusters<'a> {
    text: &'a str,
    spans: &'a [(u16, u32, u32)],
}

impl<'a> RowClusters<'a> {
    /// Clusters over `text`, each `(column, start, end)` a byte range of it.
    pub fn new(text: &'a str, spans: &'a [(u16, u32, u32)]) -> Self {
        Self { text, spans }
    }

    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (u16, &'a str)> + 'a {
        let text = self.text;
        self.spans
            .iter()
            .filter_map(move |&(col, start, end)| Some((col, text.get(start as usize..end as usize)?)))
    }
}

/// Keep rows across calls to `begin`. An incremental update sends only changed rows.
pub trait FrameSink {
    fn begin(&mut self, cols: u16, rows: u16, colors: &FrameColors);

    fn set_row(&mut self, y: u16, cells: &[VtCell], clusters: &RowClusters<'_>);

    /// Called last, with the program's cursor (also when no row changed).
    fn set_cursor(&mut self, cursor: VtCursor);
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VtFrame {
    pub cols: u16,
    pub rows: u16,
    /// `rows × cols` cells, row-major.
    pub cells: Vec<VtCell>,
    pub clusters: Vec<Vec<(u16, Box<str>)>>,
    pub dirty: Vec<bool>,
    pub colors: FrameColors,
    pub cursor: VtCursor,
}

impl VtFrame {
    pub fn row(&self, y: u16) -> &[VtCell] {
        let cols = usize::from(self.cols);
        let start = usize::from(y) * cols;
        self.cells.get(start..start + cols).unwrap_or_default()
    }

    /// The text of row `y`: clusters expanded, spacers skipped, trailing blanks trimmed.
    pub fn row_text(&self, y: u16) -> String {
        let clusters = self
            .clusters
            .get(usize::from(y))
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut text = String::new();
        for (x, cell) in self.row(y).iter().enumerate() {
            if cell.flags.contains(VtCellFlags::SPACER) {
                continue;
            }
            match clusters.iter().find(|(col, _)| usize::from(*col) == x) {
                Some((_, cluster)) if cell.flags.contains(VtCellFlags::CLUSTER) => text.push_str(cluster),
                _ => text.push(cell.ch),
            }
        }
        text.truncate(text.trim_end().len());
        text
    }

    /// The rows rewritten since the last call, clearing their flags.
    pub fn take_dirty(&mut self) -> Vec<u16> {
        let rows = self
            .dirty
            .iter()
            .enumerate()
            .filter(|(_, dirty)| **dirty)
            .filter_map(|(y, _)| u16::try_from(y).ok())
            .collect();
        self.dirty.fill(false);
        rows
    }
}

impl FrameSink for VtFrame {
    fn begin(&mut self, cols: u16, rows: u16, colors: &FrameColors) {
        self.colors = *colors;
        if (self.cols, self.rows) == (cols, rows) {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        let blank = colors.blank_cell();
        self.cells = vec![blank; usize::from(cols) * usize::from(rows)];
        self.clusters = vec![Vec::new(); usize::from(rows)];
        self.dirty = vec![true; usize::from(rows)];
    }

    fn set_row(&mut self, y: u16, cells: &[VtCell], clusters: &RowClusters<'_>) {
        let cols = usize::from(self.cols);
        let start = usize::from(y) * cols;
        let Some(target) = self.cells.get_mut(start..start + cols) else {
            return;
        };
        let n = cells.len().min(cols);
        target[..n].copy_from_slice(&cells[..n]);
        if let Some(row) = self.clusters.get_mut(usize::from(y)) {
            row.clear();
            row.extend(clusters.iter().map(|(col, text)| (col, Box::from(text))));
        }
        if let Some(dirty) = self.dirty.get_mut(usize::from(y)) {
            *dirty = true;
        }
    }

    fn set_cursor(&mut self, cursor: VtCursor) {
        self.cursor = cursor;
    }
}

#[cfg(feature = "ghostty")]
pub(crate) use walk::extract;

#[cfg(feature = "ghostty")]
mod walk {
    #![expect(
        unsafe_code,
        reason = "libghostty-vt render-state rows; every block states its SAFETY"
    )]

    use std::mem;
    use std::ptr;

    use ned_vt_sys as ffi;

    use super::{CursorShape, FrameColors, FrameSink, RowClusters, VtCell, VtCellFlags, VtCursor};
    use crate::backend::{Rgb, VtError};
    use crate::ghostty::{check, rgb};
    use crate::layout_json::{BitField, CellLayout};
    use crate::render_state::{CachedStyle, Delivered, VtRenderState};

    struct Frame {
        colors: FrameColors,
        palette: [Rgb; 256],
    }

    pub(crate) fn extract<S: FrameSink>(
        state: &mut VtRenderState,
        sink: &mut S,
        full: bool,
    ) -> Result<bool, VtError> {
        extract_with(state, sink, full, decode_row)
    }

    fn extract_with<S: FrameSink>(
        state: &mut VtRenderState,
        sink: &mut S,
        full: bool,
        decode: impl FnMut(&mut VtRenderState, &Frame, u16) -> Result<(), VtError>,
    ) -> Result<bool, VtError> {
        let dirty = state.dirty()?;
        let frame = frame(state)?;
        let delivered = Delivered {
            size: state.grid_size()?,
            colors: frame.colors,
            cursor: cursor(state)?,
        };
        let last = state.delivered;
        let every_row = full
            || dirty == ffi::GhosttyRenderStateDirty_GHOSTTY_RENDER_STATE_DIRTY_FULL
            || last.is_none_or(|last| (last.size, last.colors) != (delivered.size, delivered.colors));
        let rows_changed =
            every_row || dirty != ffi::GhosttyRenderStateDirty_GHOSTTY_RENDER_STATE_DIRTY_FALSE;
        if !rows_changed && last == Some(delivered) {
            return Ok(false);
        }
        // Reading a row consumes its dirty flag. A failure must leave the sink untouched and
        // make the next extraction read even the rows already marked clean.
        state.delivered = None;
        state.cells_out.clear();
        state.decoded.clear();
        state.graphemes.clear();
        state.spans.clear();
        if rows_changed {
            read_rows(state, &frame, delivered.size, every_row, decode)?;
        }
        // SAFETY: the render state is ours.
        check(unsafe { ffi::ghostty_render_state_clean(state.raw) })?;
        let (cols, rows) = delivered.size;
        sink.begin(cols, rows, &frame.colors);
        for (i, (y, spans)) in state.decoded.iter().enumerate() {
            let start = i * usize::from(cols);
            let cells = &state.cells_out[start..start + usize::from(cols)];
            let clusters = RowClusters::new(&state.graphemes, &state.spans[spans.clone()]);
            sink.set_row(*y, cells, &clusters);
        }
        sink.set_cursor(delivered.cursor);
        state.delivered = Some(delivered);
        Ok(true)
    }

    fn read_rows(
        state: &mut VtRenderState,
        frame: &Frame,
        (cols, rows): (u16, u16),
        every_row: bool,
        mut decode: impl FnMut(&mut VtRenderState, &Frame, u16) -> Result<(), VtError>,
    ) -> Result<(), VtError> {
        // SAFETY: the iterator handle is ours; libghostty points it at this render state's rows.
        check(unsafe {
            ffi::ghostty_render_state_get(
                state.raw,
                ffi::GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_ROW_ITERATOR,
                (&raw mut state.rows).cast(),
            )
        })?;
        let iterator = state.rows;
        let mut y = 0u16;
        let mut first = true;
        loop {
            let row = if every_row {
                // SAFETY: the iterator was populated above and the render state is not updated meanwhile.
                if !unsafe { ffi::ghostty_render_state_row_iterator_next(iterator) } {
                    break;
                }
                if !first {
                    y += 1;
                }
                first = false;
                y
            } else {
                let mut dirty_y = 0u16;
                // SAFETY: as above; `dirty_y` is the out slot.
                if !unsafe { ffi::ghostty_render_state_row_iterator_next_dirty(iterator, &raw mut dirty_y) } {
                    break;
                }
                dirty_y
            };
            if row >= rows {
                break;
            }
            let start = state.spans.len();
            decode(state, frame, cols)?;
            state.decoded.push((row, start..state.spans.len()));
            let clean = false;
            // SAFETY: the iterator is on this row; the option takes a bool read during the call.
            unsafe {
                ffi::ghostty_render_state_row_set(
                    iterator,
                    ffi::GhosttyRenderStateRowOption_GHOSTTY_RENDER_STATE_ROW_OPTION_DIRTY,
                    (&raw const clean).cast(),
                );
            }
        }
        Ok(())
    }

    fn frame(state: &VtRenderState) -> Result<Frame, VtError> {
        let mut colors = ffi::GhosttyRenderStateColors {
            size: mem::size_of::<ffi::GhosttyRenderStateColors>(),
            ..ffi::GhosttyRenderStateColors::default()
        };
        // SAFETY: `colors` is the sized struct this datum writes.
        check(unsafe {
            ffi::ghostty_render_state_get(
                state.raw,
                ffi::GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_COLORS,
                (&raw mut colors).cast(),
            )
        })?;
        Ok(Frame {
            colors: FrameColors {
                foreground: rgb(colors.foreground),
                background: rgb(colors.background),
                cursor: colors.cursor_has_value.then(|| rgb(colors.cursor)),
            },
            palette: colors.palette.map(rgb),
        })
    }

    fn decode_row(state: &mut VtRenderState, frame: &Frame, cols: u16) -> Result<(), VtError> {
        let mut view = ffi::GhosttyCellsView {
            ptr: ptr::null(),
            len: 0,
        };
        // SAFETY: the iterator is on a row; `view` is the out slot of CELLS_RAW.
        check(unsafe {
            ffi::ghostty_render_state_row_get(
                state.rows,
                ffi::GhosttyRenderStateRowData_GHOSTTY_RENDER_STATE_ROW_DATA_CELLS_RAW,
                (&raw mut view).cast(),
            )
        })?;
        let raw: &[u64] = if view.ptr.is_null() {
            &[]
        } else {
            // SAFETY: libghostty returned `len` packed cells that stay valid until the next update.
            unsafe { std::slice::from_raw_parts(view.ptr, view.len) }
        };
        let blank = frame.colors.blank_cell();
        let start = state.cells_out.len();
        state.cells_out.resize(start + usize::from(cols), blank);
        state.styles.next_row();
        state.cells_ready = false;
        // Out of the state while the row is decoded, so the loop writes it without bounds checks.
        let mut cells = mem::take(&mut state.cells_out);
        let decoded = decode_cells(state, frame, raw, &mut cells[start..]);
        state.cells_out = cells;
        decoded
    }

    fn decode_cells(
        state: &mut VtRenderState,
        frame: &Frame,
        raw: &[u64],
        cells: &mut [VtCell],
    ) -> Result<(), VtError> {
        let decoder = Decoder::new(&state.layout, frame);
        let presentation = state.presentation;
        for (x, (&word, out)) in raw.iter().zip(cells.iter_mut()).enumerate() {
            if word & presentation == 0 {
                continue;
            }
            let col = u16::try_from(x).unwrap_or(u16::MAX);
            let style_id = decoder.style_id.get(word);
            let style = match state.styles.get(style_id) {
                Some(style) => style,
                None => style_of(state, frame, style_id, col)?,
            };
            let (cell, cluster) = decoder.cell(word, style);
            *out = cell;
            if cluster && grapheme(state, col)? {
                out.flags |= VtCellFlags::CLUSTER;
            }
        }
        Ok(())
    }

    #[derive(Clone, Copy)]
    struct Field {
        shift: u32,
        mask: u64,
    }

    impl Field {
        fn of(field: BitField) -> Field {
            Field {
                shift: field.lsb,
                mask: field.mask() >> field.lsb,
            }
        }

        fn get(self, word: u64) -> u64 {
            (word >> self.shift) & self.mask
        }
    }

    /// Precompute masks once per row to avoid deriving them for every cell.
    struct Decoder<'f> {
        content_tag: Field,
        codepoint: Field,
        palette: Field,
        rgb: [Field; 3],
        style_id: Field,
        wide: Field,
        hyperlink: Field,
        frame: &'f Frame,
    }

    impl<'f> Decoder<'f> {
        fn new(layout: &CellLayout, frame: &'f Frame) -> Self {
            Decoder {
                content_tag: Field::of(layout.content_tag),
                codepoint: Field::of(layout.codepoint),
                palette: Field::of(layout.palette),
                rgb: layout.rgb.map(Field::of),
                style_id: Field::of(layout.style_id),
                wide: Field::of(layout.wide),
                hyperlink: Field::of(layout.hyperlink),
                frame,
            }
        }

        /// `true` tells the caller to read the full grapheme cluster.
        #[inline]
        fn cell(&self, word: u64, style: CachedStyle) -> (VtCell, bool) {
            let frame = self.frame;
            let mut flags = style.flags;
            let (ch, content_bg, cluster) = match self.content_tag.get(word) {
                2 => {
                    let index = self.palette.get(word) as usize % 256;
                    (' ', Some(frame.palette[index]), false)
                }
                3 => {
                    let [r, g, b] = self.rgb.map(|f| f.get(word) as u8);
                    (' ', Some(Rgb::new(r, g, b)), false)
                }
                tag => {
                    let ch = char::from_u32(self.codepoint.get(word) as u32)
                        .filter(|c| *c != '\0')
                        .unwrap_or(' ');
                    (ch, None, tag == 1)
                }
            };
            match self.wide.get(word) {
                1 => flags |= VtCellFlags::WIDE,
                2 => flags |= VtCellFlags::SPACER,
                _ => {}
            }
            if self.hyperlink.get(word) != 0 {
                flags |= VtCellFlags::HYPERLINK;
            }
            let mut fg = style.fg.unwrap_or(frame.colors.foreground);
            let mut bg = content_bg.or(style.bg).unwrap_or(frame.colors.background);
            if flags.contains(VtCellFlags::INVERSE) {
                mem::swap(&mut fg, &mut bg);
            }
            (VtCell { ch, fg, bg, flags }, cluster)
        }
    }

    /// Keep cache misses out of line so the cell loop stays small.
    #[inline(never)]
    fn style_of(
        state: &mut VtRenderState,
        frame: &Frame,
        style_id: u64,
        col: u16,
    ) -> Result<CachedStyle, VtError> {
        let style = if style_id == 0 {
            CachedStyle::default()
        } else {
            read_style(state, frame, col)?
        };
        state.styles.put(style_id, style);
        Ok(style)
    }

    fn read_style(state: &mut VtRenderState, frame: &Frame, col: u16) -> Result<CachedStyle, VtError> {
        select_cell(state, col)?;
        let mut raw = ffi::GhosttyStyle {
            size: mem::size_of::<ffi::GhosttyStyle>(),
            ..ffi::GhosttyStyle::default()
        };
        // SAFETY: the row cells are on the cell; `raw` is the sized struct STYLE writes.
        check(unsafe {
            ffi::ghostty_render_state_row_cells_get(
                state.cells,
                ffi::GhosttyRenderStateRowCellsData_GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_STYLE,
                (&raw mut raw).cast(),
            )
        })?;
        let attributes = [
            (raw.bold, VtCellFlags::BOLD),
            (raw.italic, VtCellFlags::ITALIC),
            (raw.underline != 0, VtCellFlags::UNDERLINE),
            (raw.inverse, VtCellFlags::INVERSE),
            (raw.faint, VtCellFlags::DIM),
            (raw.strikethrough, VtCellFlags::STRIKE),
            (raw.invisible, VtCellFlags::INVISIBLE),
        ];
        let flags = attributes
            .iter()
            .filter(|(on, _)| *on)
            .fold(VtCellFlags::empty(), |all, (_, flag)| all | *flag);
        Ok(CachedStyle {
            fg: color(raw.fg_color, &frame.palette),
            bg: color(raw.bg_color, &frame.palette),
            flags,
        })
    }

    fn color(color: ffi::GhosttyStyleColor, palette: &[Rgb; 256]) -> Option<Rgb> {
        match color.tag {
            ffi::GhosttyStyleColorTag_GHOSTTY_STYLE_COLOR_PALETTE => {
                // SAFETY: the tag says the palette field is set.
                let index = unsafe { color.value.palette };
                Some(palette[usize::from(index)])
            }
            ffi::GhosttyStyleColorTag_GHOSTTY_STYLE_COLOR_RGB => {
                // SAFETY: the tag says the RGB field is set.
                let value = unsafe { color.value.rgb };
                Some(rgb(value))
            }
            _ => None,
        }
    }

    fn grapheme(state: &mut VtRenderState, col: u16) -> Result<bool, VtError> {
        select_cell(state, col)?;
        let mut buffer = ffi::GhosttyBuffer {
            ptr: state.grapheme_buf.as_mut_ptr(),
            cap: state.grapheme_buf.len(),
            len: 0,
        };
        // SAFETY: the row cells are on the cell; libghostty writes at most `cap` bytes to `ptr`.
        let code = unsafe {
            ffi::ghostty_render_state_row_cells_get(
                state.cells,
                ffi::GhosttyRenderStateRowCellsData_GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_UTF8,
                (&raw mut buffer).cast(),
            )
        };
        if check(code).is_err() || buffer.len == 0 || buffer.len > state.grapheme_buf.len() {
            return Ok(false);
        }
        let Ok(cluster) = std::str::from_utf8(&state.grapheme_buf[..buffer.len]) else {
            return Ok(false);
        };
        let start = u32::try_from(state.graphemes.len()).unwrap_or(u32::MAX);
        state.graphemes.push_str(cluster);
        let end = u32::try_from(state.graphemes.len()).unwrap_or(u32::MAX);
        state.spans.push((col, start, end));
        Ok(true)
    }

    fn select_cell(state: &mut VtRenderState, col: u16) -> Result<(), VtError> {
        if !state.cells_ready {
            // SAFETY: the iterator is on a row; libghostty points the row-cells handle, ours, at it.
            check(unsafe {
                ffi::ghostty_render_state_row_get(
                    state.rows,
                    ffi::GhosttyRenderStateRowData_GHOSTTY_RENDER_STATE_ROW_DATA_CELLS,
                    (&raw mut state.cells).cast(),
                )
            })?;
            state.cells_ready = true;
        }
        // SAFETY: the row cells were loaded for this row.
        check(unsafe { ffi::ghostty_render_state_row_cells_select(state.cells, col) })
    }

    fn cursor(state: &VtRenderState) -> Result<VtCursor, VtError> {
        let mut raw = ffi::GhosttyRenderStateCursor {
            size: mem::size_of::<ffi::GhosttyRenderStateCursor>(),
            ..ffi::GhosttyRenderStateCursor::default()
        };
        // SAFETY: `raw` is the sized struct CURSOR writes.
        check(unsafe {
            ffi::ghostty_render_state_get(
                state.raw,
                ffi::GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_CURSOR,
                (&raw mut raw).cast(),
            )
        })?;
        let shape = match raw.visual_style {
            ffi::GhosttyRenderStateCursorVisualStyle_GHOSTTY_RENDER_STATE_CURSOR_VISUAL_STYLE_BAR => CursorShape::Bar,
            ffi::GhosttyRenderStateCursorVisualStyle_GHOSTTY_RENDER_STATE_CURSOR_VISUAL_STYLE_UNDERLINE => {
                CursorShape::Underline
            }
            ffi::GhosttyRenderStateCursorVisualStyle_GHOSTTY_RENDER_STATE_CURSOR_VISUAL_STYLE_BLOCK_HOLLOW => {
                CursorShape::HollowBlock
            }
            _ => CursorShape::Block,
        };
        // libghostty leaves the position undefined while the cursor is outside the viewport.
        let inside = raw.viewport_has_value;
        Ok(VtCursor {
            col: if inside { raw.viewport_x } else { 0 },
            row: if inside { raw.viewport_y } else { 0 },
            in_viewport: inside,
            visible: inside && raw.visible,
            blinking: raw.blinking,
            shape,
        })
    }

    #[test]
    fn a_failed_second_row_keeps_the_shown_frame_and_forces_a_whole_refresh() {
        use crate::{Effects, RenderBackend, TermConfig, TermSize, TerminalBackend, VtFrame, VtTerminal};

        let mut terminal = VtTerminal::new(&TermConfig {
            size: TermSize::new(12, 3, 8, 20),
            ..TermConfig::default()
        })
        .unwrap();
        let mut state = VtRenderState::new().unwrap();
        let mut shown = VtFrame::default();
        let update = |state: &mut VtRenderState, terminal: &VtTerminal| {
            state.begin_update(terminal).unwrap();
            state.end_update().unwrap();
        };
        terminal.feed(b"old\r\nold", &mut Effects::default());
        update(&mut state, &terminal);
        assert!(state.extract(&mut shown, false).unwrap());
        shown.take_dirty();
        let before = shown.clone();
        terminal.feed("\x1b[1;1Hone👍🏽\x1b[2;1Htwo👍🏻".as_bytes(), &mut Effects::default());
        update(&mut state, &terminal);
        let mut decoded = 0;
        let failed = extract_with(&mut state, &mut shown, false, |state, frame, cols| {
            if decoded == 1 {
                return Err(VtError::InvalidValue);
            }
            decode_row(state, frame, cols)?;
            decoded += 1;
            Ok(())
        });
        assert!(failed.is_err());
        assert_eq!(decoded, 1);
        assert_eq!(shown, before);
        update(&mut state, &terminal);
        assert!(state.extract(&mut shown, false).unwrap());
        assert_eq!(shown.take_dirty(), [0, 1, 2]);
        assert_eq!(shown.row_text(0), "one👍🏽");
        assert_eq!(shown.row_text(1), "two👍🏻");
        update(&mut state, &terminal);
        assert!(!state.extract(&mut shown, false).unwrap());
    }
}
