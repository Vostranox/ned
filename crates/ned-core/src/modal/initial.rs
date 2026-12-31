// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! An empty initial-state table disables modal editing. Otherwise check the table before
//! each mode's own default up the parent chain. Skip inherited `plain` so pages can
//! still fall back to guessing from their keys.
//! Ignore modal and transient maps when guessing so the old state can't dictate the new one.

use std::sync::Arc;

use ned_base::{BufferId, CommandId, KeymapId, ModeId, StateId};
use ned_display::Key;
use smallvec::SmallVec;

use super::state::{INSERT, ModalSlot, NORMAL, SPECIAL};
use super::{Cause, transition};
use crate::buffer::BufferKind;
use crate::buffer::lifecycle::{DEFAULT_STATE, PLAIN};
use crate::builtins::MODELESS;
use crate::cx::Cx;
use crate::editor::Editor;
use crate::event::hooks::HookErrors;
use crate::keymap::describe::has_key_matching;
use crate::keymap::layer::{CURSORS_MAP, GLOBAL_MAP, LayerWhen, OVERRIDE_MAP};
use crate::keymap::places::Wanted;
use crate::keymap::resolve::{command_in_maps, command_outside_modal};
use crate::list::grammar::EDIT_MAP;
use crate::mode::def::ancestry;
use crate::registry::{RegisterError, Registrar};

