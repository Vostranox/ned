// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Change terminal states through `ned_core::modal` so key routing and redisplay stay in sync.
//! The normal toggle uses copy state because the global normal state lacks terminal bindings.

use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, KeymapId, ModeId, StateId};
use ned_core::buffer::Buffer;
use ned_core::command::StaticPlace;
use ned_core::command::args::Args;
use ned_core::command::invocation::Invocation;
use ned_core::face::{self, FaceSpec, Weight};
use ned_core::keymap::layer::{self, LayerDef, LayerWhen, priority};
use ned_core::keymap::map;
use ned_core::modal::{self, StateDef, StateKind, normal_toggle};
use ned_core::mode::{Detect, ModeDef, ModeKind, activate};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::term::TermViewSource;
use ned_core::value::{Callback, Handle, Value};
use ned_core::{CmdError, CmdResult, CommandDef, Cx, Editor, Handler};
use ned_display::{CursorShape, TermHandle, TermState};
use ned_vt::TerminalBackend;
use smallvec::SmallVec;

use crate::manager;
use crate::osc133::Failed;
use crate::profiles::HeldBy;
use crate::record::TerminalShared;

pub const TERM_MODE: &str = "terminal";

pub const CHAR: &str = "char";

pub const COPY: &str = "copy";

pub const PASSTHROUGH: &str = "passthrough";

pub const CHAR_MAP: &str = "terminal-input";

pub const PASSTHROUGH_MAP: &str = "terminal-passthrough";

pub const COPY_MAP: &str = "terminal-copy";

/// The states' own maps, below the layers of the maps above. In the two states that send keys to
/// the program, that layer takes every key first.
const CHAR_STATE_MAP: &str = "terminal-input-unused";

const PASSTHROUGH_STATE_MAP: &str = "terminal-passthrough-unused";

const COPY_STATE_MAP: &str = "normal:terminal-copy";

/// The modal state `state` enters, and whether it is a live state.
fn modal_state(state: TermState) -> (&'static str, bool) {
    match state {
        TermState::Char => (CHAR, true),
        TermState::Copy | TermState::Exited => (COPY, false),
        TermState::Passthrough => (PASSTHROUGH, true),
    }
}

#[derive(Clone, Copy, Debug)]
struct TermStates {
    char: StateId,
    passthrough: StateId,
}

pub(crate) fn of(ed: &Editor, b: BufferId) -> Option<TermState> {
    let entry = manager::entry(ed, b)?;
    if entry.exit.is_some() {
        return Some(TermState::Exited);
    }
    Some(keys_of(ed, ed.buffers.get(b)?.modal.state))
}

/// Treat unrelated modal states as copy so their keys stay with the editor.
pub(crate) fn keys_of(ed: &Editor, modal: StateId) -> TermState {
    match ed.ext.get::<TermStates>() {
        Some(ids) if modal == ids.char => TermState::Char,
        Some(ids) if modal == ids.passthrough => TermState::Passthrough,
        _ => TermState::Copy,
    }
}

/// Activate the mode first or its initial state will replace the terminal's own state.
pub(crate) fn set_up(cx: &mut Cx<'_>, b: BufferId, mode: &str) -> Result<(), CmdError> {
    let mode = ned_core::mode::named(cx.editor(), mode)
        .ok_or_else(|| CmdError::user("Terminal buffers are not set up"))?;
    activate::set_major(cx, b, mode)?;
    Ok(())
}

pub(crate) fn set(cx: &mut Cx<'_>, b: BufferId, state: TermState) -> Result<(), CmdError> {
    let ed = cx.editor();
    let current = of(ed, b).ok_or_else(manager::not_terminal)?;
    let (_, live) = modal_state(state);
    if live && manager::live(ed, b).is_err() {
        return Err(CmdError::user(exited(ed, b)));
    }
    if state == TermState::Exited && current != TermState::Exited {
        return Err(CmdError::user("A running terminal cannot be set to exited"));
    }
    enter(cx, b, state)
}

fn exited(ed: &Editor, b: BufferId) -> String {
    format!("{}: the process has exited", manager::buffer_label(ed, b))
}

