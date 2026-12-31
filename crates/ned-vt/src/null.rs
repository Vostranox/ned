// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A blank grid for tests and builds without libghostty.

use std::ops::Range;

use crate::backend::{
    ColorScheme, KeyEncoding, MouseEncoding, RenderBackend, Rgb, Screen, ScreenPoint, Scroll, Scrollbar,
    TermColors, TermConfig, TermSize, TerminalBackend, VtError,
};
use crate::effects::Effects;
use crate::extract::{FrameColors, FrameSink, RowClusters, VtCell, VtCursor};
use crate::gridref::{FixedRef, GridRefId, GridRefs};
use crate::keys::VtKey;
use crate::modes::VtInputModes;
use crate::mouse::VtMouse;
use crate::reflow_map::{Extent, ReflowMap};
use crate::scrollback::{Compression, CompressionActivity, RowFacts, SearchStatus, page_end};

const DEFAULT_COLORS: FrameColors = FrameColors {
    foreground: Rgb::new(0xff, 0xff, 0xff),
    background: Rgb::new(0, 0, 0),
    cursor: None,
};

#[derive(Debug)]
pub struct NullBackend {
    size: TermSize,
    colors: FrameColors,
    refs: GridRefs<FixedRef>,
    /// Bumped by every change a render state must pick up.
    generation: u64,
}

impl NullBackend {
    fn total_rows(&self) -> u32 {
        u32::from(self.size.rows)
    }

    fn extent(&self) -> Extent {
        Extent {
            rows: self.total_rows(),
            cols: self.size.cols,
        }
    }

    fn page_row_count(&self, rows: Range<u32>) -> u32 {
        page_end(&rows, self.total_rows()).saturating_sub(rows.start)
    }
}

impl TerminalBackend for NullBackend {
    type Render = NullRender;
    type Keys = NullKeys;
    type Mouse = NullMouse;

    const NAME: &'static str = "null";

    fn new(config: &TermConfig) -> Result<Self, VtError> {
        let mut backend = Self {
            size: config.size,
            colors: DEFAULT_COLORS,
            refs: GridRefs::default(),
            generation: 0,
        };
        backend.set_colors(&config.colors)?;
        Ok(backend)
    }

    fn feed(&mut self, _bytes: &[u8], _effects: &mut Effects) -> crate::RedrawHint {
        crate::RedrawHint::default()
    }

    fn resize(&mut self, size: TermSize, _effects: &mut Effects) -> Result<(), VtError> {
        if size != self.size {
            self.size = size;
            self.generation += 1;
        }
        Ok(())
    }

    fn resize_mapped(&mut self, size: TermSize, effects: &mut Effects) -> Result<ReflowMap, VtError> {
        let before = self.extent();
        self.resize(size, effects)?;
        let map = ReflowMap::new(before, self.extent(), 0, None);
        for (_, at) in self.refs.iter_mut() {
            // Nothing is removed from the top, so every cell has one near it.
            *at = map.nearest(*at).unwrap_or_default();
        }
        Ok(map)
    }

    fn size(&self) -> TermSize {
        self.size
    }

    fn input_modes(&self) -> VtInputModes {
        VtInputModes::default()
    }

    fn set_colors(&mut self, colors: &TermColors) -> Result<(), VtError> {
        self.colors = FrameColors {
            foreground: colors.foreground.unwrap_or(DEFAULT_COLORS.foreground),
            background: colors.background.unwrap_or(DEFAULT_COLORS.background),
            cursor: colors.cursor,
        };
        self.generation += 1;
        Ok(())
    }

    fn set_color_scheme(&mut self, _scheme: Option<ColorScheme>, _effects: &mut Effects) {}

    fn set_scrollback_bytes(&mut self, _bytes: usize) -> Result<(), VtError> {
        Ok(())
    }

    fn reset(&mut self) {}

    fn screen(&self) -> Screen {
        Screen::Primary
    }

    fn cursor_at_prompt(&self) -> bool {
        false
    }

    fn title(&self) -> String {
        String::new()
    }

    fn cursor(&self) -> ScreenPoint {
        ScreenPoint::default()
    }

    fn scroll_viewport(&mut self, _scroll: Scroll) {}

    fn scrollbar(&self) -> Scrollbar {
        let rows = u64::from(self.size.rows);
        Scrollbar {
            total: rows,
            offset: 0,
            len: rows,
        }
    }

    fn read_plain_rows(&self, rows: Range<u32>, _unwrap: bool, out: &mut String) -> Result<u32, VtError> {
        let count = self.page_row_count(rows);
        out.extend(std::iter::repeat_n('\n', count as usize));
        Ok(count)
    }

