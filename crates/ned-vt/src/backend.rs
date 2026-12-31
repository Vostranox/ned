// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::ops::Range;

use ned_base::{ErrorKind, Kinded};

use crate::effects::Effects;
use crate::extract::FrameSink;
use crate::gridref::GridRefId;
use crate::keys::VtKey;
use crate::modes::VtInputModes;
use crate::mouse::VtMouse;
use crate::reflow_map::ReflowMap;
use crate::scrollback::{Compression, CompressionActivity, RowFacts, SearchStatus};

/// The terminfo entry the engine emulates (XTGETTCAP answers from it); terminal children get it as `TERM`.
pub const TERM: &str = "xterm-256color";

/// 144 MiB holds about 100,000 rows at 160 columns, counted uncompressed.
/// A byte cap lets libghostty reuse pruned pages. A line cap forces reallocation.
pub const DEFAULT_SCROLLBACK_BYTES: usize = 144 << 20;

/// Grid dimensions in cells, cell dimensions in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TermSize {
    pub cols: u16,
    pub rows: u16,
    pub cell_width: u32,
    pub cell_height: u32,
}

impl TermSize {
    pub fn new(cols: u16, rows: u16, cell_width: u32, cell_height: u32) -> Self {
        Self {
            cols: cols.max(1),
            rows: rows.max(1),
            cell_width: cell_width.max(1),
            cell_height: cell_height.max(1),
        }
    }

    pub fn width_px(&self) -> u32 {
        u32::from(self.cols).saturating_mul(self.cell_width)
    }

    pub fn height_px(&self) -> u32 {
        u32::from(self.rows).saturating_mul(self.cell_height)
    }
}

impl Default for TermSize {
    fn default() -> Self {
        Self::new(80, 24, 8, 20)
    }
}

/// An sRGB colour.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }
}

/// `None` keeps the engine's default for drawing and OSC colour queries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TermColors {
    pub foreground: Option<Rgb>,
    pub background: Option<Rgb>,
    pub cursor: Option<Rgb>,
    pub palette: Option<Box<[Rgb; 256]>>,
}

/// `CSI ? 996 n` queries the scheme. In `CSI ? 997 ; Ps n` replies, 1 means dark and 2 means light.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ColorScheme {
    Light,
    Dark,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TermConfig {
    pub size: TermSize,
    /// The scrollback cap in bytes (`terminal.scrollback_bytes`); 0 keeps no scrollback.
    pub scrollback_bytes: usize,
    pub colors: TermColors,
    /// The colour scheme reported, or none (the query is ignored).
    pub color_scheme: Option<ColorScheme>,
    /// The XTVERSION reply (`CSI > q`); Claude Code turns synchronized output on only when one comes.
    pub xtversion: Box<str>,
}

