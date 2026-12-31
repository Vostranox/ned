// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Modal state definitions stack by registration. Removing the top layer restores the
//! one below. Mode-line notes are separate so they survive redefinition.

use std::collections::HashMap;
use std::sync::Arc;

use ned_base::{FaceId, KeymapId, StateId, UnitId};
pub use ned_display::CursorShape;
use smallvec::SmallVec;

use crate::buffer::Buffer;
use crate::editor::Editor;
use crate::face::{self, FaceSpec, Weight};
use crate::keymap::places::{self, Holder};
use crate::registry::{RegisterError, Registrar, too_many};
use crate::value::Callback;

pub const NORMAL: &str = "normal";
pub const INSERT: &str = "insert";
pub const SPECIAL: &str = "special";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StateKind {
    Command,
    Insert,
    /// The program receives all keys except those reserved by the passthrough map.
    Passthrough,
}

#[derive(Clone, Debug)]
pub struct StateDef {
    pub id: StateId,
    pub name: Arc<str>,
    /// Where its keys are, usually called like the state.
    pub place: Arc<str>,
    pub keymap: KeymapId,
    pub kind: StateKind,
    pub cursor: Option<CursorShape>,
    pub indicator: Option<(char, FaceId)>,
    pub ime: bool,
    /// Runs on entering, with the buffer and the state left.
    pub on_enter: Option<Callback>,
    /// Runs on leaving (after the new state is set), with the buffer and the state entered.
    pub on_exit: Option<Callback>,
}

impl StateDef {
    pub fn accepts_ime(&self) -> bool {
        self.accepts_ime_in(false)
    }

