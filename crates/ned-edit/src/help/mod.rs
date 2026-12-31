// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

mod annotate;
pub mod apropos;
pub mod describe;
pub(crate) mod example;
pub mod examples;
pub mod guide;
pub mod lua_ls;
pub mod pages;
pub(crate) mod reflow;
pub(crate) mod rows;
pub mod search;

use ned_core::command::{Args, CmdError, CmdResult, CommandDef, Handler, Invocation, Prefix, StaticPlace};
use ned_core::cx::Cx;
use ned_core::editor::Editor;
use ned_core::help::HelpKind;
use ned_core::keymap::Binding;
use ned_core::keymap::describe as describe_map;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;
use ned_core::view::{DisplayAction, DisplayParams, display_buffer};

use self::pages::Writer;

pub const HELP_MAP: &str = "help-prefix";

fn help_page(cx: &mut Cx<'_>) -> pages::Page {
    let ed = cx.editor();
    let mut w = Writer::default();
    let mut keys = pages::key_names(ed, None);
    match prefixes(ed).as_slice() {
        [] => w.line("Help: type one of these keys after the help prefix."),
        prefixes => w.line(&format!(
            "Help: type one of these keys after the help prefix ({}).",
            prefixes.join(" or ")
        )),
    };
    w.blank();
    let mut entries = ed
        .reg
        .keymaps
        .id(HELP_MAP)
        .map(|map| describe_map::bindings(ed, map))
        .unwrap_or_default();
    // Put every unfiltered search key first, keeping the suffixes in key order.
    entries.sort_by_key(|e| {
        !matches!(&e.binding, Binding::Command(call)
        if *call.name == *search::SEARCH && call.args.is_none())
    });
    for entry in entries {
        let Binding::Command(call) = &entry.binding else {
            continue;
        };
        let doc = ed
            .reg
            .commands
            .id(&call.name)
            .and_then(|id| ed.reg.commands.get(id))
            .map_or_else(String::new, |def| {
                keys.substitute(def.doc.lines().next().unwrap_or("")).into_owned()
            });
        let args: Vec<String> = call
            .args
            .iter()
            .flat_map(|args| args.iter())
            .map(|arg| match arg {
                Value::Str(text) => text.to_string(),
                arg => pages::value_text(arg),
            })
            .collect();
        let summary = match args.as_slice() {
            [kind] if *call.name == *search::SEARCH => HelpKind::of_plural(kind).map_or_else(
                || doc.to_owned(),
                |kind| format!("Search the {}.", searched(kind)),
            ),
            _ => doc,
        };
        let command = std::iter::once(call.name.to_string())
            .chain(args)
            .collect::<Vec<_>>()
            .join(" ");
        let key = entry.at.to_string();
        w.line(&format!("{key:<7} {command:<26} {summary}"));
    }
    w.page("help")
}

fn prefixes(ed: &Editor) -> Vec<String> {
    let Some(help) = ed.reg.keymaps.id(HELP_MAP) else {
        return Vec::new();
    };
    let mut found: Vec<String> = ["global-override", "global"]
        .iter()
        .filter_map(|name| ed.reg.keymaps.id(name))
        .flat_map(|map| describe_map::bindings(ed, map))
        .filter(|e| matches!(e.binding, Binding::Prefix(map) if map == help))
        .map(|e| e.at.to_string())
        .collect();
    let mut seen = std::collections::HashSet::new();
    found.retain(|s| seen.insert(s.clone()));
    found
}

fn searched(kind: HelpKind) -> String {
    match kind {
        HelpKind::Function => "Lua API".to_owned(),
        kind => kind.plural().to_lowercase(),
    }
}

fn help(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    let page = help_page(cx);
    pages::show(cx, page)
}

fn quit(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let Some(buf) = ed.buffers.find(pages::KIND, pages::BUFFER) else {
        return Ok(());
    };
    let views: Vec<_> = ed
        .views
        .iter()
        .filter(|(_, v)| v.buffer == buf)
        .map(|(id, _)| id)
        .collect();
    let bury = inv.prefix != Prefix::None;
    for view in views {
        ned_core::view::ops::quit_window(cx, view, bury).map_err(|e| CmdError::user(e.to_string()))?;
    }
    Ok(())
}

fn show_messages(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    let buf = cx
        .editor()
        .messages
        .buffer
        .ok_or_else(|| CmdError::user("No Messages buffer"))?;
    let shown = display_buffer(cx, buf, DisplayAction::BottomPopup, DisplayParams::POPUP)
        .ok_or_else(|| CmdError::user("No window can show Messages"))?;
    ned_core::prompt::messages::show_newest(cx.editor(), shown);
    Ok(())
}

fn about(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    let mut w = Writer::default();
    w.line(ned_platform::VERSION_LINE);
    w.blank().line("A modal, Lua-programmable editor.");
    let license = pages::key_names(cx.editor(), None).key("help.license");
    w.line(&format!(
        "It is free software under the GNU General Public License, version 3 or later ({license})."
    ));
    pages::show(cx, w.page("about"))
}

fn version(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    cx.editor().message(ned_platform::VERSION_LINE);
    Ok(())
}

fn license(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    let mut w = Writer::default();
    w.line(&format!(
        "{} is free software: you can redistribute it and/or modify it under the terms of the GNU",
        ned_platform::PRODUCT_NAME
    ));
    w.line("General Public License as published by the Free Software Foundation, either version 3 of the");
    w.line("License, or (at your option) any later version (SPDX: GPL-3.0-or-later).");
    w.blank();
    w.line(&format!(
        "{} is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without even",
        ned_platform::PRODUCT_NAME
    ));
    w.line(
        "the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. The full text is in",
    );
    w.line("the LICENSE file of its sources and at <https://www.gnu.org/licenses/>.");
    pages::show(cx, w.page("license"))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let commands = [
        (
            "help.help",
            "Show the help keys and what they describe.",
            Handler::Sync(help),
        ),
        ("help.quit", "Quit the help window.", Handler::Sync(quit)),
        (
            "messages.show",
            "Show the Messages log.",
            Handler::Sync(show_messages),
        ),
        (
            "help.about",
            "Show the editor version and licence.",
            Handler::Sync(about),
        ),
        (
            "help.license",
            "Show the editor licence and warranty information.",
            Handler::Sync(license),
        ),
        (
            "help.version",
            "Print the version of ned in the echo area. It stays in Messages (`messages.show`), where it can \
             be copied. In Lua, `ned.version` is the version number.",
            Handler::Sync(version),
        ),
    ];
    for (name, doc, handler) in commands {
        reg.command(CommandDef::anywhere(name, doc, handler))?;
    }
    reg.command(CommandDef::at(
        StaticPlace::States(&["message-log-override"]),
        "messages.copy",
        "In the Messages log (`messages.show`): copy the region, or else the full message at point.",
        Handler::Sync(ned_core::prompt::messages::copy_at_point),
    ))?;
    // The map's keys and its prefix keys are in `runtime/lua/ned/keys/help.lua`.
    reg.keymap(HELP_MAP);
    Ok(())
}
