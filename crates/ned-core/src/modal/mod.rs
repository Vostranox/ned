// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Update the buffer's state and key routing before running exit and entry hooks.
//! The first script hook and all later hooks wait for the editor borrow to end.

pub mod initial;
pub mod normal_toggle;
pub mod session;
pub mod state;

use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, ErrorKind, FaceId, Kinded, StateId, SubId, ViewId};
use ned_display::CursorShape;

pub use self::state::{ModalSlot, StateDef, StateKind};
use crate::buffer::lifecycle::DEFAULT_STATE;
use crate::cx::Cx;
use crate::editor::{Editor, RouteChange};
use crate::event::bus::{BufferKinds, Scope, SubOptions, Subscription, subscribe_with};
use crate::event::hooks::{Hook, HookErrors, Resume, run_hooks};
use crate::event::kinds::EventKind;
use crate::option::{OptType, opt};
use crate::registry::{RegisterError, Registrar};
use crate::value::{Callback, Handle, Value};

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ModalError {
    #[error("no such buffer")]
    NoBuffer,
    #[error("unknown modal state `{0}`")]
    UnknownState(Arc<str>),
}

impl Kinded for ModalError {
    fn kind(&self) -> ErrorKind {
        ErrorKind::NotFound
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Cause {
    Command,
    /// Resetting the state drops an insert session without a mark.
    Initial,
}

pub fn enter(cx: &mut Cx<'_>, buffer: BufferId, state: StateId) -> Result<(), ModalError> {
    transition(cx, buffer, state, Cause::Command, HookErrors::Report, None)
}

pub fn enter_with(
    cx: &mut Cx<'_>,
    buffer: BufferId,
    state: StateId,
    errors: HookErrors,
) -> Result<(), ModalError> {
    transition(cx, buffer, state, Cause::Command, errors, None)
}

/// `then` resumes mode activation after the hooks.
pub(crate) fn transition(
    cx: &mut Cx<'_>,
    buffer: BufferId,
    state: StateId,
    cause: Cause,
    errors: HookErrors,
    then: Option<Resume>,
) -> Result<(), ModalError> {
    let ed = cx.editor();
    let new = ed
        .reg
        .states
        .get(state)
        .cloned()
        .ok_or_else(|| ModalError::UnknownState(Arc::from(format!("#{}", state.0))))?;
    let slot = &ed.buffers.get(buffer).ok_or(ModalError::NoBuffer)?.modal;
    let (old_id, unentered) = (slot.state, slot.unentered);
    if (old_id != state || cause == Cause::Initial)
        && let Some(b) = ed.buffers.get_mut(buffer)
    {
        b.modal.unentered = false;
    }
    if old_id == state {
        if unentered && cause == Cause::Initial {
            // The state was given at creation without its hooks: its first activation enters it now.
            let from = ed.reg.states.get(DEFAULT_STATE).map(|s| Arc::clone(&s.name));
            let hooks = new.on_enter.map(|on_enter| {
                let args = vec![
                    Value::Handle(Handle::Buffer(buffer)),
                    Value::Str(from.unwrap_or_default()),
                ];
                Hook::noted(on_enter, args, hook_name(&new.name, "on_enter"), &errors)
            });
            run_hooks(
                cx,
                hooks.into_iter().collect(),
                then.unwrap_or_else(|| Box::new(|_| {})),
            );
        } else if let Some(then) = then {
            then(cx);
        }
        return Ok(());
    }
    // Skip exit hooks for a state that was assigned but never entered.
    let left = if unentered { DEFAULT_STATE } else { old_id };
    let old = ed.reg.states.get(left).cloned();
    let old_inserts = old.as_ref().is_some_and(|s| s.kind == StateKind::Insert);
    let new_inserts = new.kind == StateKind::Insert;
    match cause {
        Cause::Command if new_inserts && !old_inserts => session::begin(ed, buffer),
        Cause::Command if old_inserts && !new_inserts => session::end(ed, buffer),
        Cause::Initial => session::abandon(ed, buffer),
        Cause::Command => {}
    }
    let entered = crate::mode::activate::next_activation(ed);
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.modal.previous = left;
        b.modal.state = state;
        b.modal.entered = entered;
    }
    ed.routing_changed(RouteChange::ModalState);
    let old_name = old
        .as_ref()
        .map_or_else(|| Arc::from(""), |s| Arc::clone(&s.name));
    let handle = Value::Handle(Handle::Buffer(buffer));
    let mut hooks = VecDeque::new();
    if let Some(on_exit) = old.and_then(|s| s.on_exit).filter(|_| !unentered) {
        let args = vec![handle.clone(), Value::Str(Arc::clone(&new.name))];
        hooks.push_back(Hook::noted(
            on_exit,
            args,
            hook_name(&old_name, "on_exit"),
            &errors,
        ));
    }
    if let Some(on_enter) = new.on_enter {
        let args = vec![handle, Value::Str(old_name)];
        hooks.push_back(Hook::noted(
            on_enter,
            args,
            hook_name(&new.name, "on_enter"),
            &errors,
        ));
    }
    run_hooks(cx, hooks, then.unwrap_or_else(|| Box::new(|_| {})));
    Ok(())
}

fn hook_name(state: &str, hook: &str) -> Arc<str> {
    Arc::from(format!("state {state} {hook}"))
}

pub fn current(ed: &Editor, buffer: BufferId) -> Option<StateId> {
    ed.buffers.get(buffer).map(|b| b.modal.state)
}

crate::declare_options! {
    /// The cursor's shape where the modal state sets none: `box`, `bar`, `hollow` or `underline`.
    /// Set it globally, for a major mode or for one buffer; the Emacs scheme starts it at `bar`. A state
    /// with a shape of its own (normal, insert, a terminal's states) keeps that shape.
    pub CURSOR_SHAPE: Arc<str> = "cursor.shape", default Arc::from("box"), scopes GLOBAL | MODE | BUFFER,
        flags PERSIST, type OptType::Enum(Arc::from(["box", "bar", "hollow", "underline"].map(Arc::from)));
}

pub fn cursor(ed: &Editor, buffer: BufferId) -> CursorShape {
    definition(ed, buffer).and_then(|s| s.cursor).unwrap_or_else(|| {
        let shape = opt(ed, CURSOR_SHAPE, buffer, ViewId::default());
        state::cursor_named(&shape, None).unwrap_or(CursorShape::Box)
    })
}

pub fn indicator(ed: &Editor, buffer: BufferId) -> Option<(char, FaceId)> {
    definition(ed, buffer).and_then(|s| s.indicator)
}

pub fn accepts_ime(ed: &Editor, buffer: BufferId) -> bool {
    let terminal = ed
        .buffers
        .get(buffer)
        .is_some_and(|b| b.ext.get::<crate::term::TermViewSource>().is_some());
    definition(ed, buffer).is_some_and(|state| state.accepts_ime_in(terminal))
}

pub(crate) fn accepts_ime_at(ed: &Editor, view: &crate::view::View, terminal: bool) -> bool {
    definition(ed, view.buffer).is_some_and(|state| state.accepts_ime_in(terminal))
        || crate::keymap::transient::ime_owner(ed, view).is_some()
}

fn definition(ed: &Editor, buffer: BufferId) -> Option<&StateDef> {
    ed.reg.states.get(current(ed, buffer)?)
}

/// Applies to all buffer kinds. The target state may be defined later.
pub fn on_event(reg: &mut Registrar<'_>, kind: EventKind, state: &str) -> SubId {
    let state: Arc<str> = Arc::from(state);
    let callback = Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, args: &[Value]| {
        let target = cx.editor().reg.states.id(&state);
        if let (Some(Value::Handle(Handle::Buffer(buffer))), Some(target)) = (args.first(), target) {
            enter(cx, *buffer, target)?;
        }
        Ok(Value::Nil)
    }));
    let subscription = Subscription {
        id: SubId::default(),
        kind,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback,
        owner: reg.unit(),
    };
    let every_buffer = SubOptions {
        kinds: Some(BufferKinds::all()),
        about: None,
    };
    subscribe_with(reg, subscription, every_buffer)
}

