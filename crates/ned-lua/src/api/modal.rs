// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Applying or rolling back initial states leaves prompt and terminal buffers alone.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use mlua::{AnyUserData, Function, Lua, Table, UserData, UserDataMethods};
use ned_base::{BufferId, ErrorKind, FaceId, KeymapId, Kinded, StateId};
use ned_core::cx::Cx;
use ned_core::editor::Editor;
use ned_core::event::HookErrors;
use ned_core::keymap::places::{self, Wanted};
use ned_core::modal::state::{self, CursorShape, StateDef, StateKind};
use ned_core::modal::{self, initial};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Callback;

use super::buffer::{Buffer, focused};
use crate::callable::{Convention, LuaFn};
use crate::error::{self, Refusal};
use crate::vm::Shared;

const STATE_FIELDS: [&str; 9] = [
    "name",
    "kind",
    "cursor",
    "indicator",
    "ime",
    "on_enter",
    "on_exit",
    "map",
    "keys",
];

type Remove = Box<dyn FnOnce(&mut Cx<'_>)>;

#[derive(Clone)]
pub(crate) struct Registration(Rc<RefCell<Option<Remove>>>);

impl Registration {
    fn remove(&self, cx: &mut Cx<'_>) {
        if let Some(remove) = self.0.take() {
            remove(cx);
        }
    }

    pub(crate) fn complete(&self, install: impl FnOnce() -> mlua::Result<Self>) -> mlua::Result<()> {
        if self.0.borrow().is_some() {
            self.0.replace(install()?.0.take());
        }
        Ok(())
    }

    pub(crate) fn new(remove: impl FnOnce(&mut Cx<'_>) + 'static) -> Registration {
        Registration(Rc::new(RefCell::new(Some(Box::new(remove)))))
    }
}

impl UserData for Registration {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("remove", |lua, this, ()| {
            super::update(lua, |cx, _| this.remove(cx))
        });
    }
}

pub(crate) fn buffer_arg(lua: &Lua, buf: Option<AnyUserData>) -> mlua::Result<BufferId> {
    match buf {
        Some(buf) => Ok(buf.borrow::<Buffer>()?.id()),
        None => focused(&super::core(lua)?)
            .ok_or_else(|| error::raise(lua, ErrorKind::NotFound, "no current buffer")),
    }
}

/// Hook errors are ready only after `update` returns.
pub(crate) fn raise_hook_error(errors: &HookErrors) -> mlua::Result<()> {
    match errors.take() {
        Some(err) => Err(error::as_lua(&err)),
        None => Ok(()),
    }
}

pub(crate) fn callback(shared: &Rc<Shared>, f: Option<Function>) -> mlua::Result<Option<Callback>> {
    let Some(f) = f else { return Ok(None) };
    let script = LuaFn::command(shared, f, Convention::Plain)?;
    Ok(Some(Callback::Script(Rc::new(script))))
}

/// Binds a mode or state's keys as a batch. Removing the definition also removes its bindings.
/// If binding fails, undo the definition before returning the error.
pub(super) fn with_keys(
    lua: &Lua,
    map: &str,
    keys: Option<Table>,
    site: Option<super::keymap::Site>,
    definition: Registration,
) -> mlua::Result<Registration> {
    let Some(keys) = keys else { return Ok(definition) };
    match super::keymap::bind_table(lua, map, keys, false, site) {
        Ok(bindings) => Ok(Registration::new(move |cx| {
            bindings.remove(cx);
            definition.remove(cx);
        })),
        Err(err) => {
            super::update(lua, |cx, _| definition.remove(cx))?;
            Err(err)
        }
    }
}

/// Omitted fields inherit the current state's definition or use the defaults for a new state.
struct StateSpec {
    name: String,
    kind: Option<StateKind>,
    cursor: Option<CursorShape>,
    ime: Option<bool>,
    indicator: Option<(char, Option<String>)>,
    on_enter: Option<Callback>,
    on_exit: Option<Callback>,
}

impl StateSpec {
    fn read(lua: &Lua, spec: &Table) -> mlua::Result<StateSpec> {
        super::refuse_unknown(lua, spec, &STATE_FIELDS, "ned.modal.state")?;
        let name: String = spec
            .get::<Option<String>>("name")?
            .ok_or_else(|| error::raise(lua, ErrorKind::InvalidArgument, "a modal state needs a name"))?;
        let shared = Shared::of(lua)?;
        Ok(StateSpec {
            name,
            kind: spec
                .get::<Option<String>>("kind")?
                .map(|kind| state_kind(lua, &kind))
                .transpose()?,
            cursor: cursor(lua, spec.get("cursor")?)?,
            ime: spec.get("ime")?,
            indicator: indicator(lua, spec.get("indicator")?)?,
            on_enter: callback(&shared, spec.get("on_enter")?)?,
            on_exit: callback(&shared, spec.get("on_exit")?)?,
        })
    }

    /// A scheme can add a hook without resetting the state's cursor, kind or IME.
    fn definition(self, ed: &Editor, current: Option<StateDef>) -> Result<StateDef, Refusal> {
        let indicator = match self.indicator {
            Some((letter, face)) => Some((letter, indicator_face(ed, &self.name, face.as_deref())?)),
            None => current.as_ref().and_then(|c| c.indicator),
        };
        let kind = self
            .kind
            .or(current.as_ref().map(|c| c.kind))
            .unwrap_or(StateKind::Command);
        let name: Arc<str> = Arc::from(self.name.as_str());
        let (place, cursor, ime, on_enter, on_exit) = match current {
            Some(c) => (c.place, c.cursor, c.ime, c.on_enter, c.on_exit),
            None => (Arc::clone(&name), None, kind == StateKind::Insert, None, None),
        };
        Ok(StateDef {
            id: StateId(0),
            name,
            place,
            keymap: KeymapId(0),
            kind,
            cursor: self.cursor.or(cursor),
            indicator,
            ime: self.ime.unwrap_or(ime),
            on_enter: self.on_enter.or(on_enter),
            on_exit: self.on_exit.or(on_exit),
        })
    }
}

fn define(lua: &Lua, spec: Table) -> mlua::Result<Registration> {
    let keys = map_field(lua, &spec)?;
    let state_spec = StateSpec::read(lua, &spec)?;
    let name = state_spec.name.clone();
    let defined = super::update(lua, |cx, shared| {
        let ed = cx.editor();
        let current = state::named(ed, &name).and_then(|id| ed.reg.states.get(id).cloned());
        let fresh = current.is_none();
        let def = state_spec.definition(ed, current)?;
        let (unit, class) = shared.units.owner(ed);
        let layer =
            state::register(&mut Registrar::new(ed, unit, class), def).map_err(|err| error::refusal(&err))?;
        Ok::<_, Refusal>((layer, fresh && initial::uses_state(ed, &name)))
    })?;
    let (layer, reevaluate) = defined.map_err(|r| error::raise_refusal(lua, r))?;
    let place = place_of(lua, &name)?;
    let definition = Registration::new(move |cx| state::unregister(cx.editor(), layer));
    // Earlier modal.keys rows go below the definition's own keys.
    crate::unit::resolve_names(lua)?;
    let handle = with_keys(lua, &place, keys, super::keymap::Site::table(lua), definition)?;
    if reevaluate {
        super::update(lua, |cx, _| initial::reevaluate(cx, &HookErrors::Report))?;
    }
    Ok(handle)
}

fn map_field(lua: &Lua, spec: &Table) -> mlua::Result<Option<Table>> {
    match (
        spec.get::<Option<Table>>("map")?,
        spec.get::<Option<Table>>("keys")?,
    ) {
        (Some(_), Some(_)) => Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            "ned.modal.state: give `map` or `keys`, not both",
        )),
        (map, keys) => Ok(map.or(keys)),
    }
}

