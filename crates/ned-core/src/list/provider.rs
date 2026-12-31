// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Each refresh cancels its predecessor. Tag renders with `SectionPatch::with_generation`
//! so late results can't overwrite a newer refresh.

use std::future::Future;

use futures_util::future::{Either, select};
use ned_base::{BufferId, CancelToken, Generation};

use super::editable;
use crate::buffer::provider::Refresh;
use crate::command::def::{CmdError, CmdResult};
use crate::cx::AsyncCx;
use crate::editor::Editor;
use crate::registry::{RegisterError, Registrar};
use crate::runtime::gate::InterruptOffer;

#[derive(Debug, Default)]
struct Refreshing {
    generation: Generation,
    cancel: Option<CancelToken>,
}

impl Drop for Refreshing {
    fn drop(&mut self) {
        if let Some(reading) = &self.cancel {
            reading.cancel();
        }
    }
}

pub fn begin(ed: &mut Editor, buf: BufferId) -> Option<(Generation, CancelToken)> {
    let state = ed.buffers.get_mut(buf)?.ext.get_or_default::<Refreshing>();
    if let Some(running) = state.cancel.take() {
        running.cancel();
    }
    state.generation = state.generation.next();
    let token = CancelToken::detached();
    state.cancel = Some(token.clone());
    Some((state.generation, token))
}

pub fn end(ed: &mut Editor, buf: BufferId, generation: Generation) {
    if let Some(state) = ed
        .buffers
        .get_mut(buf)
        .and_then(|b| b.ext.get_mut::<Refreshing>())
        .filter(|s| s.generation == generation)
    {
        state.cancel = None;
    }
}

pub fn current(ed: &Editor, buf: BufferId) -> Option<Generation> {
    ed.buffers.get(buf)?.ext.get::<Refreshing>().map(|s| s.generation)
}

pub fn is_current(ed: &Editor, buf: BufferId, generation: Generation) -> bool {
    current(ed, buf) == Some(generation)
}

/// Pass this to the CPU pool so a superseded refresh can skip queued work.
pub fn token(ed: &Editor, buf: BufferId, generation: Generation) -> Option<CancelToken> {
    let state = ed.buffers.get(buf)?.ext.get::<Refreshing>()?;
    state.cancel.clone().filter(|_| state.generation == generation)
}

type Interrupted = Box<dyn FnOnce(&mut crate::Cx<'_>) + Send>;

/// Dropping an unfinished read settles partial results only if its generation is still current.
pub struct Reading {
    sender: crate::runtime::CoreSender,
    buffer: BufferId,
    generation: Generation,
    interrupted: Option<Interrupted>,
    _interrupt: Option<InterruptOffer>,
}

impl Reading {
    pub fn start(
        cx: &mut crate::Cx<'_>,
        buffer: BufferId,
        generation: Generation,
        label: &str,
        interrupted: impl FnOnce(&mut crate::Cx<'_>) + Send + 'static,
    ) -> Self {
        use crate::redisplay::modeline::{Span, set_running_process};
        set_running_process(cx.editor(), buffer, vec![Span::new(label, &[])]);
        Self {
            sender: cx.services().core.clone(),
            buffer,
            generation,
            interrupted: Some(Box::new(interrupted)),
            _interrupt: None,
        }
    }

    /// Keep accepting interrupts after the command goes into the background.
    #[must_use]
    pub fn stopped_by_interrupt(mut self, cx: &mut crate::Cx<'_>) -> Self {
        self._interrupt = Some(InterruptOffer::here(cx.runtime()));
        self
    }

    pub fn finish(mut self) {
        self.interrupted = None;
    }
}

impl Drop for Reading {
    fn drop(&mut self) {
        let (buf, gen_id, interrupted) = (self.buffer, self.generation, self.interrupted.take());
        self.sender.apply("list.reading", move |cx| {
            if is_current(cx.editor(), buf, gen_id) {
                crate::redisplay::modeline::set_process(cx.editor(), buf, Vec::new());
                if let Some(settle) = interrupted {
                    settle(cx);
                }
            }
        });
    }
}

/// A newer refresh drops `work` without error. Quitting the command also cancels the worker token.
pub async fn run<F, Fut>(core: &AsyncCx, buf: BufferId, work: F) -> CmdResult
where
    F: FnOnce(Generation) -> Fut,
    Fut: Future<Output = CmdResult>,
{
    let Some((generation, token)) = core.update(|cx| begin(cx.editor(), buf))? else {
        return Err(CmdError::user("The buffer was killed"));
    };
    let quit = core.invocation().map(|inv| inv.cancel);
    let work = Box::pin(work(generation));
    let stopped = Box::pin(async move {
        let quit_requested = match quit {
            Some(quit) => matches!(
                select(Box::pin(token.cancelled()), Box::pin(quit.cancelled())).await,
                Either::Right(_)
            ),
            None => {
                token.cancelled().await;
                false
            }
        };
        token.cancel();
        quit_requested
    });
    let result = match select(stopped, work).await {
        Either::Left((true, _)) => Err(CmdError::Cancelled),
        Either::Left((false, _)) => Ok(()),
        Either::Right((result, _)) => result,
    };
    core.update(|cx| end(cx.editor(), buf, generation))?;
    result
}

/// While editing, user refreshes fail and automatic refreshes wait for the session to end.
pub async fn refresh(core: &AsyncCx, buf: BufferId, why: Refresh) -> CmdResult {
    let (provider, editing) = core.update(|cx| {
        let ed = cx.editor();
        let provider = ed.buffers.get(buf).and_then(|b| b.provider.clone());
        let editing = why != Refresh::User && provider.is_some() && editable::defer_refresh(ed, buf, why);
        (provider, editing || editable::is_editing(ed, buf))
    })?;
    let Some(provider) = provider else {
        return Err(CmdError::user("This buffer cannot be refreshed"));
    };
    if editing {
        return match why {
            Refresh::User => Err(CmdError::user(
                "Commit (\\<list-edit>\\[list.edit_commit]) or abort (\\[list.edit_abort]) the edits first",
            )),
            _ => Ok(()),
        };
    }
    let task_core = core.clone();
    run(core, buf, move |_| provider.refresh(task_core, buf, why)).await
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
