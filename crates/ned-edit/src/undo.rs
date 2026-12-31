// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Undo continues the chain after undo or redo. After other commands it undoes the undos.
//! Whole-buffer undo treats a multi-cursor edit as one step.
//! Restore all recorded cursors only if the cursor count still matches.

use std::ops::Range;

use ned_base::Pos;
use ned_core::command::{Args, CmdFlags, CmdResult, CommandDef, Handler, Invocation, Prefix};
use ned_core::cx::Cx;
use ned_core::edit::commit;
use ned_core::registry::{RegisterError, Registrar};
use ned_text::Selection;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Scope {
    Region(Range<Pos>),
    Buffer,
}

/// Even an empty active region counts. A raw prefix uses the mark even when the region is inactive.
fn scope(primary: &Selection, shown: bool, prefix: Prefix) -> Scope {
    let asked = shown || matches!(prefix, Prefix::Universal(_));
    match primary.range() {
        Some(region) if asked => Scope::Region(region),
        _ => Scope::Buffer,
    }
}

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
    let scope = ed.views.get(inv.view).map_or(Scope::Buffer, |v| {
        // Only a selection the user made after the edit requests selective undo.
        let selected = v.sels.region.is_active() && !v.placeholder_selected() && !v.kept_selection();
        scope(v.sels.primary(), selected, inv.prefix)
    });
    match scope {
        Scope::Buffer => commit::undo(cx, inv.view, steps(inv.prefix), chained),
        Scope::Region(r) => commit::undo_region(cx, inv.view, r, steps(inv.prefix), chained),
    }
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
            "Undo the last change, or N changes. Select a region after editing to undo within it. Repeat to undo further.",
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
