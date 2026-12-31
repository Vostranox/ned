// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, StateId, ViewId};
use ned_core::buffer::BufferFlags;
use ned_core::command::{Args, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Invocation, StaticPlace};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::editor::Editor;
use ned_core::keymap::{Keep, KeyCtx, Predicate, Transient, push_transient};
use ned_core::kill;
use ned_core::modal::normal_toggle::Toggled;
use ned_core::modal::{self, StateKind, state};
use ned_core::mode::HELP_PAGE;
use ned_core::prompt::buffer::{YES_NO_MAP, local_map};
use ned_core::prompt::keys::KEY_MAP;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::{SelCx, ops, rect, run_each};

use crate::insert::edit_error;
use crate::motion::{Landing, clusters, move_heads, per_selection, text_of};

fn named(cx: &mut Cx<'_>, name: &str) -> Result<StateId, CmdError> {
    state::named(cx.editor(), name).ok_or_else(|| CmdError::user(format!("No {name} state")))
}

/// The insert session uses its starting position for the inactive mark if point moves.
fn enter(cx: &mut Cx<'_>, buffer: BufferId, name: &str) -> CmdResult {
    let id = named(cx, name)?;
    modal::enter(cx, buffer, id).map_err(|e| CmdError::user(e.to_string()))
}

pub(crate) fn in_command_state(ed: &Editor, buffer: BufferId) -> bool {
    modal::current(ed, buffer)
        .and_then(|id| ed.reg.states.get(id))
        .is_some_and(|state| state.kind == StateKind::Command)
}

fn insert(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    // In a file, even on a read-only comparison row, the next key must be treated as text.
    if let Some(b) = ed.buffers.get(inv.buffer)
        && b.flags.contains(BufferFlags::READ_ONLY)
        && (Some(b.major) == ed.reg.modes.id(HELP_PAGE) || ed.messages.buffer == Some(inv.buffer))
        && in_command_state(ed, inv.buffer)
    {
        return Err(CmdError::user(ned_core::files::marks::refusal(ed, inv.buffer)));
    }
    if !ops::block_edge(ed, inv.view) {
        ops::deactivate(ed, inv.view);
    }
    enter(cx, inv.buffer, state::INSERT)
}

/// Advances each head within its line before the insert session records the primary cursor's position.
fn append(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    move_heads(cx, inv, |m, sel| {
        let end = m.line_from(sel.head, 1).end;
        sel.goal = None;
        Landing::At(m.text.grapheme_next(sel.head).min(end))
    })?;
    ops::deactivate(cx.editor(), inv.view);
    enter(cx, inv.buffer, state::INSERT)
}

/// Only regions go on the kill ring. Cursors without one delete the next character.
fn insert_replace(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let action = core.update(|cx| {
            let ed = cx.editor();
            ed.flush(inv.buffer);
            region_kill(ed, inv.view)
        })?;
        match action {
            RegionKill::Rectangle => {
                rect::Region::snapshot(&core, &inv)?
                    .apply(&core, &inv, rect::RectangleOp::KillToEdge)
                    .await?;
            }
            RegionKill::Kill => kill::kill(&core, &inv).await?,
            RegionKill::KillAndDelete { backward } => {
                core.update(|cx| kill_or_delete_next(cx, &inv, backward))??;
            }
            RegionKill::None => core.update(|cx| run_each(cx, &inv, delete_next))??,
        }
        core.update(|cx| enter(cx, inv.buffer, state::INSERT))?
    })
}

enum RegionKill {
    None,
    Rectangle,
    Kill,
    KillAndDelete {
        /// Whether the primary region runs backward, so the kill prepends when appending.
        backward: bool,
    },
}

fn region_kill(ed: &Editor, view: ViewId) -> RegionKill {
    if !crate::mark::has_active_region(ed, view) {
        return RegionKill::None;
    }
    let Some(sels) = ed.views.get(view).map(|v| &v.sels) else {
        return RegionKill::None;
    };
    let bare = |s: &ned_text::Selection| s.range().is_none_or(|r| r.is_empty());
    if sels.rect {
        return RegionKill::Rectangle;
    }
    if !sels.as_slice().iter().any(bare) {
        return RegionKill::Kill;
    }
    let primary = sels.primary();
    RegionKill::KillAndDelete {
        backward: primary.mark.is_some_and(|m| primary.head < m),
    }
}

