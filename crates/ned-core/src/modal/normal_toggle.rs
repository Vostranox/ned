// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The normal toggle remembers its return state across intervening transitions.
//! Modes may substitute their own normal state or refuse a return, as terminals do after exit.

use std::sync::Arc;

use ned_base::{BufferId, StateId};

use super::initial::initial_state;
use super::state::{INSERT, NORMAL};
use super::{ModalError, enter};
use crate::buffer::BufferKind;
use crate::cx::Cx;
use crate::editor::Editor;
use crate::mode::def::ancestry;
use crate::registry::Registrar;

pub type Refusal = fn(&Editor, BufferId, StateId) -> Option<Arc<str>>;

#[derive(Clone, Copy, Debug)]
pub struct Rule {
    pub normal: StateId,
    pub refuses: Refusal,
}

struct Entry {
    id: u64,
    mode: Arc<str>,
    rule: Rule,
}

#[derive(Default)]
struct Rules {
    entries: Vec<Entry>,
    next: u64,
}

/// Derived modes inherit this rule. The named mode may be defined later.
pub fn set_rule(reg: &mut Registrar<'_>, mode: &str, rule: Rule) {
    let rules = reg.editor().ext.get_or_default::<Rules>();
    let id = rules.next;
    rules.next += 1;
    rules.entries.push(Entry {
        id,
        mode: Arc::from(mode),
        rule,
    });
    reg.record(move |cx| {
        if let Some(rules) = cx.editor().ext.get_mut::<Rules>() {
            rules.entries.retain(|e| e.id != id);
        }
    });
}

fn rule_of(ed: &Editor, buffer: BufferId) -> Option<Rule> {
    let rules = ed.ext.get::<Rules>()?;
    let major = ed.buffers.get(buffer)?.major;
    ancestry(&ed.reg.modes, major).into_iter().find_map(|m| {
        let name = &ed.reg.modes.get(m)?.name;
        rules
            .entries
            .iter()
            .rev()
            .find(|e| e.mode == *name)
            .map(|e| e.rule)
    })
}

/// Looks up `state` by name because removing and redefining a state on config reload gives it a new id.
fn resolve(ed: &Editor, buffer: BufferId, state: StateId, rule: Option<Rule>) -> Result<StateId, Arc<str>> {
    let name = ed.reg.states.get(state).map(|d| Arc::clone(&d.name));
    let Some(now) = name.as_deref().and_then(|n| ed.reg.states.id(n)) else {
        let name = name.as_deref().unwrap_or("such");
        return Err(Arc::from(format!("No {name} state any more")));
    };
    rule.and_then(|r| (r.refuses)(ed, buffer, now))
        .map_or(Ok(now), Err)
}

fn own_state(ed: &Editor, buffer: BufferId) -> StateId {
    ed.buffers
        .get(buffer)
        .filter(|b| matches!(b.kind, BufferKind::Prompt(_)))
        .and_then(|_| ed.reg.states.id(INSERT))
        .unwrap_or_else(|| initial_state(ed, buffer))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Toggled {
    On,
    Off(StateId),
    /// The initial state replaced an unavailable return state.
    Instead {
        state: StateId,
        why: Arc<str>,
    },
    Stayed(Arc<str>),
}

pub fn toggle(cx: &mut Cx<'_>, buffer: BufferId) -> Result<Toggled, ModalError> {
    let ed = cx.editor();
    let current = ed.buffers.get(buffer).ok_or(ModalError::NoBuffer)?.modal;
    let plain = ed.reg.states.id(NORMAL);
    let rule = rule_of(ed, buffer);
    let normal = rule
        .map(|r| r.normal)
        .or(plain)
        .ok_or_else(|| ModalError::UnknownState(Arc::from(NORMAL)))?;
    let is_normal = |s: StateId| s == normal || Some(s) == plain;
    if !is_normal(current.state) {
        remember(ed, buffer, Some(current.state));
        enter(cx, buffer, normal)?;
        return Ok(Toggled::On);
    }
    remember(ed, buffer, None);
    let refused = match current.remembered.map(|back| resolve(ed, buffer, back, rule)) {
        Some(Ok(back)) => {
            enter(cx, buffer, back)?;
            return Ok(Toggled::Off(back));
        }
        Some(Err(why)) => Some(why),
        None => None,
    };
    let own = own_state(ed, buffer);
    if is_normal(own) {
        let why = refused.unwrap_or_else(|| Arc::from("Already in normal state"));
        return Ok(Toggled::Stayed(why));
    }
    let own = match resolve(ed, buffer, own, rule) {
        Ok(resolved) => resolved,
        Err(why) => return Ok(Toggled::Stayed(why)),
    };
    enter(cx, buffer, own)?;
    Ok(match refused {
        Some(why) => Toggled::Instead { state: own, why },
        None => Toggled::Off(own),
    })
}

fn remember(ed: &mut Editor, buffer: BufferId, state: Option<StateId>) {
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.modal.remembered = state;
    }
}