    fn row_facts(&self, row: u32) -> Result<RowFacts, VtError> {
        if row < self.total_rows() {
            Ok(RowFacts::default())
        } else {
            Err(VtError::NoValue)
        }
    }

    fn read_row_facts(&self, rows: Range<u32>, out: &mut Vec<RowFacts>) -> Result<u32, VtError> {
        let count = self.page_row_count(rows);
        out.extend(std::iter::repeat_n(RowFacts::default(), count as usize));
        Ok(count)
    }

    fn hyperlink_at(&self, _at: ScreenPoint, _out: &mut String) -> Result<bool, VtError> {
        Ok(false)
    }

    fn select_output(&self, _at: ScreenPoint) -> Option<(ScreenPoint, ScreenPoint)> {
        None
    }

    fn track(&mut self, at: ScreenPoint) -> Result<GridRefId, VtError> {
        if at.row >= self.total_rows() || at.col >= self.size.cols {
            return Err(VtError::InvalidValue);
        }
        Ok(self.refs.insert(at))
    }

    fn resolve(&self, id: GridRefId) -> Option<ScreenPoint> {
        self.refs
            .get(id)
            .copied()
            .filter(|at| at.row < self.total_rows() && at.col < self.size.cols)
    }

    fn untrack(&mut self, id: GridRefId) {
        self.refs.remove(id);
    }

    fn compression_activity(&self) -> CompressionActivity {
        CompressionActivity::default()
    }

    fn compress_step(&mut self) -> Compression {
        Compression::Unsupported
    }

    fn search(&mut self, _needle: &str) -> Result<(), VtError> {
        Ok(())
    }

    fn search_step(
        &mut self,
        _ticks: u32,
        _viewport: &mut Vec<(ScreenPoint, ScreenPoint)>,
    ) -> Result<SearchStatus, VtError> {
        Ok(SearchStatus::Complete)
    }

    fn search_total(&self) -> usize {
        0
    }

    fn encode_paste(_modes: &VtInputModes, _text: &str, _out: &mut Vec<u8>) {}

    fn encode_focus(_modes: &VtInputModes, _focused: bool, _out: &mut Vec<u8>) {}
}

#[derive(Debug, Default)]
pub struct NullRender {
    seen: Option<u64>,
    changed: bool,
    size: TermSize,
    colors: FrameColors,
    blank: Vec<VtCell>,
}

impl RenderBackend for NullRender {
    type Backend = NullBackend;

    fn new() -> Result<Self, VtError> {
        Ok(Self::default())
    }

    fn begin_update(&mut self, terminal: &NullBackend) -> Result<(), VtError> {
        self.changed |= self.seen != Some(terminal.generation);
        self.seen = Some(terminal.generation);
        self.size = terminal.size;
        self.colors = terminal.colors;
        Ok(())
    }

    fn end_update(&mut self) -> Result<(), VtError> {
        Ok(())
    }

    fn extract<S: FrameSink>(&mut self, sink: &mut S, full: bool) -> Result<bool, VtError> {
        if !(full || self.changed) {
            return Ok(false);
        }
        self.changed = false;
        let TermSize { cols, rows, .. } = self.size;
        sink.begin(cols, rows, &self.colors);
        let blank = self.colors.blank_cell();
        self.blank.clear();
        self.blank.resize(usize::from(cols), blank);
        for y in 0..rows {
            sink.set_row(y, &self.blank, &RowClusters::default());
        }
        sink.set_cursor(VtCursor {
            in_viewport: true,
            visible: true,
            ..VtCursor::default()
        });
        Ok(true)
    }
}

#[derive(Debug, Default)]
pub struct NullKeys;

impl KeyEncoding for NullKeys {
    fn new() -> Result<Self, VtError> {
        Ok(Self)
    }

    fn encode(
        &mut self,
        _modes: &VtInputModes,
        _key: &VtKey<'_>,
        _out: &mut Vec<u8>,
    ) -> Result<bool, VtError> {
        Ok(false)
    }
}

#[derive(Debug, Default)]
pub struct NullMouse;

impl MouseEncoding for NullMouse {
    fn new() -> Result<Self, VtError> {
        Ok(Self)
    }

    fn release_button(&mut self, _button: crate::mouse::MouseButton) {}

    fn encode(
        &mut self,
        _modes: &VtInputModes,
        _size: TermSize,
        _event: &VtMouse,
        _out: &mut Vec<u8>,
    ) -> Result<bool, VtError> {
        Ok(false)
    }
}