impl From<ModalError> for crate::command::def::CmdError {
    fn from(err: ModalError) -> Self {
        crate::command::def::CmdError::failed(err.kind(), &err)
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_buffer_ime_query_checks_terminal_passthrough() {
        struct Terminal;
        impl ned_display::TermSource for Terminal {
            fn extract(&self, _: &mut ned_display::TermRows, _: bool) -> ned_display::Extracted {
                ned_display::Extracted::Same
            }
            fn send_key(&self, _: &ned_display::KeyInput) -> bool {
                false
            }
            fn send_text(&self, _: &str) {}
        }
        let t = crate::server::tests::TestCore::new();
        t.update(|cx| {
            let ed = cx.editor();
            let b = ed.test_invocation(ned_base::CommandId(0)).buffer;
            let state = ed.buffers.get(b).unwrap().modal.state;
            let def = ed.reg.states.get_mut(state).unwrap();
            def.kind = StateKind::Passthrough;
            def.ime = true;
            assert!(!accepts_ime(ed, b));
            ed.buffers
                .get_mut(b)
                .unwrap()
                .ext
                .insert(crate::term::TermViewSource {
                    handle: Arc::new(Terminal),
                    state: ned_display::TermState::Char,
                    overlay: Arc::default(),
                    title: None,
                    cursor: None,
                });
            assert!(accepts_ime(ed, b));
            ed.reg.states.get_mut(state).unwrap().ime = false;
            assert!(!accepts_ime(ed, b));
        });
    }
}
