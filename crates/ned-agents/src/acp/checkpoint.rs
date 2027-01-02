// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! An adapter can write directly to disk as soon as it receives a prompt.

use std::sync::Arc;

use ned_base::{CancelToken, SessionId};
use ned_core::redisplay::modeline::WorkerActivity;
use ned_core::runtime::TaskScope;
use ned_core::{Cx, Editor};

use super::prompt::{self, Queued};
use super::session::{self, Phase};
use crate::{claude::hooks, context, hub};

pub(super) struct Pending {
    cancel: CancelToken,
    activity: WorkerActivity,
}

pub(super) fn pending(ed: &Editor, id: SessionId) -> Option<&Queued> {
    let turn = hub::acp_ref(ed, id)?.turn.as_ref()?;
    turn.preparing.as_ref()?;
    turn.undelivered.as_ref()
}

pub(super) fn pending_mut<'a>(
    ed: &'a mut Editor,
    id: SessionId,
    cancel: &CancelToken,
) -> Option<&'a mut Queued> {
    let turn = hub::acp_link(ed, id)?.turn.as_mut()?;
    turn.preparing.as_ref().filter(|p| p.cancel.same(cancel))?;
    turn.undelivered.as_mut()
}

/// Reserve this turn while Git works. One further prompt can still wait behind it.
pub(super) fn start(cx: &mut Cx<'_>, id: SessionId, next: Queued) {
    let label = session::label_of(cx.editor(), id);
    let notice = format!("{label}: taking a checkpoint");
    let activity = WorkerActivity::begin(cx, notice, Some("agents.cancel"));
    let ed = cx.editor();
    let Some(link) = hub::acp_link(ed, id) else { return };
    let cancel = link.questions.child();
    let needs_links = !link
        .started
        .as_ref()
        .is_some_and(|s| s.capabilities.prompt_capabilities.image)
        && next.attached.iter().any(|a| !a.images.is_empty());
    let text = Arc::clone(&next.text);
    let turn = link.turn.get_or_insert_default();
    turn.undelivered = Some(next);
    turn.preparing = Some(Pending {
        cancel: cancel.clone(),
        activity,
    });
    hub::begin_prompt(ed, id, cancel.clone());
    let cwd = context::base_of(ed, id);
    session::report_turn(cx, id);
    cx.spawn(TaskScope::Detached, "agents.acp_checkpoint", move |core| {
        Box::pin(async move {
            if needs_links && let Err(err) = super::images::restore_links(&core, id, &cancel).await {
                let _ = core.update(|cx| {
                    if !cancel.is_cancelled() {
                        session::failed(cx, id, &label, err.to_string());
                    }
                });
                return;
            }
            let capture = hooks::take_checkpoint(&core, Some(id), cwd.as_deref(), &text, cancel.clone());
            if let Err(err) = capture.await
                && !cancel.is_cancelled()
            {
                tracing::warn!(target: "ned_agents", "taking the turn checkpoint failed: {err}");
            }
            let _ = core.update(|cx| {
                let ed = cx.editor();
                if cancel.is_cancelled() || hub::was_killed(ed, id) {
                    return;
                }
                if let Some(link) = hub::acp_link(ed, id).filter(|link| link.phase == Phase::Ready)
                    && let Some(turn) = &mut link.turn
                    && let Some(pending) = turn.preparing.take_if(|p| p.cancel.same(&cancel))
                {
                    pending.activity.clear(cx.editor());
                    prompt::release(cx, id);
                }
            });
        })
    });
}

/// A stopped capture or refused submission has no turn-end event.
pub(super) fn withdraw(cx: &mut Cx<'_>, id: SessionId) -> Option<Queued> {
    let link = hub::acp_link(cx.editor(), id)?;
    let turn = link.turn.take_if(|turn| turn.undelivered.is_some())?;
    if let Some(pending) = turn.preparing {
        pending.cancel.cancel();
        pending.activity.clear(cx.editor());
    }
    turn.undelivered
}
