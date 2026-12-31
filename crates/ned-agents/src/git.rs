// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Ask for the branch, directory and agent before checkout. Check ACP trust in the new worktree.
//! If the user moved on during checkout, start hidden to avoid taking their keystrokes.

use std::path::PathBuf;

use ned_base::{BufferId, SessionId, Version};
use ned_core::command::def::{CmdResult, CommandDef, Handler};
use ned_core::command::invocation::Invocation;
use ned_core::keymap::prefix_arg;
use ned_core::prompt::Asker;
use ned_core::prompt::choice::QuestionOrigin;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_git_ui::worktree::{MadeWorktree, NewWorktree};
use ned_git_ui::{sections, status};
use ned_term::manager::{self, Placement};

use crate::hub::{self, AgentQuestion};
use crate::session::Surface;
use crate::{acp, context, list_buffer};

fn directory(ed: &Editor, id: SessionId) -> Result<PathBuf, CmdError> {
    context::base_of(ed, id).ok_or_else(|| {
        let name = hub::name_of(ed, id).unwrap_or_default();
        CmdError::UserLiteral(format!("{name}: its directory is not known").into())
    })
}

async fn status_command(core: AsyncCx, inv: Invocation) -> CmdResult {
    let id = hub::target(&core, &inv).await?;
    let (dir, place) = core.read(|r| {
        let ed = r.editor();
        Ok::<_, CmdError>((directory(ed, id)?, Place::now(ed)))
    })??;
    let repo = sections::repo(&core, &dir).await?;
    let mut shown = true;
    let wanted = |ed: &mut Editor| {
        shown = !inv.cancel.is_cancelled() && place.undisturbed(ed);
        shown
    };
    let status = status::open_status_if(core.clone(), repo, true, wanted).await?;
    if shown {
        return Ok(());
    }
    inv.cancel.check()?;
    core.update(|cx| {
        let ed = cx.editor();
        let agent = hub::name_of(ed, id).unwrap_or_default();
        let buffer = ed
            .buffers
            .get(status)
            .map_or_else(String::new, |b| b.name().to_string());
        ed.message_literal(format!("→ {agent}: its Git status is in buffer {buffer}"));
    })?;
    Ok(())
}

/// Command ids alone miss API buffer changes and typing in terminals.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Place {
    pub(super) questions: QuestionOrigin,
    typed: u64,
}

#[derive(PartialEq, Eq)]
pub(super) enum Input {
    Buffer(Version),
    Terminal(u64),
    Draft(String),
}

#[derive(PartialEq, Eq)]
pub(super) enum Source {
    AgentList(list_buffer::ListSelection),
    Input(Input, u64, u64),
}

impl Place {
    /// Answers to an agent or trust question advance the command counter. Check the
    /// original window and its input until all questions have been answered.
    pub(super) fn source(ed: &mut Editor, inv: &Invocation) -> Option<Source> {
        ed.flush(inv.buffer);
        let here = Self::now(ed);
        if here.questions.view != Some(inv.view)
            || here.questions.buffer != Some(inv.buffer)
            || prefix_arg::unfinished(ed).is_some()
        {
            return None;
        }
        // Updating a row's age rewrites the list and advances the selection counters.
        let sels = &ed.views.get(inv.view)?.sels;
        if let Some(selection) = list_buffer::selection(ed, inv.buffer, sels) {
            return Some(Source::AgentList(selection));
        }
        // Output maps selections without moving them by hand. Only compare the editable input.
        let input = if let Some(draft) = acp::buffer::prompt(ed, inv.buffer) {
            Input::Draft(draft)
        } else if manager::terminal(ed, inv.buffer).is_some() {
            Input::Terminal(here.typed)
        } else {
            Input::Buffer(ed.buffers.get(inv.buffer)?.version())
        };
        let sels = &ed.views.get(inv.view)?.sels;
        Some(Source::Input(input, sels.generation(), sels.writes()))
    }

    pub(super) fn now(ed: &Editor) -> Place {
        let questions = QuestionOrigin::now(ed);
        let terminal = questions.buffer.and_then(|b| manager::terminal(ed, b));
        Place {
            questions,
            typed: terminal.map_or(0, |t| t.typed_at()),
        }
    }

    pub(super) fn undisturbed(self, ed: &Editor) -> bool {
        self == Self::now(ed) && prefix_arg::unfinished(ed).is_none()
    }
}

