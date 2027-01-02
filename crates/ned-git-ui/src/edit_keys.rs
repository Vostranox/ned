// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Commands and steps that unified and side-by-side diffs share while they are edited.

use ned_base::{BufferId, ViewId};
use ned_core::command::Args;
use ned_core::command::StaticPlace;
use ned_core::files::save::EditedFile;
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
pub(crate) fn restore(cx: &mut Cx<'_>, origins: &[(EditedFile, NodeIx)]) -> CmdResult {
    let mut failed = Ok(());
    for (file, origin) in origins {
        let origin = *origin;
        let b = file.buffer;
        let ed = cx.editor();
        ed.flush(b);
        let Some(buffer) = ed.buffers.get(b) else {
            continue;
        };
        // The list can take several turns to close after the initial abort check.
        let restored = if !file.at_commit(buffer) {
            Err(CmdError::user(format!(
                "{} changed while leaving the diff. Its edits are still in the buffer",
                buffer.name()
            )))
        } else if buffer.history().contains(origin) {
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
        "In a Git diff or status buffer (`git.status_dwim`), edit working tree lines in place. \
         Edits also change the files' buffers. Run again to save the edited files and leave, \
         or use `diff.edit_abort` to undo the edits.",
        Handler::Async(|core, inv, args| Box::pin(toggle(core, inv, args))),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::States(&["git-diff-edit"]),
        "diff.edit_abort",
        "Undo edits made with `diff.edit_toggle` in the files' buffers and leave diff editing. \
         If a file buffer has changed independently, Ned refuses to overwrite those changes.",
        Handler::Async(|core, inv, args| Box::pin(abort(core, inv, args))),
    ))?;
    Ok(())
}
