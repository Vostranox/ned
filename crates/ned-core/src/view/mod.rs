// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A view has its own selections and layout for a buffer. After an outermost command, each
//! affected tab records its layout from before the first change. Jumps belong to the destination window.

pub mod config;
pub mod display_rule;
pub mod float;
pub mod frame;
pub mod history;
pub mod jumps;
pub mod ops;
pub mod pointer;
pub mod pop;
pub mod rows;
pub mod side;
pub mod tab;
#[allow(
    clippy::module_inception,
    reason = "`View` has a file of its own beside `window`, `frame` and `float`"
)]
pub mod view;
pub mod window;
pub mod wrap;

use std::path::{Path, PathBuf};
use std::rc::Rc;

use ned_base::{BufferId, ViewId};

pub use self::config::WindowConfig;
pub use self::display_rule::{
    BufferMatch, DisplayAction, DisplayParams, DisplayRule, Fit, display_beside_list, display_buffer,
    display_from_list, display_unselected, hide_side, show_side,
};
pub use self::float::{Float, FloatAnchor};
pub use self::frame::Frame;
pub use self::history::WindowHistory;
pub use self::side::{Side, SideWindow};
pub use self::tab::{SideSlot, Tab};
pub use self::view::{Dedication, ScrollPolicy, View, ViewRole, VisibleRange};
pub use self::window::{Axis, WindowTree};
use crate::command::def::CmdError;
use crate::command::dispatch::{CommandEnd, PostInvocationHook};
use crate::cx::Cx;
use crate::editor::Editor;
use crate::registry::{RegisterError, Registrar};

pub const WINDOW_CLOSED: &str = "The window was closed";

/// A preview can temporarily show an ordinary visiting buffer in a window.
pub struct PreviewWindow(pub fn(&Editor, ViewId) -> bool);

pub fn buffer_of(ed: &Editor, view: ViewId) -> Result<BufferId, CmdError> {
    ed.views
        .get(view)
        .map(|v| v.buffer)
        .ok_or_else(|| CmdError::user(WINDOW_CLOSED))
}

/// [`buffer_of`], its pending edits flushed: for a command that reads the buffer's text.
pub fn flushed_buffer_of(ed: &mut Editor, view: ViewId) -> Result<BufferId, CmdError> {
    let b = buffer_of(ed, view)?;
    ed.flush(b);
    Ok(b)
}

/// A command can target a buffer other than the one shown in its window.
pub fn directory_of(ed: &Editor, view: ViewId, buffer: BufferId) -> Option<&Path> {
    let b = ed.buffers.get(buffer)?;
    Some(ed.views.get(view).map_or(b.dir.as_path(), |v| v.directory(b)))
}

/// Empty when the window or buffer is gone.
pub fn buffer_dir(ed: &Editor, view: ViewId) -> PathBuf {
    ed.views
        .get(view)
        .and_then(|v| ed.buffers.get(v.buffer).map(|b| v.directory(b).to_owned()))
        .unwrap_or_default()
}

struct TabHistory;

impl PostInvocationHook for TabHistory {
    fn after(&self, cx: &mut Cx<'_>, _ended: &CommandEnd<'_>) {
        tab::commit_history(cx.editor());
    }
}

/// The mode line installs the pointer sink (`redisplay::modeline::ModeLinePointer`), which passes
/// unhandled events to [`pointer::Pointer`].
pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.post_invocation(Rc::new(TabHistory));
    reg.background("view.sweep", |cx| {
        ops::sweep(cx.editor());
        history::note_visit(cx);
    });
    pointer::install(reg)?;
    side::install(reg)?;
    wrap::install(reg)?;
    ops::install(reg)?;
    jumps::install(reg)
}
