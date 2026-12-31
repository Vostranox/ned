// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Synchronous readers see the last materialized text. For a fresh read, materialize
//! off the core and use [`apply`] so anchors map and hooks see every change.
//! The terminal materializer holds the lock for at most one 256-row page at a time.

use std::ops::Range;
use std::sync::Arc;

use ned_base::cpu_pool::Prio;
use ned_base::{BufferId, CancelToken, Version};
use ned_text::{PreparedChange, Text};

use crate::command::CmdError;
use crate::cx::{AsyncCx, Cx};
use crate::edit::commit::commit_buffer;
use crate::edit::{Caps, EditError, Origin};
use crate::registry::{RegisterError, Registrar};

pub trait ExternalText: Send + Sync {
    /// Must increase whenever the external source changes.
    fn content_seq(&self) -> u64;

    /// `None` requests all rows. On cancellation between pieces, return the partial read.
    fn materialize(
        &self,
        base: &Text,
        at: Version,
        rows: Option<Range<u32>>,
        cancel: &CancelToken,
    ) -> PreparedChange;
}

/// Both hooks run on the core around a single change. Neither may edit the text.
pub trait ExternalApplyHook {
    fn before(&self, cx: &mut Cx<'_>, buffer: BufferId);

    fn after(&self, cx: &mut Cx<'_>, buffer: BufferId);
}

/// Retries can reuse unchanged terminal pages.
const ATTEMPTS: usize = 3;

/// If every attempt goes stale, return the last materialized text.
pub async fn materialize(core: &AsyncCx, buffer: BufferId) -> Result<(Text, Version), CmdError> {
    for _ in 0..ATTEMPTS {
        let Some((external, base, at)) = source(core, buffer)? else {
            break;
        };
        let cancel = CancelToken::quit_scoped(&core.services().interrupt.quit);
        let prepared = core
            .services()
            .cpu
            .run(Prio::Interactive, cancel, move |tok| {
                external.materialize(&base, at, None, tok)
            })
            .await
            .map_err(|_| CmdError::Cancelled)?;
        if let Some(done) = core.update(|cx| apply(cx, buffer, prepared))?? {
            return Ok(done);
        }
    }
    current(core, buffer)
}

type Source = Option<(Arc<dyn ExternalText>, Text, Version)>;

fn source(core: &AsyncCx, b: BufferId) -> Result<Source, CmdError> {
    core.read(|r| {
        let buffer = r.editor().buffers.get(b).ok_or_else(gone)?;
        Ok(buffer
            .ext
            .get::<Arc<dyn ExternalText>>()
            .map(|external| (Arc::clone(external), buffer.text().clone(), buffer.version())))
    })?
}

/// A stale change returns `None` after `before` without calling `after`.
/// Pending text edits in the transaction also make a change stale.
pub fn apply(
    cx: &mut Cx<'_>,
    b: BufferId,
    prepared: PreparedChange,
) -> Result<Option<(Text, Version)>, CmdError> {
    let hook = cx.editor().reg.hooks.external_apply.clone();
    if let Some(hook) = &hook {
        hook.before(cx, b);
    }
    cx.editor().external_applies += 1;
    let applied = cx
        .edit_with(b, Origin::Terminal, Caps::WRITABLE | Caps::NO_UNDO)
        .and_then(|mut tx| tx.apply_prepared(prepared));
    cx.editor().external_applies -= 1;
    let applied = match applied {
        Ok(()) => true,
        Err(EditError::Stale) => false,
        Err(err) => return Err(CmdError::user(err.to_string())),
    };
    commit_buffer(cx, b);
    if !applied {
        return Ok(None);
    }
    if let Some(hook) = &hook {
        hook.after(cx, b);
    }
    let buffer = cx.editor().buffers.get(b).ok_or_else(gone)?;
    Ok(Some((buffer.text().clone(), buffer.version())))
}

fn current(core: &AsyncCx, b: BufferId) -> Result<(Text, Version), CmdError> {
    core.read(|r| {
        let buffer = r.editor().buffers.get(b).ok_or_else(gone)?;
        Ok((buffer.text().clone(), buffer.version()))
    })?
}

fn gone() -> CmdError {
    CmdError::user("The buffer was killed")
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
