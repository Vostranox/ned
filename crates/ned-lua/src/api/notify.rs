// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The `desktop` field is accepted and ignored.

use std::sync::Arc;

use mlua::{Function, Lua, Table};
use ned_base::ErrorKind;
use ned_core::prompt::notify::{self, Action, Level, Notification};
use ned_core::registry::{RegisterError, Registrar};

use super::modal::callback;
use super::refuse_unknown;
use crate::error;
use crate::vm::Shared;

const FIELDS: [&str; 4] = ["level", "actions", "desktop", "sticky"];

fn notify(lua: &Lua, (text, opts): (String, Option<Table>)) -> mlua::Result<()> {
    let mut n = Notification::info(&text);
    if let Some(opts) = &opts {
        refuse_unknown(lua, opts, &FIELDS, "ned.notify")?;
        if let Some(level) = opts.get::<Option<String>>("level")? {
            n.level = Level::parse(&level).ok_or_else(|| {
                error::raise(
                    lua,
                    ErrorKind::InvalidArgument,
                    format!("unknown notification level `{level}`"),
                )
            })?;
        }
        if let Some(actions) = opts.get::<Option<Table>>("actions")? {
            n.actions = actions_of(lua, &actions)?;
        }
        n.sticky = opts.get::<Option<bool>>("sticky")?.unwrap_or(false);
    }
    super::update(lua, |cx, _| {
        notify::notify(cx, n);
    })
}

fn actions_of(lua: &Lua, list: &Table) -> mlua::Result<Vec<Action>> {
    let shared = Shared::of(lua)?;
    let mut actions = Vec::new();
    for action in list.sequence_values::<Table>() {
        let action = action?;
        let label: String = action.get("label")?;
        let run = callback(&shared, action.get::<Option<Function>>("run")?)?
            .ok_or_else(|| error::raise(lua, ErrorKind::InvalidArgument, "an action needs `run`"))?;
        actions.push(Action {
            label: Arc::from(label),
            run,
        });
    }
    Ok(actions)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "notify", |vm| {
        vm.set("notify", vm.lua().create_function(notify)?)
    })
}

pub(crate) const STUBS: &str = r#"
fn ned.notify(text: string, opts?: {level?: "info"|"warning"|"error", actions?: table[], sticky?: boolean}) -- Logs and shows it in the echo area (a toast with `notify.toasts`); a sticky one lasts until an action or `notify.dismiss` ends it.
"#;
