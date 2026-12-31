// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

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
        "Search commands, options, keys, faces, modes, the Lua API, guides, examples and keymaps at \
         once. Click a chip or use `\\<picker:help-search>\\[picker.chip_next]` to narrow \
         by kind. `\\<prompt>\\[prompt.submit]` opens the chosen page. With a kind's name as its argument \
         (`commands`, `options`, `guides`, `keymaps`, …) it opens on that kind.",
        Handler::Async(search),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::Internal,
        page::SHOW,
        "In a help page, from its buttons (a related name, a guide's paragraph, `init.lua` or \
         `settings.toml`): show the page of a kind and a name, an option's in the form given.",
        Handler::Async(page::show),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::Internal,
        page::COPY_EXAMPLE,
        "In a help page, from an example's `Copy` button: copy the example's code, as a kill.",
        Handler::Sync(page::copy_example),
    ))?;
    reg.command(CommandDef::anywhere(
        "help.at_point",
        "Show the help of what is at point: the page of a command, option, face, mode, key or Lua \
         function named there (in a Lua or TOML file too), else the diagnostics' messages.",
        Handler::Async(at_point::at_point),
    ))?;
    at_point::install(reg)
}
