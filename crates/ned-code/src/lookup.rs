// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Explicit lookups can succeed before a server finishes indexing. Give the server a chance to
//! answer, but leave retrying to the user so a late lookup cannot take them away from their work.

use std::future::Future;
use std::sync::Arc;

use ned_base::{ErrorKind, Kinded};
use ned_core::keymap::describe::KeyNames;
use ned_core::prompt::echo;
use ned_core::{AsyncCx, CmdError};
use ned_lsp::progress::CurrentWork;
use ned_lsp::{LspError, ServerHandle};

use crate::attach::lsp_error;

/// An incomplete index calls for a retry. Other lookup failures keep the ordinary xref fallback.
pub(crate) enum LookupError {
    Indexing(String),
    Failed(CmdError),
}

impl From<CmdError> for LookupError {
    fn from(error: CmdError) -> Self {
        Self::Failed(error)
    }
}

impl From<LookupError> for CmdError {
    fn from(error: LookupError) -> Self {
        match error {
            LookupError::Indexing(message) => Self::user(message),
            LookupError::Failed(error) => error,
        }
    }
}

/// An empty reply can be incomplete even if indexing finished while we waited.
pub(crate) async fn lookup<T>(
    core: &AsyncCx,
    server: &ServerHandle,
    subject: &str,
    request: impl Future<Output = Result<T, LspError>>,
    empty: impl FnOnce(&T) -> bool,
) -> Result<T, LookupError> {
    let indexing = || server.current_work().filter(|work| work.indexing);
    let was_indexing = indexing().is_some();
    let answer = if was_indexing {
        wait_for_lookup(core, server.name(), subject, request).await?
    } else {
        request.await
    };
    let missed = match &answer {
        Ok(value) => empty(value),
        Err(err) => err.kind() == ErrorKind::Timeout,
    };
    if missed {
        let now = indexing();
        if was_indexing || now.is_some() {
            return Err(retry(server, now));
        }
    }
    answer.map_err(|err| lsp_error(&err).into())
}

/// Clear only our own message so a newer one survives the wait.
async fn wait_for_lookup<T>(
    core: &AsyncCx,
    server: &str,
    subject: &str,
    request: impl Future<Output = T>,
) -> Result<T, CmdError> {
    let frame = core.invocation().map(|inv| inv.frame);
    let pending = core.update(|cx| {
        let frame = frame?;
        let ed = cx.editor();
        let quit = KeyNames::here(ed).key("keyboard.quit_dwim");
        echo::flash(
            ed,
            frame,
            &format!("Asking {server} for {subject} ({quit} to cancel)"),
        );
        Some((frame, ed.frames.get(frame)?.echo.message.clone()?))
    })?;
    let result = request.await;
    if let Some((frame, message)) = pending {
        core.update(|cx| {
            if let Some(frame) = cx.editor().frames.get_mut(frame)
                && frame
                    .echo
                    .message
                    .as_ref()
                    .is_some_and(|m| Arc::ptr_eq(m, &message))
            {
                frame.echo.message = None;
            }
        })?;
    }
    Ok(result)
}

fn retry(server: &ServerHandle, current: Option<CurrentWork>) -> LookupError {
    let name = server.name();
    let message = match current {
        Some(work) => {
            let percent = work.percentage.map(|p| format!(" ({p}%)")).unwrap_or_default();
            format!("{name} is indexing{percent}: try again when it ends")
        }
        None => format!("{name} was indexing when asked: try again"),
    };
    LookupError::Indexing(message)
}