fn state_kind(lua: &Lua, name: &str) -> mlua::Result<StateKind> {
    match name {
        "command" => Ok(StateKind::Command),
        "insert" => Ok(StateKind::Insert),
        "passthrough" => Ok(StateKind::Passthrough),
        other => Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("unknown state kind `{other}` (command, insert, passthrough)"),
        )),
    }
}

fn kind_name(kind: StateKind) -> &'static str {
    match kind {
        StateKind::Command => "command",
        StateKind::Insert => "insert",
        StateKind::Passthrough => "passthrough",
    }
}

fn cursor(lua: &Lua, value: mlua::Value) -> mlua::Result<Option<CursorShape>> {
    let (shape, width) = match value {
        mlua::Value::Nil => return Ok(None),
        mlua::Value::String(shape) => (shape.to_string_lossy(), None),
        mlua::Value::Table(spec) => (spec.get::<String>(1)?, spec.get::<Option<u8>>(2)?),
        other => {
            return Err(error::raise(
                lua,
                ErrorKind::InvalidArgument,
                format!(
                    "a cursor is a shape name or {{shape, width}}, not a {}",
                    other.type_name()
                ),
            ));
        }
    };
    state::cursor_named(&shape, width).map(Some).ok_or_else(|| {
        error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("unknown cursor shape `{shape}` (box, bar, hollow, underline, hidden)"),
        )
    })
}