/// An initial `state` for `mode`. Both are names, so a scheme may name a mode a package defines later.
struct Entry {
    id: EntryId,
    mode: Arc<str>,
    state: Arc<str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EntryId(u64);

#[derive(Default)]
struct InitialStates {
    entries: Vec<Entry>,
    next: u64,
}

impl InitialStates {
    fn lookup(&self, ed: &Editor, mode: &str) -> Option<StateId> {
        self.entries
            .iter()
            .rev()
            .filter(|e| *e.mode == *mode)
            .find_map(|e| ed.reg.states.id(&e.state))
    }
}

/// The last live state wins for each name, even for modes that load later.
pub fn rules(ed: &Editor) -> std::collections::BTreeMap<&str, &super::state::StateDef> {
    ed.ext
        .get::<InitialStates>()
        .into_iter()
        .flat_map(|table| &table.entries)
        .filter_map(|e| Some((&*e.mode, ed.reg.states.get(ed.reg.states.id(&e.state)?)?)))
        .collect()
}

/// Existing buffers keep their state until [`reevaluate`] or their next mode change.
pub fn set(reg: &mut Registrar<'_>, mode: &str, state: &str) -> Result<EntryId, RegisterError> {
    if reg.editor().reg.states.id(state).is_none() {
        return Err(RegisterError::Unknown {
            what: "modal state",
            name: Arc::from(state),
        });
    }
    Ok(set_by_name(reg, mode, state))
}

/// Script rules keep their order even if the mode or state is defined later.
pub fn set_by_name(reg: &mut Registrar<'_>, mode: &str, state: &str) -> EntryId {
    let table = reg.editor().ext.get_or_default::<InitialStates>();
    let id = EntryId(table.next);
    table.next += 1;
    table.entries.push(Entry {
        id,
        mode: Arc::from(mode),
        state: Arc::from(state),
    });
    reg.editor().bindings_changed();
    reg.record(move |cx| unset(cx.editor(), id));
    id
}

/// A newly defined state can apply to buffers whose mode was already active.
pub fn uses_state(ed: &Editor, name: &str) -> bool {
    ed.ext.get::<InitialStates>().is_some_and(|t| {
        t.entries
            .iter()
            .any(|e| &*e.state == name && live(ed, &e.mode, name))
    })
}

pub fn live(ed: &Editor, mode: &str, state: &str) -> bool {
    Wanted::MajorMode.exists(ed, mode) && Wanted::State.exists(ed, state)
}

pub fn unset(ed: &mut Editor, id: EntryId) {
    if let Some(table) = ed.ext.get_mut::<InitialStates>() {
        let before = table.entries.len();
        table.entries.retain(|e| e.id != id);
        if table.entries.len() != before {
            ed.bindings_changed();
        }
    }
}

pub fn initial_state(ed: &Editor, buffer: BufferId) -> StateId {
    let (Some(b), Some(table)) = (ed.buffers.get(buffer), table(ed)) else {
        return DEFAULT_STATE;
    };
    if let Some(state) = listed(ed, table, b.major) {
        return state;
    }
    guessed(ed, |key| command_outside_modal(ed, b.id, key))
}

/// Without a buffer, guess from the major and global maps alone.
pub fn mode_initial_state(ed: &Editor, mode: ModeId) -> StateId {
    let Some(table) = table(ed) else {
        return DEFAULT_STATE;
    };
    if let Some(state) = listed(ed, table, mode) {
        return state;
    }
    let mut maps: SmallVec<[KeymapId; 2]> = ed.reg.modes.get(mode).map(|d| d.keymap).into_iter().collect();
    maps.extend(ed.reg.keymaps.id(GLOBAL_MAP));
    guessed(ed, |key| command_in_maps(ed, &maps, key))
}

/// Can a buffer start in normal state or reach it by key? Start at the editing layers, since a
/// detached prefix has no key and a terminal's own toggle enters copy state.
pub(crate) fn normal_configured(ed: &Editor, normal: StateId) -> bool {
    let modes = &ed.reg.modes;
    let live = || modes.iter().filter(|(id, _)| modes.name_of(*id).is_some());
    if table(ed).is_some() && live().any(|(id, mode)| mode.is_major() && mode_initial_state(ed, id) == normal)
    {
        return true;
    }
    let maps = [GLOBAL_MAP, OVERRIDE_MAP, CURSORS_MAP, EDIT_MAP];
    let states = [MODELESS, INSERT, SPECIAL].map(|name| ed.reg.states.id(name));
    let binds = |map| has_key_matching(ed, map, |name| name.starts_with("modal.normal"));
    maps.into_iter()
        .filter_map(|name| ed.reg.keymaps.id(name))
        .any(binds)
        || states
            .into_iter()
            .flatten()
            .filter_map(|id| ed.reg.states.get(id))
            .any(|s| binds(s.keymap))
        || live().any(|(_, mode)| binds(mode.keymap))
        || ed.reg.layers.iter().any(|layer| match layer.when {
            LayerWhen::State(id) if !states.contains(&Some(id)) => false,
            _ => binds(layer.keymap),
        })
}

fn table(ed: &Editor) -> Option<&InitialStates> {
    // A package providing the mode or state can unload independently of the rule.
    ed.ext
        .get::<InitialStates>()
        .filter(|t| t.entries.iter().any(|e| live(ed, &e.mode, &e.state)))
}

fn listed(ed: &Editor, table: &InitialStates, major: ModeId) -> Option<StateId> {
    let modes = &ed.reg.modes;
    for m in ancestry(modes, major) {
        if m == PLAIN && m != major {
            break;
        }
        let def = modes.get(m)?;
        if let Some(state) = modes.name_of(m).and_then(|name| table.lookup(ed, name)) {
            return Some(state);
        }
        if let Some(state) = def.initial_state {
            return Some(state);
        }
    }
    None
}

fn guessed(ed: &Editor, lookup: impl Fn(Key) -> Option<CommandId>) -> StateId {
    let self_inserts = ('a'..='z').any(|c| {
        lookup(Key::char(c))
            .and_then(|id| ed.reg.commands.get(id))
            .is_some_and(|def| def.name.contains("self_insert"))
    });
    let guessed = if self_inserts { NORMAL } else { SPECIAL };
    ed.reg.states.id(guessed).unwrap_or(DEFAULT_STATE)
}

/// Defer `on_enter` until the major mode is set, even if the initial state stays the same.
pub fn assign(ed: &mut Editor, buffer: BufferId) {
    let state = initial_state(ed, buffer);
    let entered = crate::mode::activate::next_activation(ed);
    if let Some(b) = ed.buffers.get_mut(buffer) {
        // The modeless default is already active at creation.
        b.modal = ModalSlot {
            previous: DEFAULT_STATE,
            unentered: state != DEFAULT_STATE,
            entered,
            ..ModalSlot::new(state)
        };
    }
}

/// Prompt and terminal buffers manage their own states.
pub fn reevaluate(cx: &mut Cx<'_>, errors: &HookErrors) {
    let ed = cx.editor();
    let starts: SmallVec<[(BufferId, StateId); 8]> = ed
        .buffers
        .iter()
        .filter(|(_, b)| !matches!(b.kind, BufferKind::Prompt(_) | BufferKind::Terminal(_)))
        .map(|(id, _)| (id, initial_state(ed, id)))
        .collect();
    for (buffer, state) in starts {
        // A previous transition's Rust hook can remove a buffer after the initial states were collected.
        let _ = transition(cx, buffer, state, Cause::Initial, errors.clone(), None);
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
