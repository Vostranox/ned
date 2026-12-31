// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Major mode activation resumes after each batch of hooks. Defer the first script hook
//! and all remaining hooks until the editor borrow ends to preserve their order.
//! Nested mode changes wait for the chain to finish. The last request wins.

use std::cell::{Cell, RefCell};
use std::cmp::Reverse;
use std::collections::VecDeque;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, ModeId, UnitId};
use smallvec::SmallVec;

use super::def::{ModeDef, ModeKind, ModePredicate, ancestry, derived_p};
use super::{ModeError, detect};
use crate::buffer::lifecycle::PLAIN;
use crate::command::def::CmdError;
use crate::cx::Cx;
use crate::editor::{Editor, RouteChange};
use crate::event::bus::truthy;
use crate::event::hooks::{Hook, HookErrors, Resume, run_hooks};
use crate::event::kinds::EventKind;
use crate::files::context::{context, new_file_meta_of, project_settled, takes_defaults};
use crate::files::visit::ExtensionlessMode;
use crate::modal::{self, Cause};
use crate::option::provenance::Source;
use crate::option::scope::OptScope;
use crate::option::store::{self, SetRequest};
use crate::registry::{Defs, OwnerClass, RegisterError, Registrar};
use crate::value::{Callback, Handle, Value};

/// Clear even if the deferral limit drops the continuation, or the buffer stays activating.
#[derive(Debug, Default)]
struct ChainState {
    activating: Cell<bool>,
    pending: Cell<Option<(ModeId, bool)>>,
    /// The minors a hook of the chain turned on or off by hand: globalization leaves them alone.
    explicit: RefCell<SmallVec<[ModeId; 2]>>,
}

#[derive(Debug, Default)]
struct ModeSlot {
    chain: Rc<ChainState>,
    globalized: SmallVec<[ModeId; 2]>,
    manual: SmallVec<[ModeId; 2]>,
    since: SmallVec<[(ModeId, u64); 4]>,
    /// Zero denotes the mode assigned at buffer creation.
    major_since: u64,
    explicit_major: bool,
}

#[derive(Debug)]
struct Globalization {
    id: u64,
    mode: ModeId,
    predicate: ModePredicate,
}

#[derive(Debug, Default)]
struct Modes {
    global: SmallVec<[(ModeId, u64); 4]>,
    globalizations: Vec<Globalization>,
    seq: u64,
}

/// Modes, modal states and keymap layers share a clock so the latest activation wins ties.
pub(crate) fn next_activation(ed: &mut Editor) -> u64 {
    let modes = ed.ext.get_or_default::<Modes>();
    modes.seq += 1;
    modes.seq
}

