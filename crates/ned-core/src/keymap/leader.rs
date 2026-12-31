// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `runtime/lua/ned/layouts/init.lua` rebinds the leader when these options change.
//! Both shipped schemes set `keys.leader_alt` even though the option defaults to `None`.

use std::sync::Arc;

use ned_base::{KeymapId, UnitId};
use ned_display::{KeySeq, parse_keys};

use super::{Binding, describe, map, source};
use crate::command::CmdError;
use crate::cx::Cx;
use crate::editor::Editor;
use crate::modal::state::{NORMAL, SPECIAL};
use crate::registry::{OwnerClass, RegisterError, Registrar};
use crate::value::Value;

crate::declare_options! {
    /// The key that opens the key scheme's leader map in the states of `keys.leader_states`.
    pub LEADER: Arc<str> = "keys.leader", default Arc::from("SPC"), scopes GLOBAL, flags PERSIST,
        apply check_leader;
    /// The states that use `keys.leader`. By default it works in normal and special states,
    /// including prompts in normal state.
    pub LEADER_STATES: Vec<Arc<str>> = "keys.leader_states",
        default vec![Arc::from(NORMAL), Arc::from(SPECIAL)], scopes GLOBAL, flags PERSIST,
        apply check_states;
    /// The alternate key sequence for the leader in global and prompt maps. Leave unset to omit it.
    pub LEADER_ALT: Option<Arc<str>> = "keys.leader_alt", default None, scopes GLOBAL, flags PERSIST,
        apply check_leader;
}

/// A leader is typed input. Even a word like `[t]` represents a sequence of keys here.
pub fn parse(keys: &str) -> Result<KeySeq, CmdError> {
    match parse_keys(keys) {
        Ok(seq) if !seq.keys().is_empty() => Ok(seq),
        _ => Err(CmdError::user(format!("{keys:?} is not a key sequence"))),
    }
}

struct TerminalLeader {
    unit: UnitId,
    class: OwnerClass,
    place: String,
    keys: String,
    target: KeymapId,
    bound: Option<map::Bound>,
}

/// The first key belongs to the program whenever the whole group is empty.
pub fn terminal(
    reg: &mut Registrar<'_>,
    place: String,
    keys: String,
    target: KeymapId,
) -> impl Fn(&mut Cx<'_>) + 'static + use<> {
    let unit = reg.unit();
    let class = reg.class();
    let remove = move |cx: &mut Cx<'_>| {
        let ed = cx.editor();
        if ed
            .ext
            .get::<TerminalLeader>()
            .is_some_and(|leader| leader.unit == unit)
            && let Some(leader) = ed.ext.remove::<TerminalLeader>()
            && let Some(bound) = leader.bound
        {
            map::unbind(ed, &bound);
        }
    };
    reg.record(remove);
    reg.editor().ext.insert(TerminalLeader {
        unit,
        class,
        place,
        keys,
        target,
        bound: None,
    });
    refresh_terminal(reg.editor());
    remove
}

pub(crate) fn refresh_terminal(ed: &mut Editor) {
    let Some(leader) = ed.ext.get::<TerminalLeader>() else {
        return;
    };
    if !ed.units.is_open(leader.unit)
        || leader.bound.is_some() == describe::has_key_matching(ed, leader.target, |_| true)
    {
        return;
    }
    // Binding and unbinding also invalidate terminal routing.
    let Some(mut leader) = ed.ext.remove::<TerminalLeader>() else {
        return;
    };
    if let Some(bound) = leader.bound.take() {
        map::unbind(ed, &bound);
    } else {
        let mut reg = Registrar::new(ed, leader.unit, leader.class);
        match map::bind(
            &mut reg,
            &leader.place,
            &leader.keys,
            Binding::Prefix(leader.target),
        ) {
            Ok(bound) => {
                source::note(
                    ed,
                    &bound,
                    source::Origin {
                        file: LEADER_ALT.name.into(),
                        line: 0,
                    },
                );
                leader.bound = Some(bound);
            }
            Err(err) => ed.message(format!("{}: {err}", LEADER_ALT.name)),
        }
    }
    ed.ext.insert(leader);
}

fn check_leader(_cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    match args.first() {
        None | Some(Value::Nil) => Ok(Value::Nil),
        Some(value) => parse(value.as_str().unwrap_or_default()).map(|_| Value::Nil),
    }
}

fn check_states(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::List(states)) = args.first() else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    let unknown: Vec<&str> = states
        .iter()
        .filter_map(Value::as_str)
        .filter(|name| crate::modal::state::named(ed, name).is_none())
        .collect();
    if unknown.is_empty() {
        Ok(Value::Nil)
    } else {
        Err(CmdError::user(format!("No modal state {}", unknown.join(", "))))
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}