impl Default for TermConfig {
    fn default() -> Self {
        Self {
            size: TermSize::default(),
            scrollback_bytes: DEFAULT_SCROLLBACK_BYTES,
            colors: TermColors::default(),
            color_scheme: Some(ColorScheme::Dark),
            xtversion: concat!("ned ", env!("CARGO_PKG_VERSION")).into(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Screen {
    #[default]
    Primary,
    /// The alternate screen has no scrollback.
    Alternate,
}

impl Screen {
    #[cfg(feature = "ghostty")]
    pub(crate) fn other(self) -> Screen {
        match self {
            Screen::Primary => Screen::Alternate,
            Screen::Alternate => Screen::Primary,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Scroll {
    Top,
    Bottom,
    /// By rows; negative scrolls into history.
    Delta(isize),
    /// So that the screen row (0 = oldest) is at the top.
    Row(u32),
}

/// Where the viewport is, in rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Scrollbar {
    /// Rows in the scrollback and the screen.
    pub total: u64,
    /// The first viewport row.
    pub offset: u64,
    pub len: u64,
}

impl Scrollbar {
    pub fn offset_from_bottom(&self) -> u64 {
        self.total.saturating_sub(self.offset + self.len)
    }
}

/// A cell in screen coordinates: rows count from the oldest scrollback row. Valid until the next
/// feed, resize or prune; track it ([`TerminalBackend::track`]) to follow the text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScreenPoint {
    pub row: u32,
    pub col: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum VtError {
    #[error("libghostty-vt is out of memory")]
    OutOfMemory,
    #[error("libghostty-vt refused an argument")]
    InvalidValue,
    #[error("no such value in the terminal")]
    NoValue,
    #[error("libghostty-vt failed with code {0}")]
    Code(i32),
    #[error("unreadable libghostty-vt cell layout: {0}")]
    Layout(String),
}

impl Kinded for VtError {
    fn kind(&self) -> ErrorKind {
        match self {
            VtError::OutOfMemory => ErrorKind::TooLarge,
            VtError::InvalidValue => ErrorKind::InvalidArgument,
            VtError::NoValue => ErrorKind::NotFound,
            VtError::Code(_) | VtError::Layout(_) => ErrorKind::Internal,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RedrawHint {
    /// Whether the last screen change starts a repaint (a whole erase or cursor home). A slice
    /// containing only attributes or a partial escape sequence leaves the previous decision in place.
    pub repaint: Option<bool>,
    /// The slice began a synchronized update, possibly ending an older one in the same slice.
    pub sync_begin: bool,
}

/// Hold the terminal's fair mutex for instance methods.
pub trait TerminalBackend: Send + Sized + 'static {
    type Render: RenderBackend<Backend = Self>;
    type Keys: KeyEncoding;
    type Mouse: MouseEncoding;

    const NAME: &'static str;

    fn new(config: &TermConfig) -> Result<Self, VtError>;

    /// Callbacks only record effects, preserving reply order. Limit each feed to 16 KiB
    /// so a waiting UI frame gets the lock soon.
    fn feed(&mut self, bytes: &[u8], effects: &mut Effects) -> RedrawHint;

    /// Skip unchanged sizes because a resize ends synchronized output and triggers a redraw.
    /// Reflow can hold the lock for tens of milliseconds. The UI uses `try_lock`
    /// and keeps the last frame while a worker resizes.
    /// Mode 2048 sends the new size through `effects.replies`.
    fn resize(&mut self, size: TermSize, effects: &mut Effects) -> Result<(), VtError>;

    /// Map the active screen, including scrollback. Tracking must not affect reflow.
    /// Tracked cells on trimmed blank rows move to the start of the last row.
    /// Use [`resize`](Self::resize) if the map is unused. Mapping costs time and memory per row.
    fn resize_mapped(&mut self, size: TermSize, effects: &mut Effects) -> Result<ReflowMap, VtError>;

    fn size(&self) -> TermSize;

    fn input_modes(&self) -> VtInputModes;

    /// Whether the program still owes part of a synchronized update. After a resize resets
    /// [`VtInputModes::sync_output`], wait for the program to end an update or clear the screen.
    fn update_open(&self) -> bool {
        self.input_modes().sync_output
    }

    fn set_colors(&mut self, colors: &TermColors) -> Result<(), VtError>;

    /// Programs subscribed with mode 2031 get changes through `effects.replies`.
    fn set_color_scheme(&mut self, scheme: Option<ColorScheme>, effects: &mut Effects);

    /// Lowering the cap can discard the oldest rows.
    fn set_scrollback_bytes(&mut self, bytes: usize) -> Result<(), VtError>;

    /// A full reset (RIS); the configured defaults (mode 2027, colours, limits) stay.
    fn reset(&mut self);

    fn screen(&self) -> Screen;

    /// OSC 133 C ends the prompt even if the cursor stays on its row.
    fn cursor_at_prompt(&self) -> bool;

    /// The current prompt and input rows, excluding output even for shells without a C mark.
    fn shell_prompt_rows(&self) -> Option<Range<u32>> {
        None
    }

    /// The editable input's tracked start, while the shell is reading a line.
    fn shell_input(&self) -> Option<ScreenPoint> {
        None
    }

    /// The client sent input. Remember its start if the last prompt supplied A but omitted B.
    fn observe_shell_input(&mut self) {}

    /// The last command, or the command containing a primary-screen point.
    fn command_block(&self, _point: Option<ScreenPoint>) -> Option<crate::CommandBlock> {
        None
    }

    fn numbered_command(&self, _number: u64) -> Option<crate::CommandBlock> {
        None
    }

    /// Commands with prompts or output in these rows, including silent commands, in screen order.
    fn command_blocks(&self, _rows: Range<u32>) -> Vec<crate::CommandBlock> {
        Vec::new()
    }

    /// Most recently executed shell command, including after its rows have scrolled away.
    fn last_shell_command(&self) -> Option<crate::ShellCommand> {
        None
    }

    fn title(&self) -> String;

    fn cursor(&self) -> ScreenPoint;

    fn scroll_viewport(&mut self, scroll: Scroll);

    fn scrollbar(&self) -> Scrollbar;

    /// Append plain text from at most one storage page per lock hold. Resume at `rows.start`
    /// plus the returned row count. Pruning can cause [`VtError::NoValue`].
    /// Each row ends in `\n` unless `unwrap` joins soft wraps. A read may stop before a
    /// wrapped line or leave a long line unterminated for the next read to continue.
    fn read_plain_rows(&self, rows: Range<u32>, unwrap: bool, out: &mut String) -> Result<u32, VtError>;

    /// Appends a half-open range of cells from one row, preserving wide characters.
    fn read_cells(&self, _start: ScreenPoint, _end_col: u16, _out: &mut String) -> Result<(), VtError> {
        Err(VtError::NoValue)
    }

    fn row_facts(&self, row: u32) -> Result<RowFacts, VtError>;

    /// Same page limits as [`read_plain_rows`](Self::read_plain_rows), ignoring wraps.
    /// Returns the number of rows appended.
    fn read_row_facts(&self, rows: Range<u32>, out: &mut Vec<RowFacts>) -> Result<u32, VtError>;

    /// Appends the OSC 8 hyperlink URI of a cell to `out`; `false` when the cell has none.
    fn hyperlink_at(&self, point: ScreenPoint, out: &mut String) -> Result<bool, VtError>;

    /// Both ends of the OSC 133 output range are inclusive.
    fn select_output(&self, point: ScreenPoint) -> Option<(ScreenPoint, ScreenPoint)>;

    /// Tracks the cell at `point` through new output, reflow and pruning (copy-mode selections).
    fn track(&mut self, point: ScreenPoint) -> Result<GridRefId, VtError>;

    /// `None` while the owning screen is inactive, or after pruning or untracking.
    fn resolve(&self, id: GridRefId) -> Option<ScreenPoint>;

    fn untrack(&mut self, id: GridRefId);

    /// Include reads that may have restored compressed pages.
    fn compression_activity(&self) -> CompressionActivity;

    /// Compresses scrollback pages that left the viewport, a bounded step at a time.
    fn compress_step(&mut self) -> Compression;

    /// Literal, ASCII case-insensitive. An empty needle ends the search.
    /// Repeating the needle preserves matches.
    fn search(&mut self, needle: &str) -> Result<(), VtError>;

    /// Append inclusive ranges on the viewport's pages, valid until the terminal changes.
    /// More ticks hold the lock longer. Without a search, return [`SearchStatus::Complete`].
    fn search_step(
        &mut self,
        ticks: u32,
        viewport: &mut Vec<(ScreenPoint, ScreenPoint)>,
    ) -> Result<SearchStatus, VtError>;

    fn search_total(&self) -> usize;

    /// Neutralize control characters that could end a bracketed paste.
    fn encode_paste(modes: &VtInputModes, text: &str, out: &mut Vec<u8>);

    fn encode_focus(modes: &VtInputModes, focused: bool, out: &mut Vec<u8>);
}

/// Share one render state across views. An update consumes the terminal's dirty flags,
/// so switching render states forces a full extraction.
pub trait RenderBackend: Send + Sized + 'static {
    type Backend: TerminalBackend<Render = Self>;

    fn new() -> Result<Self, VtError>;

    /// Snapshot changes and clear dirty flags under the terminal lock.
    fn begin_update(&mut self, terminal: &Self::Backend) -> Result<(), VtError>;

    /// Finish the update outside the lock.
    fn end_update(&mut self) -> Result<(), VtError>;

    /// Return `false` without calling the sink if nothing changed. On error, leave the sink
    /// untouched and refresh every row next time if any dirty flags were consumed.
    fn extract<S: FrameSink>(&mut self, sink: &mut S, full: bool) -> Result<bool, VtError>;
}

pub trait KeyEncoding: Send + Sized {
    fn new() -> Result<Self, VtError>;

    /// Return `false` if the key sends no bytes.
    fn encode(&mut self, modes: &VtInputModes, key: &VtKey<'_>, out: &mut Vec<u8>) -> Result<bool, VtError>;
}

pub trait MouseEncoding: Send + Sized {
    fn new() -> Result<Self, VtError>;

    /// Forgets a button released outside the grid, without sending a report.
    fn release_button(&mut self, button: crate::mouse::MouseButton);

    /// Return `false` if the program does not track this event.
    fn encode(
        &mut self,
        modes: &VtInputModes,
        size: TermSize,
        event: &VtMouse,
        out: &mut Vec<u8>,
    ) -> Result<bool, VtError>;
}