fn kill_or_delete_next(cx: &mut Cx<'_>, inv: &Invocation, backward: bool) -> CmdResult {
    kill::kill_each(cx, inv, backward, |s| match s.selection().range() {
        Some(range) if !range.is_empty() => Ok(Some(range)),
        _ => delete_next(s).map(|_| None),
    })
}

fn delete_next(s: &mut SelCx<'_, '_>) -> Result<(), CmdError> {
    let head = s.selection().head;
    let next = {
        let Some(text) = text_of(s) else {
            return Ok(());
        };
        clusters(&text, head, 1, 0)
    };
    match next {
        (next, true) => s.delete(head..next).map(drop).map_err(edit_error),
        (_, false) => Ok(()),
    }
}

fn insert_exit(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    enter(cx, inv.buffer, state::NORMAL)
}

fn normal_toggle(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let note = match modal::normal_toggle::toggle(cx, inv.buffer)? {
        Toggled::On | Toggled::Off(_) => return Ok(()),
        Toggled::Instead { state, why } => {
            let name = cx.editor().reg.states.get(state).map(|d| Arc::clone(&d.name));
            format!("{why}: {} state instead", name.unwrap_or_default())
        }
        Toggled::Stayed(why) => why.to_string(),
    };
    cx.editor().message(note);
    Ok(())
}

const NORMAL_MAP: &str = "normal";

fn normal_once(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let keymap = cx
        .editor()
        .reg
        .keymaps
        .id(NORMAL_MAP)
        .ok_or_else(|| CmdError::user("No normal state keymap"))?;
    let map = push_transient(
        cx,
        Transient {
            keymap,
            keep: Keep::OneShot,
            timeout: None,
            on_exit: None,
            echo: None,
        },
    );
    ned_core::command::kbd_macro::record_prefix_map(cx.editor(), inv, map);
    Ok(())
}

/// Single-key prompts need their own maps to handle the insert-exit key.
fn leaves_insert(ctx: &KeyCtx<'_>) -> bool {
    let ed = ctx.editor();
    let local = local_map(ed, ctx.buffer()).and_then(|map| ed.reg.keymaps.name_of(map));
    !local.is_some_and(|name| [YES_NO_MAP, KEY_MAP].contains(&&**name))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(
        CommandDef::anywhere(
            "modal.insert",
            "Drop the region, the cursors staying (a block selection's: one per line at its left edge), and enter \
             insert state.",
            Handler::Sync(insert),
        )
        .on_text(),
    )?;
    reg.command(per_selection(
        CommandDef::anywhere(
            "modal.append",
            "Advance one grapheme within the line at each cursor and enter insert state.",
            Handler::Sync(append),
        )
        .with_flags(CmdFlags::REQUIRES_WRITABLE),
    ))?;
    reg.command(per_selection(
        CommandDef::anywhere(
            "modal.insert_replace",
            "Kill the active region (else delete the character after every cursor) and enter insert state.",
            Handler::Async(insert_replace),
        )
        .with_flags(CmdFlags::REQUIRES_WRITABLE),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::States(&["insert"]),
        "modal.insert_exit",
        "In insert state (`modal.insert`): return to normal state.",
        Handler::Sync(insert_exit),
    ))?;
    reg.command(CommandDef::anywhere(
        "modal.normal_once",
        "Run the next key sequence as normal state binds it (\\[modal.normal_once] KEY).",
        Handler::Sync(normal_once),
    ))?;
    reg.command(
        CommandDef::anywhere(
            "modal.normal_toggle",
            "Turn normal state on, or off again: back to the state it was turned on from, else the buffer's \
             own state.",
            Handler::Sync(normal_toggle),
        )
        .on_text(),
    )?;
    ned_core::keymap::map::define_predicate(
        reg,
        "modal.in_insert",
        Predicate::Key(|ctx| {
            ctx.state()
                .is_some_and(|id| Some(id) == state::named(ctx.editor(), state::INSERT))
        }),
    )?;
    ned_core::keymap::map::define_predicate(reg, "modal.leaves_insert", Predicate::Key(leaves_insert))
}