fn refuses(ed: &Editor, b: BufferId, state: StateId) -> Option<Arc<str>> {
    let live = keys_of(ed, state) != TermState::Copy;
    (live && manager::entry(ed, b).is_some_and(|e| !crate::lifecycle::program_running(e)))
        .then(|| Arc::from(exited(ed, b)))
}

pub(crate) fn enter(cx: &mut Cx<'_>, b: BufferId, state: TermState) -> Result<(), CmdError> {
    let (name, _) = modal_state(state);
    let id = modal::state::named(cx.editor(), name)
        .ok_or_else(|| CmdError::user(format!("No modal state `{name}`")))?;
    modal::enter(cx, b, id)?;
    show(cx.editor(), b);
    Ok(())
}

pub(crate) fn show(ed: &mut Editor, b: BufferId) {
    let Some(state) = of(ed, b) else {
        return;
    };
    let Some(entry) = manager::entry(ed, b) else {
        return;
    };
    let (_, has_keys) = modal_state(state);
    let source = TermViewSource {
        handle: Arc::clone(&entry.shared) as TermHandle,
        state,
        overlay: Arc::clone(&entry.overlay),
        title: entry.title.clone(),
        cursor: has_keys.then(|| cursor_of(&entry.shared)),
    };
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.ext.insert(source);
    }
}

/// In copy state the mode line follows point even as new output moves the program cursor.
pub(crate) fn output(ed: &mut Editor, b: BufferId) {
    let has_keys = ed
        .buffers
        .get(b)
        .and_then(|buffer| buffer.ext.get::<TermViewSource>())
        .is_some_and(|source| modal_state(source.state).1);
    if !has_keys {
        return;
    }
    let Some(cursor) = manager::entry(ed, b).map(|entry| cursor_of(&entry.shared)) else {
        return;
    };
    let source = ed
        .buffers
        .get_mut(b)
        .and_then(|buffer| buffer.ext.get_mut::<TermViewSource>());
    if let Some(source) = source {
        source.cursor = Some(cursor);
    }
}

/// Zero-based row from the oldest retained row on the active screen, and display column.
fn cursor_of(shared: &TerminalShared) -> (u32, u32) {
    let at = shared.with_backend(|vt| vt.cursor());
    (at.row, u32::from(at.col))
}

fn state_hook(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::Buffer(b))) = args.first() {
        show(cx.editor(), *b);
    }
    Ok(Value::Nil)
}

fn target(cx: &mut Cx<'_>, inv: &Invocation) -> Result<BufferId, CmdError> {
    of(cx.editor(), inv.buffer).ok_or_else(manager::not_terminal)?;
    Ok(inv.buffer)
}

fn copy_mode(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let b = target(cx, inv)?;
    if of(cx.editor(), b) != Some(TermState::Exited) {
        set(cx, b, TermState::Copy)?;
    }
    Ok(())
}

fn char_mode(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let b = target(cx, inv)?;
    set(cx, b, TermState::Char)
}

fn passthrough_toggle(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let b = target(cx, inv)?;
    let next = match of(cx.editor(), b) {
        Some(TermState::Passthrough) => TermState::Char,
        _ => TermState::Passthrough,
    };
    set(cx, b, next)
}

fn indicator_face(reg: &mut Registrar<'_>, state: &str, semantic: &str) -> ned_base::FaceId {
    let inherit = face::ensure_face(reg.editor(), semantic);
    reg.face(
        &format!("modal.{state}"),
        FaceSpec {
            inherit: SmallVec::from_slice(&[inherit]),
            weight: Some(Weight(700)),
            ..FaceSpec::default()
        },
    )
}

fn state_def(name: &str, place: &str, kind: StateKind, letter: char, face: ned_base::FaceId) -> StateDef {
    let hook = Callback::Rust(Rc::new(state_hook));
    StateDef {
        id: StateId(0),
        name: Arc::from(name),
        place: Arc::from(place),
        keymap: KeymapId(0),
        kind,
        cursor: Some(match kind {
            StateKind::Command => CursorShape::Box,
            StateKind::Insert | StateKind::Passthrough => CursorShape::Hidden,
        }),
        indicator: Some((letter, face)),
        ime: kind != StateKind::Command,
        on_enter: Some(hook.clone()),
        on_exit: Some(hook),
    }
}

fn failed_note(buffer: &Buffer) -> Option<Arc<str>> {
    buffer.ext.get::<Failed>().map(|Failed(note)| Arc::clone(note))
}

