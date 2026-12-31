// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Commands and steps that unified and side-by-side diffs share while they are edited.

use ned_base::{BufferId, ViewId};
use ned_core::command::Args;
use ned_core::command::StaticPlace;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::view::view::ViewRole;
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Handler, Invocation};
use ned_text::NodeIx;

use crate::diff_edit;

pub(crate) fn saved(n: usize) -> String {
    match n {
        0 => "No changes need to be saved".to_owned(),
        1 => "Saved 1 file".to_owned(),
        n => format!("Saved {n} files"),
    }
}

/// Undo needs a view. A temporary preview preserves the position for the next visit.
pub(crate) fn in_window(
    cx: &mut Cx<'_>,
    b: BufferId,
    f: impl FnOnce(&mut Cx<'_>, ViewId) -> CmdResult,
) -> CmdResult {
    let view = cx.editor().create_view(b, ViewRole::Preview, 0);
    let done = f(cx, view);
    ned_core::view::ops::close_view(cx.editor(), view);
    done
}

/// Restore each buffer's text and modified flag even if another fails. Return the first error.
pub(crate) fn restore(cx: &mut Cx<'_>, origins: &[(BufferId, NodeIx)]) -> CmdResult {
    let mut failed = Ok(());
    for &(b, origin) in origins {
        let ed = cx.editor();
        ed.flush(b);
        let Some(buffer) = ed.buffers.get(b) else {
            continue;
        };
        let restored = if buffer.history().contains(origin) {
            let plan = buffer.history().plan_goto(origin);
            in_window(cx, b, |cx, view| {
                ned_core::edit::commit::apply_undo_plan(cx, view, plan)
            })
        } else {
            Err(CmdError::user(format!(
                "{}'s history no longer reaches where editing started",
                buffer.name()
            )))
        };
        if failed.is_ok() {
            failed = restored;
        }
    }
    failed
}

async fn toggle(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    diff_edit::toggle(&core, &inv).await
}

async fn abort(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    diff_edit::abort(&core, &inv).await
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::at(
        StaticPlace::Modes(&["git-diff", "git-status"]),
        "diff.edit_toggle",
        "In a git diff or the status buffer (`git.status_dwim`): edit the work tree's side of the diff in \
         place; or leave editing, saving what the edits changed.",
        Handler::Async(|core, inv, args| Box::pin(toggle(core, inv, args))),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::States(&["git-diff-edit"]),
        "diff.edit_abort",
        "While editing a diff in place (`diff.edit_toggle`): leave editing, every edit taken back in the \
         files' buffers.",
        Handler::Async(|core, inv, args| Box::pin(abort(core, inv, args))),
    ))?;
    Ok(())
}