async fn new_worktree_command(core: AsyncCx, inv: Invocation) -> CmdResult {
    let (from, here) = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(inv.buffer);
        let from = hub::row_session(ed, inv.view, inv.buffer)?
            .map(|id| directory(ed, id))
            .transpose()?;
        let here = inv.directory(ed);
        Ok::<_, CmdError>((from, here.unwrap_or_default()))
    })??;
    let agents = AgentQuestion::read(
        &core,
        &inv,
        inv.buffer,
        inv.view,
        from.as_deref().unwrap_or(&here),
    );
    let (worktree, agent) = NewWorktree::ask(&core, &inv, from.as_deref(), agents).await?;
    let place = core.read(|r| Place::now(r.editor()))?;
    let (spec, adapter) = agent
        .ask(&core, &inv, worktree.dir().to_path_buf(), None, place)
        .await?;
    let place = core.read(|r| Place::now(r.editor()))?;
    let made = worktree.make(&core, &inv).await?;
    let checkout = worktree.checkout_label();
    let failed = |err| CmdError::UserLiteral(format!("{err}. {checkout}").into());
    let origin = core.update(|cx| {
        place
            .undisturbed(cx.editor())
            .then(|| Place::source(cx.editor(), &inv))
            .flatten()
    })?;
    let connection = if let Some(adapter) = adapter {
        let connection = acp::session::prepare(&core, Asker::of(&inv), adapter, &spec.kind, &spec.cwd)
            .await
            .map_err(failed)?;
        let Some(connection) = connection else {
            core.update(|cx| cx.editor().message_literal(checkout))?;
            return Ok(());
        };
        Some(connection)
    } else {
        None
    };
    let terminal = connection.is_none();
    let buffer = core
        .update(|cx| {
            // Answering a trust question advances the command counter.
            let show = origin.is_some()
                && connection
                    .as_ref()
                    .is_none_or(|ready| ready.place.undisturbed(cx.editor()))
                && Place::source(cx.editor(), &inv) == origin;
            start(cx, &inv, show, &made, spec, connection)
        })?
        .map_err(failed)?;
    if !terminal {
        return Ok(());
    }
    manager::started(&core, buffer).await.map_err(failed)?;
    // The terminal can outlive a failed launch or restart with a different job.
    if let Some(job) =
        core.read(|r| manager::terminal(r.editor(), buffer).and_then(|t| t.job_handle().cloned()))?
    {
        let report = core.clone();
        core.spawn(TaskScope::Detached, "agents.worktree", async move {
            if job.started().await.is_err() {
                let _ = report.update(|cx| cx.editor().message_literal(checkout));
            }
        });
    }
    Ok(())
}

fn start(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    show: bool,
    made: &MadeWorktree,
    mut spec: hub::AgentSpec,
    connection: Option<acp::session::Prepared>,
) -> Result<BufferId, CmdError> {
    if show {
        made.enter(cx.editor(), inv.frame)?;
    } else {
        spec.placement = Placement::Hidden;
    }
    let id = match connection {
        Some(connection) => acp::session::start(cx, spec, connection)?,
        None => hub::start(cx, spec)?,
    };
    let ed = cx.editor();
    let buffer = hub::surface_of(ed, id)
        .and_then(Surface::buffer)
        .ok_or_else(hub::gone)?;
    if !show {
        made.enter_later(ed, buffer)?;
    }
    Ok(buffer)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let commands: [(&str, &str, Handler); 2] = [
        (
            "agents.git_status",
            "Show the Git status of the repository the current agent works in; in the agents list, the agent at point.\n\n\
             If you go on with something else while a slow repository opens, the status stays in its buffer.",
            Handler::Async(|core, inv, _| Box::pin(status_command(core, inv))),
        ),
        (
            "agents.new_worktree",
            "Start an agent in a new Git worktree on a new branch. For agents in `agents.use_acp`, choose the name for a conversation or the terminal row for the agent's own program.\n\n\
             The branch starts at the commit checked out here. In the agents list, the repository and the \
             commit are those of the agent at point. Uncommitted changes and an active region stay behind. \
             A prefix always asks which agent to start. If you go on with something else during a slow \
             checkout, the agent starts in the background. A branch or worktree Git made stays when a later step \
             fails or is stopped, and the message names it.",
            Handler::Async(|core, inv, _| Box::pin(new_worktree_command(core, inv))),
        ),
    ];
    for (name, doc, handler) in commands {
        reg.command(CommandDef::anywhere(name, doc, handler))?;
    }
    Ok(())
}
