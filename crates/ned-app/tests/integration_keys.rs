// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

mod common;

use ned_core::editor::Editor;
use ned_core::menu::settings::{self, Row};
use ned_core::value::Value;

fn menu_option(ed: &Editor, option: &str, value: Option<&str>) -> Result<(), String> {
    let def = ed
        .reg
        .options
        .id(option)
        .and_then(|id| ned_core::option::def::live(ed, id))
        .ok_or_else(|| format!("{option} is no option"))?;
    if def.doc.trim().is_empty() {
        return Err(format!("{option} has no documentation"));
    }
    match value {
        Some(value) if !def.ty.accepts(&Value::from(value)) => Err(format!("{option} takes no {value:?}")),
        _ => Ok(()),
    }
}

#[test]
fn every_settings_menu_row_is_an_option_init_lua_sets_a_menu_or_a_command() {
    let mut h = common::harness();
    let (mut options, mut problems) = h
        .core()
        .read(|r| {
            let ed = r.editor();
            let (mut options, mut problems) = (Vec::new(), Vec::new());
            for menu in settings::menus(ed) {
                for row in menu.rows() {
                    let found = match row {
                        Row::Option { option, .. } => menu_option(ed, option, None),
                        Row::Choice { option, value, .. } => menu_option(ed, option, Some(value)),
                        Row::Menu { menu, .. } => settings::find(ed, menu)
                            .map(drop)
                            .ok_or_else(|| format!("{menu} is no settings menu")),
                        Row::Command { command, .. } => ed
                            .reg
                            .commands
                            .id(command)
                            .map(drop)
                            .ok_or_else(|| format!("{command} is no command")),
                    };
                    match found {
                        Ok(()) => options.extend(row.option_name().map(str::to_owned)),
                        Err(err) => problems.push(format!("{} `{}`: {err}", menu.name, row.key())),
                    }
                }
            }
            (options, problems)
        })
        .expect("free");
    options.sort();
    options.dedup();
    for option in options {
        let source = format!("ned.opt.{option} = ned.opt.{option}");
        let set = common::eval_lua(&mut h, "init.lua", source);
        if let Err(err) = set {
            problems.push(format!("init.lua does not set {option}: {err}"));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn every_option_a_user_flips_often_has_a_settings_row_or_a_reason() {
    let h = common::harness();
    let missing = h
        .core()
        .read(|r| ned_edit::settings::unlisted(r.editor()))
        .expect("free");
    assert!(
        missing.is_empty(),
        "give each a row in runtime/lua/ned/keys/settings.lua (its namespace's page) or a reason in \
         ned_edit::settings::UNLISTED: {missing:?}"
    );
}
