// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Block selections use display columns. Short lines clamp the corner to the line end.
//! Deactivating the region also clears the block flag.
//! For a zero-width block, `DelSel::Supersede` skips lines too short to reach the column.

use futures_util::future::LocalBoxFuture;
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Initial, Invocation, Prefix,
};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::kill;
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::ops;
use ned_core::select::rect::{RectangleOp, Region};
use ned_core::value::Value;
use ned_core::view::flushed_buffer_of;
use ned_text::RegionState;
use std::sync::Arc;

pub const MARK_SET: &str = "Mark set (rectangle mode)";

pub const ENABLED: &str = "Rectangle-Mark mode enabled in current buffer";

pub const DISABLED: &str = "Rectangle-Mark mode disabled in current buffer";

fn toggle(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let b = flushed_buffer_of(ed, inv.view)?;
    let sels = &ed.views[inv.view].sels;
    let active = sels.region.is_active();
    let on = match inv.prefix {
        Prefix::None => !(sels.rect && active),
        prefix => prefix.numeric() >= 1,
    };
    let primary = *sels.primary();
    if !on {
        ed.views[inv.view].sels.set_rect(false);
        ed.message(DISABLED);
        return Ok(());
    }
    if active {
        ed.views[inv.view].sels.set_rect(true);
        ed.message(ENABLED);
        return Ok(());
    }
    ops::push_mark(ed, b, primary.mark, primary.head);
    let sels = &mut ed.views[inv.view].sels;
    sels.update(|_, s| s.mark = Some(s.head));
    sels.set_region(RegionState::Active);
    sels.set_rect(true);
    ed.message(MARK_SET);
    Ok(())
}

fn edit(core: AsyncCx, inv: Invocation, op: RectangleOp) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { Region::snapshot(&core, &inv)?.apply(&core, &inv, op).await })
}

fn string_rectangle(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let region = Region::snapshot(&core, &inv)?;
        let answer = match args.get(0) {
            Some(value) => value.clone(),
            None => {
                const HISTORY: &str = "string-rectangle";
                let default = core
                    .update(|cx| prompt::history::entries(cx, HISTORY))?
                    .into_iter()
                    .next();
                let label = match &default {
                    Some(text) => format!("String rectangle (default {text}): ").into(),
                    None => Arc::from("String rectangle: "),
                };
                let spec = ArgSpec::Text {
                    prompt: label,
                    history: Some(Arc::from(HISTORY)),
                    initial: Initial::Empty,
                };
                let answer = prompt::ask(&core, Asker::of(&inv), &spec, None).await?;
                match (answer, default) {
                    (ArgValue::Text(text), Some(previous)) if text.is_empty() => ArgValue::Text(previous),
                    (answer, _) => answer,
                }
            }
        };
        let (ArgValue::Text(text) | ArgValue::Value(Value::Str(text))) = answer else {
            return Err(CmdError::user("Expected a rectangle string"));
        };
        if args.get(0).is_none() {
            // `command.repeat` reuses the text, an empty one too, instead of asking again.
            let resolved = Args(std::iter::once(ArgValue::Text(Arc::clone(&text))).collect());
            core.update(|cx| ned_core::command::dispatch::resolved_args(cx.editor(), &inv, resolved))?;
        }
        region.apply(&core, &inv, RectangleOp::String(text)).await
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(
        CommandDef::anywhere(
            "select.rectangle_toggle",
            "Toggle a block selection, whose first edit makes one cursor per line; without an active region, \
         set the mark at point.",
            Handler::Sync(toggle),
        )
        .on_text(),
    )?;
    // A read-only kill still copies the columns before reporting the refusal.
    reg.command(
        CommandDef::anywhere(
            "edit.kill_rectangle",
            "Kill the rectangle between point and mark, keeping its shape for yanking.",
            Handler::Async(|core, inv, _| edit(core, inv, RectangleOp::KillOrCopy)),
        )
        .on_text(),
    )?;
    let writable = CmdFlags::REQUIRES_WRITABLE;
    for (name, doc, handler) in [
        (
            "edit.delete_rectangle",
            "Delete the columns between point and mark on each line.",
            Handler::Async(|core, inv, _| edit(core, inv, RectangleOp::Delete)),
        ),
        (
            "edit.open_rectangle",
            "Shift text right by the width of the rectangle between point and mark.",
            Handler::Async(|core, inv, _| edit(core, inv, RectangleOp::Open)),
        ),
        (
            "edit.clear_rectangle",
            "Blank the columns between point and mark on each line.",
            Handler::Async(|core, inv, _| edit(core, inv, RectangleOp::Clear)),
        ),
    ] {
        reg.command(
            CommandDef::anywhere(name, doc, handler)
                .with_flags(writable)
                .on_text(),
        )?;
    }
    reg.command(
        CommandDef::anywhere(
            "edit.string_rectangle",
            "Replace the rectangle between point and mark with the given string on every line.",
            Handler::Async(string_rectangle),
        )
        .with_flags(writable)
        .on_text(),
    )?;
    reg.command(
        CommandDef::anywhere(
            "edit.copy_rectangle",
            "Copy the rectangle between point and mark, keeping its shape for yanking.",
            Handler::Async(|core, inv, _| Box::pin(async move { kill::copy_rectangle(&core, &inv).await })),
        )
        .on_text(),
    )?;
    Ok(())
}