/// Apply file options after major mode setup and before globalized minor modes.
pub trait FileOptions {
    fn apply(&self, cx: &mut Cx<'_>, buffer: BufferId);
}

struct FileOptionsHook(Rc<dyn FileOptions>);

pub fn file_options(reg: &mut Registrar<'_>, hook: Rc<dyn FileOptions>) {
    reg.extension(FileOptionsHook(hook));
}

pub fn set_major(cx: &mut Cx<'_>, buffer: BufferId, mode: ModeId) -> Result<(), ModeError> {
    set_major_with(cx, buffer, mode, HookErrors::Report)
}

/// Queued failures must be reported separately because the caller has already returned.
pub fn set_major_with(
    cx: &mut Cx<'_>,
    buffer: BufferId,
    mode: ModeId,
    errors: HookErrors,
) -> Result<(), ModeError> {
    activate_major(cx, buffer, mode, errors, true)
}

fn automatic(cx: &mut Cx<'_>, buffer: BufferId, mode: ModeId) -> Result<(), ModeError> {
    activate_major(cx, buffer, mode, HookErrors::Report, false)
}

fn activate_major(
    cx: &mut Cx<'_>,
    buffer: BufferId,
    mode: ModeId,
    errors: HookErrors,
    explicit: bool,
) -> Result<(), ModeError> {
    let ed = cx.editor();
    let def = ed
        .reg
        .modes
        .get(mode)
        .ok_or(ModeError::UnknownMode(id_name(mode)))?;
    if !def.is_major() {
        return Err(ModeError::NotMajor(Arc::clone(&def.name)));
    }
    let b = ed.buffers.get_mut(buffer).ok_or(ModeError::NoBuffer)?;
    let slot = b.ext.get_or_default::<ModeSlot>();
    let state = &slot.chain;
    if state.activating.get() {
        state.pending.set(Some((mode, explicit)));
        return Ok(());
    }
    slot.explicit_major = explicit;
    state.activating.set(true);
    state.pending.set(None);
    state.explicit.borrow_mut().clear();
    let state = Rc::clone(state);
    let previous = b.major;
    leave(
        cx,
        Chain {
            buffer,
            mode,
            previous,
            errors,
            state,
        },
    );
    Ok(())
}

/// Previews need syntax without notifying user hooks or language servers.
/// Ignore the request during activation.
pub fn set_major_for_display(cx: &mut Cx<'_>, buffer: BufferId, mode: ModeId) -> Result<(), ModeError> {
    let ed = cx.editor();
    let def = ed
        .reg
        .modes
        .get(mode)
        .ok_or(ModeError::UnknownMode(id_name(mode)))?;
    if !def.is_major() {
        return Err(ModeError::NotMajor(Arc::clone(&def.name)));
    }
    let b = ed.buffers.get_mut(buffer).ok_or(ModeError::NoBuffer)?;
    if b.ext.get_or_default::<ModeSlot>().chain.activating.get() {
        return Ok(());
    }
    assign_major(ed, buffer, mode).ok_or(ModeError::NoBuffer)?;
    crate::syntax::sched::mark(ed, buffer);
    Ok(())
}

fn assign_major(ed: &mut Editor, buffer: BufferId, mode: ModeId) -> Option<()> {
    crate::option::store::drop_buffer_locals(ed, buffer);
    let set = next_activation(ed);
    let b = ed.buffers.get_mut(buffer)?;
    b.minors.clear();
    let slot = b.ext.get_or_default::<ModeSlot>();
    slot.globalized.clear();
    slot.manual.clear();
    slot.since.clear();
    slot.major_since = set;
    b.major = mode;
    ed.routing_changed(RouteChange::Keymap);
    Some(())
}

struct Chain {
    buffer: BufferId,
    mode: ModeId,
    previous: ModeId,
    errors: HookErrors,
    state: Rc<ChainState>,
}

impl Drop for Chain {
    fn drop(&mut self) {
        self.state.activating.set(false);
        self.state.explicit.borrow_mut().clear();
        if let Some((dropped, _)) = self.state.pending.take() {
            // A killed buffer or the deferral limit can interrupt the chain before `finish`.
            tracing::warn!(
                target: "ned_core",
                "an activation ended early; the switch to mode #{} it queued was dropped",
                dropped.0
            );
        }
    }
}

/// Disable minors and tear down the old hierarchy while it is still active.
fn leave(cx: &mut Cx<'_>, chain: Chain) {
    let ed = cx.editor();
    let Some(b) = ed.buffers.get(chain.buffer) else {
        return;
    };
    let minors: SmallVec<[ModeId; 8]> = b.minors.iter().rev().copied().collect();
    let major = b.major;
    let old = ancestry(&ed.reg.modes, major);
    ed.queue_event(
        EventKind::ModeLeaving,
        Some(chain.buffer),
        vec![mode_value(ed, major)],
    );
    let mut hooks = VecDeque::new();
    for &m in minors.iter().chain(&old) {
        ed.queue_event(
            EventKind::ModeDisabled(Some(m)),
            Some(chain.buffer),
            vec![mode_value(ed, m)],
        );
        hooks.extend(hook(ed, m, chain.buffer, Phase::Teardown, &chain.errors));
    }
    run_hooks(cx, hooks, Box::new(move |cx| switch(cx, chain)));
}

/// Run parents first so each child's setup sees its parent's settings.
fn switch(cx: &mut Cx<'_>, chain: Chain) {
    let ed = cx.editor();
    if assign_major(ed, chain.buffer, chain.mode).is_none() {
        return;
    }
    let mut hooks = VecDeque::new();
    for m in ancestry(&ed.reg.modes, chain.mode).into_iter().rev() {
        ed.queue_event(
            EventKind::ModeEnabled(Some(m)),
            Some(chain.buffer),
            vec![mode_value(ed, m)],
        );
        hooks.extend(hook(ed, m, chain.buffer, Phase::Setup, &chain.errors));
    }
    run_hooks(cx, hooks, Box::new(move |cx| file_options_step(cx, chain)));
}

fn file_options_step(cx: &mut Cx<'_>, chain: Chain) {
    unwrap_records(cx, chain.buffer, chain.mode);
    let hook = cx.editor().ext.get::<FileOptionsHook>().map(|h| Rc::clone(&h.0));
    if let Some(hook) = hook {
        hook.apply(cx, chain.buffer);
    }
    globalize_step(cx, chain);
}

fn globalize_step(cx: &mut Cx<'_>, chain: Chain) {
    let explicit = chain.state.explicit.borrow().clone();
    let mut candidates = globalized(cx.editor());
    candidates.retain(|m| !explicit.contains(m));
    let buffer = chain.buffer;
    let errors = chain.errors.clone();
    ask_predicates(
        cx,
        buffer,
        candidates,
        &errors,
        Box::new(move |cx, accepted| enable_step(cx, chain, accepted)),
    );
}

/// Wait for minor modes before guessing the initial state from the buffer's active keys.
fn enable_step(cx: &mut Cx<'_>, chain: Chain, accepted: SmallVec<[ModeId; 4]>) {
    let hooks = turn_on(cx.editor(), chain.buffer, &accepted, true, &chain.errors);
    run_hooks(
        cx,
        hooks,
        Box::new(move |cx| {
            let state = modal::initial::initial_state(cx.editor(), chain.buffer);
            let buffer = chain.buffer;
            let errors = chain.errors.clone();
            let finish: Resume = Box::new(move |cx| finish(cx, chain));
            // A hook may have killed the buffer, ending its chain.
            let _ = modal::transition(cx, buffer, state, Cause::Initial, errors, Some(finish));
        }),
    );
}

/// Drop the chain before starting the pending switch or `set_major` will queue it again.
fn finish(cx: &mut Cx<'_>, chain: Chain) {
    let ed = cx.editor();
    let (new, old) = (mode_value(ed, chain.mode), mode_value(ed, chain.previous));
    ed.queue_event(EventKind::BufferModeChanged, Some(chain.buffer), vec![new, old]);
    let buffer = chain.buffer;
    let pending = chain.state.pending.take();
    drop(chain);
    if let Some((pending, explicit)) = pending
        && let Err(err) = activate_major(cx, buffer, pending, HookErrors::Report, explicit)
    {
        cx.editor().report_error("set_mode", &CmdError::from(err));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Setup,
    Teardown,
}

fn hook(ed: &Editor, m: ModeId, buffer: BufferId, phase: Phase, errors: &HookErrors) -> Option<Hook> {
    let def = ed.reg.modes.get(m)?;
    let (callback, label) = match (phase, def.kind) {
        (Phase::Setup, ModeKind::Major) => (def.setup.clone()?, "setup"),
        (Phase::Setup, ModeKind::Minor { .. }) => (def.setup.clone()?, "enable"),
        (Phase::Teardown, ModeKind::Major) => (def.teardown.clone()?, "teardown"),
        (Phase::Teardown, ModeKind::Minor { .. }) => (def.teardown.clone()?, "disable"),
    };
    let args = vec![buffer_value(buffer)];
    let what = Arc::from(format!("mode {} {label}", def.name));
    Some(Hook::noted(callback, args, what, errors))
}

fn turn_on(
    ed: &mut Editor,
    buffer: BufferId,
    modes: &[ModeId],
    by_globalization: bool,
    errors: &HookErrors,
) -> VecDeque<Hook> {
    let mut hooks = VecDeque::new();
    for &m in modes {
        let seq = next_activation(ed);
        let Some(b) = ed.buffers.get_mut(buffer) else {
            break;
        };
        if b.minors.contains(&m) {
            continue;
        }
        b.minors.push(m);
        let slot = b.ext.get_or_default::<ModeSlot>();
        slot.since.push((m, seq));
        if by_globalization {
            slot.globalized.push(m);
        }
        ed.routing_changed(RouteChange::Keymap);
        ed.queue_event(
            EventKind::ModeEnabled(Some(m)),
            Some(buffer),
            vec![mode_value(ed, m)],
        );
        hooks.extend(hook(ed, m, buffer, Phase::Setup, errors));
    }
    hooks
}

fn turn_off(ed: &mut Editor, buffer: BufferId, m: ModeId, errors: &HookErrors) -> Option<Hook> {
    let b = ed.buffers.get_mut(buffer)?;
    let at = b.minors.iter().position(|&x| x == m)?;
    b.minors.remove(at);
    let slot = b.ext.get_or_default::<ModeSlot>();
    slot.globalized.retain(|x| *x != m);
    slot.since.retain(|(x, _)| *x != m);
    ed.routing_changed(RouteChange::Keymap);
    ed.queue_event(
        EventKind::ModeDisabled(Some(m)),
        Some(buffer),
        vec![mode_value(ed, m)],
    );
    hook(ed, m, buffer, Phase::Teardown, errors)
}

/// Disabling a minor mode in setup blocks globalization even if the mode was already off.
pub fn set_minor(
    cx: &mut Cx<'_>,
    buffer: BufferId,
    mode: ModeId,
    on: bool,
    errors: HookErrors,
) -> Result<(), ModeError> {
    let ed = cx.editor();
    let def = ed
        .reg
        .modes
        .get(mode)
        .ok_or(ModeError::UnknownMode(id_name(mode)))?;
    if def.kind != (ModeKind::Minor { global: false }) {
        return Err(ModeError::NotLocalMinor(Arc::clone(&def.name)));
    }
    let b = ed.buffers.get(buffer).ok_or(ModeError::NoBuffer)?;
    if let Some(chain) = b.ext.get::<ModeSlot>().map(|s| &s.chain)
        && chain.activating.get()
    {
        chain.explicit.borrow_mut().push(mode);
    }
    if let Some(b) = ed.buffers.get_mut(buffer) {
        let slot = b.ext.get_or_default::<ModeSlot>();
        if !slot.manual.contains(&mode) {
            slot.manual.push(mode);
        }
        slot.globalized.retain(|m| *m != mode);
    }
    let hooks = if on {
        turn_on(ed, buffer, &[mode], false, &errors)
    } else {
        turn_off(ed, buffer, mode, &errors).into_iter().collect()
    };
    run_hooks(cx, hooks, Box::new(|_| {}));
    Ok(())
}

pub fn set_global_minor(
    cx: &mut Cx<'_>,
    mode: ModeId,
    on: bool,
    errors: HookErrors,
) -> Result<(), ModeError> {
    let ed = cx.editor();
    let def = ed
        .reg
        .modes
        .get(mode)
        .ok_or(ModeError::UnknownMode(id_name(mode)))?;
    if def.kind != (ModeKind::Minor { global: true }) {
        return Err(ModeError::NotGlobalMinor(Arc::clone(&def.name)));
    }
    let (callback, label, kind) = if on {
        (def.setup.clone(), "enable", EventKind::ModeEnabled(Some(mode)))
    } else {
        (
            def.teardown.clone(),
            "disable",
            EventKind::ModeDisabled(Some(mode)),
        )
    };
    let what = Arc::from(format!("mode {} {label}", def.name));
    let seq = next_activation(ed);
    let global = &mut ed.ext.get_or_default::<Modes>().global;
    if global.iter().any(|(m, _)| *m == mode) == on {
        return Ok(());
    }
    if on {
        global.push((mode, seq));
    } else {
        global.retain(|(m, _)| *m != mode);
    }
    ed.routing_changed(RouteChange::Keymap);
    ed.queue_event(kind, None, vec![mode_value(ed, mode)]);
    let hooks = callback
        .map(|cb| Hook::noted(cb, vec![Value::Nil], what, &errors))
        .into_iter()
        .collect();
    run_hooks(cx, hooks, Box::new(|_| {}));
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GlobalizeId(u64);

/// Apply to existing buffers and future activations. The newest registration wins.
pub fn globalize(
    cx: &mut Cx<'_>,
    owner: (UnitId, OwnerClass),
    mode: ModeId,
    predicate: ModePredicate,
    errors: HookErrors,
) -> Result<GlobalizeId, ModeError> {
    let ed = cx.editor();
    let def = ed
        .reg
        .modes
        .get(mode)
        .ok_or(ModeError::UnknownMode(id_name(mode)))?;
    if def.kind != (ModeKind::Minor { global: false }) {
        return Err(ModeError::NotLocalMinor(Arc::clone(&def.name)));
    }
    let id = GlobalizeId(next_activation(ed));
    ed.ext
        .get_or_default::<Modes>()
        .globalizations
        .push(Globalization {
            id: id.0,
            mode,
            predicate: predicate.clone(),
        });
    if let Some(def) = ed.reg.modes.get_mut(mode) {
        def.globalize = Some(predicate);
    }
    let (unit, class) = owner;
    Registrar::new(ed, unit, class).record(move |cx| unglobalize(cx, id));
    reconcile(cx, mode, errors);
    Ok(id)
}

/// Restore any previous predicate and leave manually enabled buffers alone.
pub fn unglobalize(cx: &mut Cx<'_>, id: GlobalizeId) {
    let ed = cx.editor();
    let Some(modes) = ed.ext.get_mut::<Modes>() else {
        return;
    };
    let Some(at) = modes.globalizations.iter().position(|g| g.id == id.0) else {
        return;
    };
    let removed = modes.globalizations.remove(at);
    let mode = removed.mode;
    if modes.globalizations[at..].iter().any(|g| g.mode == mode) {
        return;
    }
    let in_force = modes
        .globalizations
        .iter()
        .rev()
        .find(|g| g.mode == mode)
        .map(|g| g.predicate.clone());
    if let Some(def) = ed.reg.modes.get_mut(mode) {
        def.globalize = in_force;
    }
    reconcile(cx, mode, HookErrors::Report);
}

fn current_globalization(ed: &Editor, mode: ModeId) -> Option<u64> {
    ed.ext
        .get::<Modes>()?
        .globalizations
        .iter()
        .rfind(|g| g.mode == mode)
        .map(|g| g.id)
}

fn reconcile(cx: &mut Cx<'_>, mode: ModeId, errors: HookErrors) {
    let active = current_globalization(cx.editor(), mode);
    let buffers: SmallVec<[BufferId; 8]> = cx.editor().buffers.iter().map(|(b, _)| b).collect();
    for buffer in buffers {
        let errors_for_hook = errors.clone();
        ask_predicates(
            cx,
            buffer,
            SmallVec::from_slice(&[mode]),
            &errors,
            Box::new(move |cx, accepted| {
                let ed = cx.editor();
                if active != current_globalization(ed, mode) {
                    return;
                }
                let Some(b) = ed.buffers.get(buffer) else { return };
                let slot = b.ext.get::<ModeSlot>();
                if slot.is_some_and(|s| s.manual.contains(&mode)) {
                    return;
                }
                let hooks = if accepted.contains(&mode) {
                    turn_on(ed, buffer, &accepted, true, &errors_for_hook)
                } else if slot.is_some_and(|s| s.globalized.contains(&mode)) {
                    turn_off(ed, buffer, mode, &errors_for_hook).into_iter().collect()
                } else {
                    return;
                };
                run_hooks(cx, hooks, Box::new(|_| {}));
            }),
        );
    }
}

/// Startup buffers such as `Messages` receive their major modes outside the normal
/// activation chain, before features register their minor modes.
pub fn globalize_unactivated(cx: &mut Cx<'_>) {
    let modes = globalized(cx.editor());
    if modes.is_empty() {
        return;
    }
    let ed = cx.editor();
    let buffers: SmallVec<[BufferId; 8]> = ed
        .buffers
        .iter()
        .filter(|&(id, _)| major_activation(ed, id) == 0 && !activating(ed, id))
        .map(|(id, _)| id)
        .collect();
    for buffer in buffers {
        let Some(b) = cx.editor().buffers.get(buffer) else {
            continue;
        };
        let candidates: SmallVec<[ModeId; 4]> =
            modes.iter().copied().filter(|m| !b.minors.contains(m)).collect();
        ask_predicates(
            cx,
            buffer,
            candidates,
            &HookErrors::Report,
            Box::new(move |cx, accepted| {
                let hooks = turn_on(cx.editor(), buffer, &accepted, true, &HookErrors::Report);
                run_hooks(cx, hooks, Box::new(|_| {}));
            }),
        );
    }
}

#[cfg(test)]
pub(crate) fn set_global_unhooked(ed: &mut Editor, mode: ModeId, on: bool) {
    let seq = next_activation(ed);
    let global = &mut ed.ext.get_or_default::<Modes>().global;
    global.retain(|(m, _)| *m != mode);
    if on {
        global.push((mode, seq));
    }
}

fn globalized(ed: &Editor) -> SmallVec<[ModeId; 4]> {
    ed.reg
        .modes
        .iter()
        .filter(|(id, d)| d.globalize.is_some() && ed.reg.modes.id(&d.name) == Some(*id))
        .map(|(id, _)| id)
        .collect()
}

type Accepted = Box<dyn FnOnce(&mut Cx<'_>, SmallVec<[ModeId; 4]>)>;

fn ask_predicates(
    cx: &mut Cx<'_>,
    buffer: BufferId,
    candidates: SmallVec<[ModeId; 4]>,
    errors: &HookErrors,
    then: Accepted,
) {
    let answers: Rc<RefCell<Vec<bool>>> = Rc::default();
    let mut hooks = VecDeque::new();
    let ed = cx.editor();
    let predicates: Vec<(ModeId, ModePredicate)> = candidates
        .iter()
        .filter_map(|&m| Some((m, ed.reg.modes.get(m)?.globalize.clone()?)))
        .collect();
    for (m, predicate) in &predicates {
        let mut scripts = Vec::new();
        script_leaves(predicate, &mut scripts);
        let what: Arc<str> = Arc::from(format!(
            "mode {} globalize",
            ed.reg.modes.get(*m).map_or("?", |d| &d.name)
        ));
        for callback in scripts {
            let answers = Rc::clone(&answers);
            let errors = errors.clone();
            let what = Arc::clone(&what);
            hooks.push_back(Hook {
                callback,
                args: vec![buffer_value(buffer)],
                then: Box::new(move |cx, result| {
                    answers.borrow_mut().push(result.as_ref().is_ok_and(truthy));
                    errors.note(cx, &what, result);
                }),
            });
        }
    }
    run_hooks(
        cx,
        hooks,
        Box::new(move |cx| {
            let ed = cx.editor();
            let Some(major) = ed.buffers.get(buffer).map(|b| b.major) else {
                return;
            };
            let answers = answers.take();
            let mut answers = answers.into_iter();
            let accepted = predicates
                .iter()
                .filter(|(_, predicate)| accepts(predicate, &ed.reg.modes, major, &mut answers))
                .map(|(m, _)| *m)
                .collect();
            then(cx, accepted);
        }),
    );
}

fn script_leaves(p: &ModePredicate, out: &mut Vec<Callback>) {
    match p {
        ModePredicate::Derived(_) | ModePredicate::Named(_) => {}
        ModePredicate::Not(inner) => script_leaves(inner, out),
        ModePredicate::Any(all) => all.iter().for_each(|p| script_leaves(p, out)),
        ModePredicate::Script(callback) => out.push(callback.clone()),
    }
}

/// Consume answers in the same depth-first order as [`script_leaves`].
fn accepts(
    p: &ModePredicate,
    modes: &Defs<ModeId, ModeDef>,
    major: ModeId,
    answers: &mut impl Iterator<Item = bool>,
) -> bool {
    match p {
        ModePredicate::Derived(m) => derived_p(modes, major, *m),
        ModePredicate::Named(name) => modes.id(name).is_some_and(|m| derived_p(modes, major, m)),
        ModePredicate::Not(inner) => !accepts(inner, modes, major, answers),
        ModePredicate::Any(all) => {
            // Every branch takes its answers, so none may be skipped.
            let each: SmallVec<[bool; 4]> = all.iter().map(|p| accepts(p, modes, major, answers)).collect();
            each.contains(&true)
        }
        ModePredicate::Script(_) => answers.next().unwrap_or(false),
    }
}

/// Local and global minors in keymap precedence order, newest first.
pub fn active_minors(ed: &Editor, buffer: BufferId) -> SmallVec<[ModeId; 8]> {
    minor_activations(ed, buffer)
        .into_iter()
        .map(|(_, m)| m)
        .collect()
}

pub(crate) fn minor_activations(ed: &Editor, buffer: BufferId) -> SmallVec<[(u64, ModeId); 8]> {
    let mut all: SmallVec<[(u64, ModeId); 8]> = SmallVec::new();
    if let Some(b) = ed.buffers.get(buffer) {
        let since = b
            .ext
            .get::<ModeSlot>()
            .map(|s| s.since.as_slice())
            .unwrap_or_default();
        let seq_of = |m: ModeId| since.iter().find(|(x, _)| *x == m).map_or(0, |&(_, seq)| seq);
        all.extend(b.minors.iter().map(|&m| (seq_of(m), m)));
    }
    if let Some(modes) = ed.ext.get::<Modes>() {
        all.extend(modes.global.iter().map(|&(m, seq)| (seq, m)));
    }
    all.sort_unstable_by_key(|&(seq, _)| Reverse(seq));
    all
}

pub(crate) fn major_activation(ed: &Editor, buffer: BufferId) -> u64 {
    ed.buffers
        .get(buffer)
        .and_then(|b| b.ext.get::<ModeSlot>())
        .map_or(0, |slot| slot.major_since)
}

pub fn activating(ed: &Editor, buffer: BufferId) -> bool {
    ed.buffers
        .get(buffer)
        .and_then(|b| b.ext.get::<ModeSlot>())
        .is_some_and(|s| s.chain.activating.get())
}

/// Transfer references on reload without running activation hooks.
pub(crate) fn rebind(ed: &mut Editor, old: ModeId, new: ModeId) {
    let swap = |m: &mut ModeId| {
        if *m == old {
            *m = new;
        }
    };
    let buffers: SmallVec<[BufferId; 8]> = ed
        .buffers
        .iter()
        .filter(|(_, b)| b.major == old || b.minors.contains(&old))
        .map(|(id, _)| id)
        .collect();
    for &buffer in &buffers {
        let Some(b) = ed.buffers.get_mut(buffer) else {
            continue;
        };
        swap(&mut b.major);
        b.minors.iter_mut().for_each(swap);
        if let Some(slot) = b.ext.get_mut::<ModeSlot>() {
            slot.globalized.iter_mut().for_each(swap);
            slot.manual.iter_mut().for_each(swap);
            slot.since.iter_mut().for_each(|(m, _)| swap(m));
        }
    }
    let mut in_force = None;
    if let Some(modes) = ed.ext.get_mut::<Modes>() {
        modes.global.iter_mut().for_each(|(m, _)| swap(m));
        for g in &mut modes.globalizations {
            swap(&mut g.mode);
            g.predicate.rebind(old, new);
        }
        in_force = modes
            .globalizations
            .iter()
            .rev()
            .find(|g| g.mode == new)
            .map(|g| g.predicate.clone());
    }
    let live: SmallVec<[ModeId; 16]> = ed
        .reg
        .modes
        .iter()
        .filter(|(id, d)| ed.reg.modes.id(&d.name) == Some(*id))
        .map(|(id, _)| id)
        .collect();
    for id in live {
        let Some(def) = ed.reg.modes.get_mut(id) else {
            continue;
        };
        if let Some(parent) = def.parent.as_mut() {
            swap(parent);
        }
        def.extra_parents.iter_mut().for_each(swap);
        if let Some(predicate) = def.globalize.as_mut() {
            predicate.rebind(old, new);
        }
        if id == new && def.globalize.is_none() {
            def.globalize = in_force.clone();
        }
    }
    ed.reg.subscriptions.rebind_mode(old, new);
    if !buffers.is_empty() {
        ed.routing_changed(RouteChange::Keymap);
    }
}

pub fn redetect(cx: &mut Cx<'_>, buffer: BufferId) -> Result<ModeId, ModeError> {
    let ed = cx.editor();
    let mode = match detect::detect_buffer(ed, buffer) {
        Some(mode) => {
            detect::detected(ed, buffer);
            mode
        }
        None => detect::plain(ed, buffer).unwrap_or(PLAIN),
    };
    automatic(cx, buffer, mode)?;
    Ok(mode)
}

/// Logs and CSV files use one line per record. Disable wrapping after the switch
/// clears buffer-local options, even if a script deferred the switch.
fn unwrap_records(cx: &mut Cx<'_>, buffer: BufferId, mode: ModeId) {
    let ed = cx.editor();
    let plain = super::named(ed, detect::TEXT_MODE) == Some(mode);
    let Some(word_wrap) = ed.reg.options.id(crate::view::view::WORD_WRAP.name) else {
        return;
    };
    if !plain || !detect::unwrapped(ed, buffer) {
        return;
    }
    let request = SetRequest {
        option: word_wrap,
        scope: OptScope::Buffer(buffer),
        value: Some(Value::Bool(false)),
        source: Source::Mode,
    };
    if let Err(err) = store::set_now(cx, request) {
        cx.editor()
            .report_error("set_mode", &CmdError::user(err.to_string()));
    }
}

/// Detect the mode as soon as text arrives, including the first chunk of a streamed load.
pub fn visited(cx: &mut Cx<'_>, buffer: BufferId) {
    let ed = cx.editor();
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let major = b.major;
    let hint = b.ext.remove::<ExtensionlessMode>();
    let mode = match detect::detect_buffer(ed, buffer) {
        Some(mode) => {
            detect::detected(ed, buffer);
            mode
        }
        None if major != PLAIN => major,
        None => hint
            .map(|h| h.0)
            .or_else(|| detect::plain(ed, buffer))
            .unwrap_or(major),
    };
    if let Err(err) = automatic(cx, buffer, mode) {
        cx.editor().report_error("set_mode", &CmdError::from(err));
        return;
    }
    let ed = cx.editor();
    if !project_settled(ed, buffer)
        && let Some(b) = ed.buffers.get_mut(buffer)
    {
        b.ext.insert(Unsettled(mode));
    }
}

struct Unsettled(ModeId);

fn explicit_major(ed: &Editor, buffer: BufferId) -> bool {
    ed.buffers
        .get(buffer)
        .and_then(|b| b.ext.get::<ModeSlot>())
        .is_some_and(|slot| slot.explicit_major)
}

fn destination_mode(ed: &mut Editor, buffer: BufferId, path: &Path) -> Option<ModeId> {
    ed.flush(buffer);
    let b = ed.buffers.get(buffer)?;
    let text = b.text().clone();
    let major = b.major;
    let mode = match detect::detect(ed, Some(path), &text) {
        Some(mode) => {
            detect::detected(ed, buffer);
            mode
        }
        None => detect::plain_file(ed, buffer).unwrap_or(PLAIN),
    };
    (mode != major).then_some(mode)
}

/// Give pre-save hooks the destination mode and its options. Run setup
/// and teardown only once, on the real buffer after publication.
pub(crate) fn stage_save_as(ed: &mut Editor, source: BufferId, stage: BufferId, path: &Path) {
    if explicit_major(ed, source) {
        if detect::plain_fallback(ed, source) {
            detect::plain_file(ed, stage);
        }
    } else if let Some(mode) = destination_mode(ed, stage, path) {
        assign_major(ed, stage, mode);
    }
}

pub(crate) fn saved_as(cx: &mut Cx<'_>, buffer: BufferId, path: &Path) {
    // The hooks may have changed a mode cookie.
    if !explicit_major(cx.editor(), buffer)
        && let Some(mode) = destination_mode(cx.editor(), buffer, path)
        && let Err(err) = automatic(cx, buffer, mode)
    {
        cx.editor().report_error("set_mode", &CmdError::from(err));
    }
    let ed = cx.editor();
    let pending = !explicit_major(ed, buffer) && !project_settled(ed, buffer);
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.ext.remove::<Unsettled>();
        if pending {
            b.ext.insert(Unsettled(b.major));
        }
    }
}

/// Project settings can arrive after file detection. Recheck `mode.files` only until
/// the project settles, and preserve any intervening mode change.
pub(crate) fn project_known(cx: &mut Cx<'_>, buffer: BufferId) {
    let ed = cx.editor();
    let settled = project_settled(ed, buffer);
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let Some(&Unsettled(detected)) = b.ext.get::<Unsettled>() else {
        return;
    };
    let unchanged = b.major == detected && !b.ext.get::<ModeSlot>().is_some_and(|slot| slot.explicit_major);
    if settled || !unchanged {
        b.ext.remove::<Unsettled>();
    }
    if !unchanged {
        return;
    }
    let Some(mode) = detect::detect_buffer(ed, buffer) else {
        return;
    };
    detect::detected(ed, buffer);
    if mode == detected {
        return;
    }
    if let Err(err) = automatic(cx, buffer, mode) {
        cx.editor().report_error("set_mode", &CmdError::from(err));
        return;
    }
    if !settled && let Some(b) = cx.editor().buffers.get_mut(buffer) {
        b.ext.insert(Unsettled(mode));
    }
}

pub(crate) fn project_loaded(cx: &mut Cx<'_>, root: &Path) {
    let ed = cx.editor();
    let buffers: SmallVec<[BufferId; 8]> = ed
        .buffers
        .iter()
        .filter(|(_, b)| b.ext.get::<Unsettled>().is_some() || takes_defaults(b))
        .filter(|&(id, _)| {
            context(ed, id)
                .and_then(|c| c.project.as_ref())
                .is_some_and(|project| project.dir == root)
        })
        .map(|(id, _)| id)
        .collect();
    for buffer in buffers {
        project_known(cx, buffer);
        // Project defaults can arrive after detection, even without a mode change.
        new_file_meta_of(cx.editor(), buffer);
    }
}

fn mode_value(ed: &Editor, m: ModeId) -> Value {
    ed.reg
        .modes
        .get(m)
        .map_or(Value::Nil, |d| Value::Str(Arc::clone(&d.name)))
}

fn buffer_value(buffer: BufferId) -> Value {
    Value::Handle(Handle::Buffer(buffer))
}

fn id_name(m: ModeId) -> Arc<str> {
    Arc::from(format!("#{}", m.0))
}

/// File visits call [`visited`] once the text is in, so activation needs no registration here.
pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[test]
fn replacing_and_restoring_globalization_updates_open_buffers() {
    use super::def::tests::def;

    let t = crate::server::tests::TestCore::new();
    t.update(|cx| {
        let ed = cx.editor();
        let buffer = ed.views[ed.focused_view(ed.focused_frame().unwrap()).unwrap()].buffer;
        let unit = ed.units.open("minor");
        let owner = (unit, OwnerClass::User);
        let mode = Registrar::new(ed, unit, owner.1)
            .mode(def("auto", ModeKind::Minor { global: false }, None, &[]))
            .unwrap();
        let off = ModePredicate::Any(vec![]);
        let on = ModePredicate::Not(Box::new(off.clone()));
        let a = globalize(cx, owner, mode, on, HookErrors::Report).unwrap();
        let enabled = |ed: &crate::Editor| ed.buffers.get(buffer).unwrap().minors.contains(&mode);
        assert!(enabled(cx.editor()));
        let b = globalize(cx, owner, mode, off, HookErrors::Report).unwrap();
        assert!(!enabled(cx.editor()));
        unglobalize(cx, b);
        assert!(enabled(cx.editor()));
        set_minor(cx, buffer, mode, true, HookErrors::Report).unwrap();
        unglobalize(cx, a);
        assert!(enabled(cx.editor()));
    });
}
