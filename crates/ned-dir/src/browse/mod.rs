// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

pub mod collapse;
pub mod export;
pub mod find;
pub mod layout;
pub mod narrow;
pub mod yank;

use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_core::command::{Args, CmdResult, Invocation, StaticPlace};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError};

use crate::buffer::{self, Spot, entry_at, here, place_after_render, rerender, state_mut};

fn layout_toggle(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { core.update(|cx| layout::toggle(cx, inv.view))? })
}

fn details_toggle(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| {
            let (buf, at) = here(cx, &inv)?;
            let key = entry_at(cx.editor(), buf, at).map(|(_, t)| Arc::clone(&t.entry.key));
            if let Some(key) = key {
                // The spot belongs to the toggled render, which moves every name.
                place_after_render(cx.editor(), inv.view, buf, Spot::Entry(key));
            }
            let d = state_mut(cx.editor(), buf).ok_or_else(buffer::not_listing)?;
            d.details = !d.details;
            rerender(cx, buf);
            Ok::<_, CmdError>(())
        })?
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    buffer::define(
        reg,
        StaticPlace::Modes(&["dir"]),
        &[
            (
                "dir.layout_toggle",
                "In a directory listing (`dir.open`): toggle the 3-pane layout: the parent directory, the listing and a \
                 preview that follows point.",
                layout_toggle,
            ),
            (
                "dir.details_toggle",
                "In a directory listing (`dir.open`): show or hide the details of the listing's files.",
                details_toggle,
            ),
        ],
    )?;
    collapse::install(reg)?;
    narrow::install(reg)?;
    find::install(reg)?;
    yank::install(reg)?;
    export::install(reg)
}
