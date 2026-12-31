// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use super::task::Tracked;
use crate::registry::{RegisterError, Registrar};

/// The first poll waits until the core loop yields and releases the editor borrow.
pub(crate) fn local(task: Tracked) {
    #[expect(
        clippy::disallowed_methods,
        reason = "the runtime's single LocalSet spawn site; the task is tracked"
    )]
    let handle = tokio::task::spawn_local(task);
    // The task runs detached; its result and its panics are handled inside `Tracked`.
    drop(handle);
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
