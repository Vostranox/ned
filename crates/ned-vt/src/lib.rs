// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Safe bindings to libghostty-vt, with a null backend when `ghostty` is disabled.
//! During rendering, hold the terminal lock only for `begin_update` so PTY output
//! can continue during extraction. Input encoders use [`SharedModes`] without the lock.

pub mod backend;
pub mod effects;
pub mod extract;
#[cfg(feature = "ghostty")]
pub mod focus;
#[cfg(feature = "ghostty")]
mod ghostty;
pub mod gridref;
pub mod keys;
pub mod layout_json;
pub mod modes;
pub mod mouse;
pub mod null;
#[cfg(feature = "ghostty")]
pub mod paste;
pub mod reflow_map;
#[cfg(feature = "ghostty")]
pub mod render_state;
pub mod scrollback;
#[cfg(feature = "ghostty")]
mod search;
#[cfg(feature = "ghostty")]
pub mod terminal;

pub use backend::{
    ColorScheme, DEFAULT_SCROLLBACK_BYTES, KeyEncoding, MouseEncoding, RedrawHint, RenderBackend, Rgb,
    Screen, ScreenPoint, Scroll, Scrollbar, TERM, TermColors, TermConfig, TermSize, TerminalBackend, VtError,
};
pub use effects::{
    CommandBlock, Effects, Notification, Progress, ProgressState, PromptKind, PromptMark, ShellCommand,
    parse_cwd,
};
pub use extract::{CursorShape, FrameColors, FrameSink, RowClusters, VtCell, VtCellFlags, VtCursor, VtFrame};
pub use gridref::GridRefId;
pub use keys::{KeyAction, VtKey, VtMods};
pub use modes::{KittyFlags, MouseFormat, MouseTracking, SharedModes, VtInputModes};
pub use mouse::{MouseAction, MouseButton, VtMouse, WheelRoute};
pub use null::NullBackend;
pub use reflow_map::{Moved, ReflowMap};
#[cfg(feature = "ghostty")]
pub use render_state::VtRenderState;
pub use scrollback::{
    Compression, CompressionActivity, CompressionPacer, PAGE_ROWS, PromptRow, ResizeSlot, RowFacts,
    SearchStatus,
};
#[cfg(feature = "ghostty")]
pub use terminal::VtTerminal;

#[cfg(feature = "ghostty")]
pub type Backend = VtTerminal;

#[cfg(not(feature = "ghostty"))]
pub type Backend = NullBackend;

pub type RenderState = <Backend as TerminalBackend>::Render;

pub type KeyEncoder = <Backend as TerminalBackend>::Keys;

pub type MouseEncoder = <Backend as TerminalBackend>::Mouse;
