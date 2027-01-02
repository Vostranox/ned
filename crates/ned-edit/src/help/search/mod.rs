// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Build the index where the invoking window's keymaps are available.
//! The completer matches and ranks entries as the input changes.

mod at_point;
pub(crate) mod guides;
mod index;
pub(crate) mod lua_api;
pub(crate) mod page;

use futures_util::future::LocalBoxFuture;
use ned_core::AsyncCx;
use ned_core::command::{ArgValue, Args, CmdError, CmdResult, CommandDef, Handler, Invocation, StaticPlace};
use ned_core::help::{self, HelpKind};
use ned_core::prompt::Asker;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;

pub const SEARCH: &str = "help.search";

fn search(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let first = match args.get(0) {
            Some(ArgValue::Text(kind) | ArgValue::Value(Value::Str(kind))) => Some(
                HelpKind::of_plural(kind).ok_or_else(|| CmdError::user(format!("No kind of help {kind}")))?,
            ),
            _ => None,
        };
        let view = inv.view;
        let choose = core
            .read(|r| help::search_chooser(r.editor()))?
            .ok_or_else(|| CmdError::user("The help search has no picker"))?;
        // The picker opens on the requested kind alone; a key change reads the whole index again.
        let refresh: help::SearchBuilder = std::rc::Rc::new(move |core| {
            let looks = core.update(|cx| index::face_looks(cx.editor())).ok()?;
            core.read(|r| index::build(r, core, view, None, &looks)).ok()
        });
        core.update(|cx| {
            let index = load_index(cx, view, first);
            help::offer_search(cx.editor(), index, refresh, load_index);
        })?;
        let target = choose(core.clone(), Asker::of(&inv)).await?;
        if target.name.is_empty() {
            return Err(CmdError::user("Nothing was chosen"));
        }
        page::show_target(&core, view, target).await
    })
}

fn load_index(
    cx: &mut ned_core::Cx<'_>,
    view: ned_base::ViewId,
    kind: Option<HelpKind>,
) -> help::SearchIndex {
    let looks = if kind.is_none_or(|k| k == HelpKind::Face) {
        index::face_looks(cx.editor())
    } else {
        Default::default()
    };
    let core = cx.core();
    index::build(&cx.reader(), &core, view, kind, &looks)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::anywhere(
        SEARCH,
        "Search Help for commands, options, keys, faces, modes, Lua functions, guides, examples and keymaps.\n\n\
         Click a category or use `\\<picker:help-search>\\[picker.chip_next]` to narrow the results. \
         Press `\\<prompt>\\[prompt.submit]` to open a page.\n\n\
         Pass a category name such as `commands`, `options` or `guides` to start in that category.",
        Handler::Async(search),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::Internal,
        page::SHOW,
        "Follow a Help link to a topic, a guide excerpt or an option example in Lua or TOML.",
        Handler::Async(page::show),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::Internal,
        page::COPY_EXAMPLE,
        "Copy the example to the kill ring. Paste it with `\\[edit.yank]`.",
        Handler::Sync(page::copy_example),
    ))?;
    reg.command(CommandDef::anywhere(
        "help.at_point",
        "Look up the name at point or show diagnostics there.\n\n\
         Help recognises command, option, face, mode, key and Lua function names, \
         including those in Lua and TOML files.",
        Handler::Async(at_point::at_point),
    ))?;
    at_point::install(reg)
}
