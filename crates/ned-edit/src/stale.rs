// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_base::BufferId;
use ned_core::command::{CmdError, Invocation};
use ned_core::cx::Cx;
use ned_core::edit::EditError;
use ned_core::editor::Editor;

use crate::insert::edit_error;

/// A view can switch buffers while a command waits, invalidating its saved positions.
pub(crate) fn check_view(ed: &Editor, inv: &Invocation) -> Result<(), CmdError> {
    if ned_core::view::buffer_of(ed, inv.view)? != inv.buffer {
        return Err(ned_core::edit::prepared::changed());
    }
    Ok(())
}

/// Check the revision before interpreting any prepared offsets as live protected ranges.
pub(crate) fn apply_user_change(
    cx: &mut Cx<'_>,
    b: BufferId,
    change: ned_text::PreparedChange,
    stale: impl FnOnce() -> CmdError,
) -> Result<(), CmdError> {
    if try_apply_user_change(cx, b, change)? {
        Ok(())
    } else {
        Err(stale())
    }
}

/// Only stale work can be recomputed. A protected range must stop the edit.
pub(crate) fn try_apply_user_change(
    cx: &mut Cx<'_>,
    b: BufferId,
    change: ned_text::PreparedChange,
) -> Result<bool, CmdError> {
    match cx.edit(b).map_err(edit_error)?.apply_prepared(change) {
        Ok(()) => Ok(true),
        Err(EditError::Stale) => Ok(false),
        Err(err) => Err(edit_error(err)),
    }
}