fn cursor_name(shape: CursorShape) -> &'static str {
    match shape {
        CursorShape::Box => "box",
        CursorShape::Bar(_) => "bar",
        CursorShape::Hollow => "hollow",
        CursorShape::Underline(_) => "underline",
        CursorShape::Hidden => "hidden",
    }
}

fn indicator(lua: &Lua, value: mlua::Value) -> mlua::Result<Option<(char, Option<String>)>> {
    let (letter, face) = match value {
        mlua::Value::Nil => return Ok(None),
        mlua::Value::String(letter) => (letter.to_string_lossy(), None),
        mlua::Value::Table(spec) => (spec.get::<String>(1)?, Some(spec.get::<String>(2)?)),
        other => {
            return Err(error::raise(
                lua,
                ErrorKind::InvalidArgument,
                format!("an indicator is a letter, not a {}", other.type_name()),
            ));
        }
    };
    let mut chars = letter.chars();
    match (chars.next(), chars.next()) {
        (Some(letter), None) => Ok(Some((letter, face))),
        _ => Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("an indicator is one letter, not `{letter}`"),
        )),
    }
}

fn indicator_face(ed: &Editor, state: &str, face: Option<&str>) -> Result<FaceId, Refusal> {
    let faces = &ed.reg.faces;
    match face {
        Some(face) => faces
            .id(face)
            .ok_or_else(|| (ErrorKind::NotFound, format!("unknown face `{face}`"))),
        None => faces
            .id(&format!("modal.{state}"))
            .or_else(|| faces.id("mode-line"))
            .ok_or_else(|| (ErrorKind::NotFound, String::from("no mode-line face"))),
    }
}

/// Keep personal states usable without their Lua hooks or custom faces.
pub(super) fn export_states(lua: &Lua, (rules, states): (Table, Table)) -> mlua::Result<()> {
    super::core(lua)?
        .read(|r| {
            for (mode, def) in initial::rules(r.editor()) {
                let name = &*def.name;
                rules.set(mode, name)?;
                if places::description(&def.place).is_some() || states.contains_key(name)? {
                    continue;
                }
                let spec = lua.create_table()?;
                spec.set("kind", kind_name(def.kind))?;
                spec.set("ime", def.ime)?;
                if let Some(shape) = def.cursor {
                    let cursor = lua.create_sequence_from([cursor_name(shape)])?;
                    if let CursorShape::Bar(width) | CursorShape::Underline(width) = shape {
                        cursor.push(width)?;
                    }
                    spec.set("cursor", cursor)?;
                }
                if let Some((letter, _)) = def.indicator {
                    spec.set("indicator", letter.to_string())?;
                }
                states.set(name, spec)?;
            }
            Ok(())
        })
        .map_err(|err| super::reentrant(lua, err))?
}

/// `chunk` names the scheme file the table comes from.
fn initial_state(lua: &Lua, (table, chunk): (Table, Option<String>)) -> mlua::Result<Registration> {
    let entries = table
        .pairs::<String, String>()
        .collect::<mlua::Result<Vec<(String, String)>>>()?;
    let modes: Vec<&str> = entries.iter().map(|(mode, _)| mode.as_str()).collect();
    let written = super::keymap::keys_written_at(lua, chunk.as_deref(), "initial_states", &modes)?;
    crate::module::note_names(lua, |ed, unit| {
        for ((mode, state), at) in entries.iter().zip(written) {
            places::mention(ed, unit, Wanted::MajorMode, mode, Arc::clone(&at));
            places::mention(ed, unit, Wanted::State, state, at);
        }
    })?;
    let errors = HookErrors::collect();
    let ids = super::update(lua, |cx, shared| {
        let (unit, class) = shared.units.owner(cx.editor());
        // Recorded before the entries so rollback reevaluates initial states once the entries are gone.
        cx.editor()
            .units
            .record(unit, Box::new(|cx| initial::reevaluate(cx, &HookErrors::Report)));
        let mut reg = Registrar::new(cx.editor(), unit, class);
        let ids = entries
            .iter()
            .map(|(mode, state)| initial::set_by_name(&mut reg, mode, state))
            .collect::<Vec<_>>();
        if entries
            .iter()
            .any(|(mode, state)| initial::live(cx.editor(), mode, state))
        {
            initial::reevaluate(cx, &errors);
        }
        ids
    })?;
    raise_hook_error(&errors)?;
    Ok(Registration::new(move |cx| {
        for id in ids {
            initial::unset(cx.editor(), id);
        }
        initial::reevaluate(cx, &HookErrors::Report);
    }))
}

fn keys(lua: &Lua, (state, keys): (String, Table)) -> mlua::Result<()> {
    let site = super::keymap::Site::table(lua);
    crate::unit::after_names(lua, vec![(Wanted::State, state.clone())], None, move |lua| {
        super::keymap::bind_table(lua, &place_of(lua, &state)?, keys, false, site)
    })
    .map(drop)
}

