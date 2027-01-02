// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Undo continues the chain after undo or redo. After other commands it undoes the undos.
//! Whole-buffer undo treats a multi-cursor edit as one step.
//! Restore all recorded cursors only if the cursor count still matches.

use ned_core::command::{Args, CmdFlags, CmdResult, CommandDef, Handler, Invocation, Prefix};
use ned_core::cx::Cx;
use ned_core::edit::commit;
use ned_core::registry::{RegisterError, Registrar};

/// A raw prefix requests region undo, so only a numeric prefix changes the step count.
fn steps(prefix: Prefix) -> usize {
    match prefix {
        Prefix::Number(n) => usize::try_from(n.max(1)).unwrap_or(1),
        Prefix::None | Prefix::Universal(_) | Prefix::Minus => 1,
    }
}

fn chained(cx: &mut Cx<'_>, inv: &Invocation) -> bool {
    inv.last
        .and_then(|last| cx.editor().reg.commands.get(last))
        .is_some_and(|d| d.flags.contains(CmdFlags::UNDO))
}

fn undo(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let chained = chained(cx, inv);
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let target = ed.views.get_mut(inv.view).and_then(|v| {
        // A raw prefix also allows inactive marks. Otherwise the user must have
        // selected the region after the edit.
        let selected = v.sels.region.is_active() && !v.placeholder_selected() && !v.kept_selection();
        if !selected && !matches!(inv.prefix, Prefix::Universal(_)) {
            return None;
        }
        let primary = v.sels.primary_index();
        // An empty region walks the whole history. Use it only if no cursor selected text.
        let (cursor, range) = ned_core::select::ops::nonempty_region(&v.sels)
            .or_else(|| v.sels.primary().range().map(|r| (primary, r)))?;
        // Region undo keeps the mapped primary head and mark.
        v.sels.set_primary(cursor);
        Some((range, primary))
    });
    let Some((range, primary)) = target else {
        return commit::undo(cx, inv.view, steps(inv.prefix), chained);
    };
    commit::undo_region(cx, inv.view, range, steps(inv.prefix), chained).inspect_err(|_| {
        if let Some(v) = cx.editor().views.get_mut(inv.view) {
            v.sels.set_primary(primary);
        }
    })
}

fn undo_buffer(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    commit::undo_buffer(cx, inv.view)
}

/// For `undo.redo`, a single `prefix.universal` counts as 4.
fn redo(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let n = usize::try_from(inv.prefix.numeric().max(1)).unwrap_or(1);
    commit::redo(cx, inv.view, n)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let flags = CmdFlags::UNDO | CmdFlags::REQUIRES_WRITABLE;
    reg.command(
        CommandDef::anywhere(
            "undo.buffer",
            "Undo the most recent edit to the whole buffer and restore its selections.",
            Handler::Sync(undo_buffer),
        )
        .with_flags(flags | CmdFlags::KEEP_SELECTION)
        .on_text(),
    )?;
    reg.command(
        CommandDef::anywhere(
            "undo.redo_buffer",
            "Redo the last whole-buffer undo and restore its selections.",
            Handler::Sync(|cx, inv, _| commit::redo_buffer(cx, inv.view)),
        )
        .with_flags(flags | CmdFlags::KEEP_SELECTION)
        .on_text(),
    )?;
    reg.command(
        CommandDef::anywhere(
            "undo.undo",
            "Undo the last change, or N changes. Select a region after editing to undo within it. Repeat to undo further.\n\n\
             With several cursors, undo uses the primary cursor's region. If that cursor selected no text, \
             undo uses the first nonempty region in buffer order.",
            Handler::Sync(undo),
        )
        .with_flags(flags)
        .on_text(),
    )?;
    reg.command(
        CommandDef::anywhere(
            "undo.redo",
            "Redo the changes the last undos reverted (N of them).",
            Handler::Sync(redo),
        )
        .with_flags(flags)
        .on_text(),
    )?;
    Ok(())
}
