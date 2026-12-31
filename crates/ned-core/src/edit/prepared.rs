// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Build bulk changes and their inverses on the CPU pool so the core only swaps ropes.
//! Large yanks pass the parts by reference to keep the copying on the worker.

use ned_base::{BufferId, CancelToken, Prio, Version};
use ned_text::{ChangeSet, PreparedChange, Text};

use super::EditError;
use crate::command::def::CmdError;
use crate::cx::AsyncCx;
use crate::registry::{RegisterError, Registrar};

/// The threshold applies to the total bytes inserted across all cursors.
pub const PASTE_ON_POOL: usize = 64 * 1024;

/// Apply the result in a fresh transaction in the next `update`. Protected ranges are
/// checked at application time.
pub async fn prepare_on_pool(
    core: &AsyncCx,
    b: BufferId,
    base: Version,
    build: impl FnOnce(&Text) -> ChangeSet + Send + 'static,
    cancel: &CancelToken,
) -> Result<PreparedChange, CmdError> {
    try_prepare_on_pool(core, b, base, move |text, _| Ok(build(text)), cancel).await
}

pub async fn try_prepare_on_pool(
    core: &AsyncCx,
    b: BufferId,
    base: Version,
    build: impl FnOnce(&Text, &CancelToken) -> Result<ChangeSet, CmdError> + Send + 'static,
    cancel: &CancelToken,
) -> Result<PreparedChange, CmdError> {
    let text = core
        .read(|r| {
            let buffer = r.editor().buffers.get(b)?;
            (buffer.version() == base).then(|| buffer.text().clone())
        })?
        .ok_or_else(changed)?;
    let pool = &core.services().cpu;
    let change = pool
        .run(Prio::Interactive, cancel.clone(), move |token| {
            let edits = build(&text, token)?;
            if edits.len_before() != text.len() {
                return Err(changed());
            }
            Ok(PreparedChange::from_edits(&text, base, edits))
        })
        .await?;
    // A quit can arrive after the pool's answer.
    cancel.check()?;
    change
}

pub fn changed() -> CmdError {
    CmdError::user("The buffer changed while the edit was prepared")
}

/// Report a stale plan only when a fresh plan could apply.
pub fn refused(err: EditError) -> CmdError {
    err.on_stale(changed)
}

impl EditError {
    pub fn on_stale(self, stale: impl FnOnce() -> CmdError) -> CmdError {
        match self {
            Self::Stale => stale(),
            _ => CmdError::user(self.to_string()),
        }
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