/// The place of a state's keys. A state still to be defined gets one called like it.
pub(super) fn place_of(lua: &Lua, state: &str) -> mlua::Result<String> {
    super::core(lua)?
        .read(|r| {
            let ed = r.editor();
            let def = state::named(ed, state).and_then(|id| ed.reg.states.get(id));
            def.map_or_else(|| state.to_owned(), |def| def.place.to_string())
        })
        .map_err(|err| super::reentrant(lua, err))
}

fn enter(lua: &Lua, (state, buf): (String, Option<AnyUserData>)) -> mlua::Result<()> {
    let buffer = buffer_arg(lua, buf)?;
    let errors = HookErrors::collect();
    let entered = super::update(lua, |cx, _| {
        let id = state::named(cx.editor(), &state)
            .ok_or(modal::ModalError::UnknownState(Arc::from(state.as_str())))?;
        modal::enter_with(cx, buffer, id, errors.clone())
    })?;
    entered.map_err(|err| error::raise(lua, err.kind(), err))?;
    raise_hook_error(&errors)
}

fn current(lua: &Lua, buf: Option<AnyUserData>) -> mlua::Result<Option<String>> {
    let buffer = buffer_arg(lua, buf)?;
    let core = super::core(lua)?;
    core.read(|r| {
        let ed = r.editor();
        let state = modal::current(ed, buffer)?;
        ed.reg.states.get(state).map(|d| d.name.to_string())
    })
    .map_err(|err| super::reentrant(lua, err))
}

struct Info {
    state: Option<String>,
    previous: Option<String>,
    insert_start: Option<usize>,
    kind: Option<StateKind>,
    cursor: CursorShape,
    ime: bool,
}

fn info(lua: &Lua, buf: Option<AnyUserData>) -> mlua::Result<Option<Table>> {
    let buffer = buffer_arg(lua, buf)?;
    let core = super::core(lua)?;
    let info = core
        .update(|cx| {
            let ed = cx.editor();
            ed.flush(buffer);
            let (cursor, ime) = (modal::cursor(ed, buffer), modal::accepts_ime(ed, buffer));
            let b = ed.buffers.get(buffer)?;
            let slot = b.modal;
            let rope = b.text().rope();
            let insert_start = slot
                .insert_start
                .map(|c| rope.char_to_byte(c.min(rope.len_chars())));
            let def = |s| ed.reg.states.get(s);
            Some(Info {
                state: def(slot.state).map(|d| d.name.to_string()),
                previous: def(slot.previous).map(|d| d.name.to_string()),
                insert_start,
                kind: def(slot.state).map(|d| d.kind),
                cursor,
                ime,
            })
        })
        .map_err(|err| super::reentrant(lua, err))?;
    let Some(info) = info else {
        return Ok(None);
    };
    let table = lua.create_table()?;
    table.set("state", info.state)?;
    table.set("previous", info.previous)?;
    table.set("insert_start", info.insert_start)?;
    table.set("kind", info.kind.map(kind_name))?;
    table.set("cursor", cursor_name(info.cursor))?;
    table.set("ime", info.ime)?;
    Ok(Some(table))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "modal", |vm| {
        let modal: Table = vm.namespace("modal")?;
        let lua = vm.lua();
        modal.set("state", lua.create_function(define)?)?;
        modal.set("initial_state", lua.create_function(initial_state)?)?;
        modal.set("keys", lua.create_function(keys)?)?;
        modal.set("enter", lua.create_function(enter)?)?;
        modal.set("current", lua.create_function(current)?)?;
        modal.set("info", lua.create_function(info)?)
    })
}

pub(crate) const STUBS: &str = r#"
fn ned.modal.state(spec: {name: string, kind?: string, cursor?: string|{[1]: string, [2]?: integer}, indicator?: string|{[1]: string, [2]: string}, ime?: boolean, map?: table, on_enter?: function, on_exit?: function}): ned.Handle -- Defines or redefines a modal state.
fn ned.modal.initial_state(states: table<string, string>, source?: string): ned.Handle -- Maps modes to their initial states. `source` names a scheme's chunk, for its file and line in a warning.
fn ned.modal.keys(state: string, bindings: table<string, ned.Binding>) -- Binds keys in the place of a modal state.
fn ned.modal.enter(state: string, buf?: ned.Buffer) -- Switches a buffer's state.
fn ned.modal.current(buf?: ned.Buffer): string -- A buffer's state.
fn ned.modal.info(buf?: ned.Buffer): table -- A buffer's state and its definition.
"#;