    /// A terminal can also take committed text in passthrough state.
    pub(crate) fn accepts_ime_in(&self, terminal: bool) -> bool {
        self.ime && (terminal || self.kind == StateKind::Insert)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ModalSlot {
    pub state: StateId,
    /// Fixed character index, unaffected by edits.
    pub insert_start: Option<usize>,
    pub previous: StateId,
    /// Return state for `modal.normal_toggle`, preserved across other transitions.
    pub remembered: Option<StateId>,
    /// Assigned at creation, still awaiting `on_enter`.
    pub(crate) unentered: bool,
    /// Breaks ties between keymap layers. Zero means buffer creation.
    pub(crate) entered: u64,
}

impl ModalSlot {
    pub fn new(state: StateId) -> Self {
        Self {
            state,
            insert_start: None,
            previous: state,
            remembered: None,
            unentered: false,
            entered: 0,
        }
    }
}

#[derive(Default)]
struct Layers {
    states: HashMap<StateId, Vec<Definition>>,
    next: u64,
}

struct Definition {
    def: StateDef,
    layer: u64,
    owner: UnitId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StateLayer {
    pub state: StateId,
    layer: u64,
}

/// Redefining a live state preserves its id and keymap.
pub fn register(reg: &mut Registrar<'_>, mut d: StateDef) -> Result<StateLayer, RegisterError> {
    if d.name.is_empty() {
        return Err(RegisterError::Invalid(Arc::from("a modal state needs a name")));
    }
    let owner = reg.unit();
    places::claim(reg, &d.name, Holder::State)?;
    if d.name != d.place {
        let states = &reg.editor().reg.states;
        let id = states
            .id(&d.name)
            .or_else(|| states.next_id())
            .ok_or_else(|| too_many("modal states"))?;
        if let Err(err) = places::claim(reg, &d.place, Holder::StateMap(id)) {
            places::release(reg.editor(), &d.name, Holder::State, owner);
            return Err(err);
        }
    }
    d.keymap = reg.keymap(&d.place);
    let ed = reg.editor();
    let (id, before) = match ed.reg.states.id(&d.name) {
        Some(id) => {
            d.id = id;
            let slot = ed.reg.states.get_mut(id);
            (id, slot.map(|slot| std::mem::replace(slot, d.clone())))
        }
        None => {
            let id = ed.reg.states.next_id().ok_or_else(|| too_many("modal states"))?;
            d.id = id;
            let name = Arc::clone(&d.name);
            ed.reg
                .states
                .insert(name, d.clone())
                .ok_or_else(|| too_many("modal states"))?;
            (id, None)
        }
    };
    let layers = ed.ext.get_or_default::<Layers>();
    let (base, own) = (layers.next, layers.next + 1);
    layers.next += 2;
    let stack = layers.states.entry(id).or_default();
    if let (true, Some(before)) = (stack.is_empty(), before) {
        // A state defined without a layer (the built-in `modeless`) stays below its redefinitions.
        stack.push(Definition {
            def: before,
            layer: base,
            owner: UnitId::default(),
        });
    }
    stack.push(Definition {
        def: d,
        layer: own,
        owner,
    });
    let layer = StateLayer {
        state: id,
        layer: own,
    };
    reg.record(move |cx| unregister(cx.editor(), layer));
    Ok(layer)
}

/// Removing the last layer frees the name but keeps the id valid for existing buffers.
pub fn unregister(ed: &mut Editor, layer: StateLayer) {
    let id = layer.state;
    let Some(layers) = ed.ext.get_mut::<Layers>().and_then(|l| l.states.get_mut(&id)) else {
        return;
    };
    let Some(at) = layers.iter().position(|d| d.layer == layer.layer) else {
        return;
    };
    let was_top = at + 1 == layers.len();
    let removed = layers.remove(at);
    let below = layers.last().map(|d| d.def.clone());
    places::release(ed, &removed.def.name, Holder::State, removed.owner);
    if removed.def.name != removed.def.place {
        places::release(ed, &removed.def.place, Holder::StateMap(id), removed.owner);
    }
    match below {
        Some(def) if was_top => {
            if let Some(slot) = ed.reg.states.get_mut(id) {
                *slot = def;
            }
        }
        Some(_) => {}
        None => {
            ed.reg.states.forget(&removed.def.name, id);
        }
    }
}

pub type StateNote = fn(&Buffer) -> Option<Arc<str>>;

#[derive(Default)]
struct Notes(HashMap<StateId, Vec<(UnitId, StateNote)>>);

pub fn set_note(reg: &mut Registrar<'_>, state: StateId, note: StateNote) {
    let owner = reg.unit();
    reg.editor()
        .ext
        .get_or_default::<Notes>()
        .0
        .entry(state)
        .or_default()
        .push((owner, note));
    reg.record(move |cx| {
        let notes = &mut cx.editor().ext.get_or_default::<Notes>().0;
        if let Some(layers) = notes.get_mut(&state) {
            layers.retain(|(unit, _)| *unit != owner);
            if layers.is_empty() {
                notes.remove(&state);
            }
        }
    });
}

pub fn note(ed: &Editor, buffer: &Buffer) -> Option<Arc<str>> {
    let (_, note) = ed.ext.get::<Notes>()?.0.get(&buffer.modal.state)?.last()?;
    note(buffer)
}

pub fn named(ed: &Editor, name: &str) -> Option<StateId> {
    ed.reg.states.id(name)
}

/// Default bar and underline thickness in pixels.
pub const CURSOR_WIDTH: u8 = 2;

pub fn cursor_named(name: &str, width: Option<u8>) -> Option<CursorShape> {
    let width = width.unwrap_or(CURSOR_WIDTH);
    match name {
        "box" => Some(CursorShape::Box),
        "bar" => Some(CursorShape::Bar(width)),
        "hollow" => Some(CursorShape::Hollow),
        "underline" => Some(CursorShape::Underline(width)),
        "hidden" => Some(CursorShape::Hidden),
        _ => None,
    }
}

fn builtin(name: &str, kind: StateKind, cursor: CursorShape, indicator: (char, FaceId)) -> StateDef {
    StateDef {
        id: StateId(0),
        name: Arc::from(name),
        place: Arc::from(name),
        keymap: KeymapId(0),
        kind,
        cursor: Some(cursor),
        indicator: Some(indicator),
        ime: kind == StateKind::Insert,
        on_enter: None,
        on_exit: None,
    }
}

fn indicator_face(reg: &mut Registrar<'_>, name: &str, semantic: &str) -> FaceId {
    let inherit = face::ensure_face(reg.editor(), semantic);
    reg.face(
        &format!("modal.{name}"),
        FaceSpec {
            inherit: SmallVec::from_slice(&[inherit]),
            weight: Some(Weight(700)),
            ..FaceSpec::default()
        },
    )
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let normal = indicator_face(reg, NORMAL, "syntax-function-name");
    let insert = indicator_face(reg, INSERT, "warning");
    let special = indicator_face(reg, SPECIAL, "homoglyph");
    register(
        reg,
        builtin(NORMAL, StateKind::Command, CursorShape::Box, ('N', normal)),
    )?;
    register(
        reg,
        builtin(
            INSERT,
            StateKind::Insert,
            CursorShape::Bar(CURSOR_WIDTH),
            ('I', insert),
        ),
    )?;
    register(
        reg,
        builtin(SPECIAL, StateKind::Command, CursorShape::Box, ('S', special)),
    )?;
    Ok(())
}