fn passthrough_note(buffer: &Buffer) -> Option<Arc<str>> {
    buffer
        .ext
        .get::<HeldBy>()
        .map(|HeldBy(program)| Arc::clone(program))
}

fn term_mode(owner: ned_base::UnitId, initial: StateId) -> ModeDef {
    ModeDef {
        id: ModeId(0),
        name: Arc::from(TERM_MODE),
        kind: ModeKind::Major,
        parent: None,
        extra_parents: SmallVec::new(),
        lighter: Some(Arc::from("Term")),
        keymap: KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None,
        initial_state: Some(initial),
        setup: None,
        teardown: None,
        globalize: None,
        owner,
        doc: Arc::from("Terminal buffers: a program on a PTY, typed into in char state, read in copy state."),
    }
}

fn state_layer(reg: &mut Registrar<'_>, name: &str, at: i32, state: StateId) -> Result<(), RegisterError> {
    let keymap = reg.keymap(name);
    layer::register(
        reg,
        LayerDef {
            name: Arc::from(name),
            priority: at,
            keymap,
            when: LayerWhen::State(state),
            owner: ned_base::UnitId::default(),
            registered: 0,
        },
    )
}

fn command(
    place: StaticPlace,
    name: &str,
    doc: &str,
    run: fn(&mut Cx<'_>, &Invocation, &Args) -> CmdResult,
) -> CommandDef {
    CommandDef::at(place, name, doc, Handler::Sync(run))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let owner = reg.unit();
    let char_face = indicator_face(reg, CHAR, "warning");
    let copy_face = indicator_face(reg, COPY, "syntax-function-name");
    let pass_face = indicator_face(reg, PASSTHROUGH, "error");
    let char_state = modal::state::register(
        reg,
        state_def(CHAR, CHAR_STATE_MAP, StateKind::Insert, 'T', char_face),
    )?;
    let copy_state = modal::state::register(
        reg,
        state_def(COPY, COPY_STATE_MAP, StateKind::Command, 'N', copy_face),
    )?;
    let pass_state = modal::state::register(
        reg,
        state_def(
            PASSTHROUGH,
            PASSTHROUGH_STATE_MAP,
            StateKind::Passthrough,
            'P',
            pass_face,
        ),
    )?;
    modal::state::set_note(reg, char_state.state, failed_note);
    modal::state::set_note(reg, copy_state.state, failed_note);
    modal::state::set_note(reg, pass_state.state, passthrough_note);
    reg.extension(TermStates {
        char: char_state.state,
        passthrough: pass_state.state,
    });
    reg.mode(term_mode(owner, char_state.state))?;
    let rule = normal_toggle::Rule {
        normal: copy_state.state,
        refuses,
    };
    normal_toggle::set_rule(reg, TERM_MODE, rule);
    let normal = reg.keymap(modal::state::NORMAL);
    map::define(
        reg,
        COPY_STATE_MAP,
        Some(Arc::from(
            "Copy state: the normal state over a terminal's read-only view.",
        )),
        Some(&[normal]),
    )?;
    state_layer(reg, CHAR_MAP, priority::TERMINAL_CHAR, char_state.state)?;
    state_layer(reg, PASSTHROUGH_MAP, priority::TERMINAL_CHAR, pass_state.state)?;
    state_layer(reg, COPY_MAP, priority::TERMINAL_COPY, copy_state.state)?;
    reg.command(command(
        StaticPlace::Modes(&[TERM_MODE]),
        "terminal.copy_mode",
        "In a terminal (`terminal.switch`): enter copy state: browse and copy the terminal's output with \
         normal keys.",
        copy_mode,
    ))?;
    reg.command(command(
        StaticPlace::States(&[COPY_MAP]),
        "terminal.char_mode",
        "In a terminal's copy state (`terminal.copy_mode`): leave it: keys go to the terminal's program \
         again.",
        char_mode,
    ))?;
    reg.command(command(
        StaticPlace::Modes(&[TERM_MODE]),
        "terminal.passthrough_toggle",
        "In a terminal (`terminal.switch`): toggle passthrough. Keys outside `terminal-passthrough` go directly to the program.",
        passthrough_toggle,
    ))?;
    Ok(())
}
