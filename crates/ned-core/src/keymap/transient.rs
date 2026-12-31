// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Transient keymaps take priority, newest first. Resolution marks ended entries under
//! `AsyncCx::read`. The prefix source pops them and fires `on_exit` before the command
//! runs, even before a read-only refusal. Push and pop must invalidate terminal routing.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::{BufferId, CommandId, InvocationId, KeymapId, TimerId, ViewId};
use smallvec::SmallVec;

use super::Engine;
use super::map::{Binding, KeyScript};
use super::resolve::Unresolved;
use crate::command::{CmdResult, CommandPlace};
use crate::cx::{AsyncCx, Cx};
use crate::editor::{Editor, RouteChange};
use crate::registry::{RegisterError, Registrar};
use crate::value::{Callback, Value};
use crate::view::{View, ViewRole};

/// Ids increase and are never reused, so a stale id pops nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TransientId(pub u64);

#[derive(Clone)]
pub enum Keep {
    /// Ends on the next completed sequence even if a newer transient stays.
    OneShot,
    /// Compare the winning binding before remapping. The command picker defers
    /// this decision until [`finish_command_choice`].
    WhileInMap,
    /// Checked even when the sequence runs no command.
    Pred(Rc<dyn Fn(&Editor) -> bool>),
    /// False, an error or an interrupt ends the transient.
    Script(Rc<dyn KeyScript>),
}

impl fmt::Debug for Keep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Keep::OneShot => f.write_str("OneShot"),
            Keep::WhileInMap => f.write_str("WhileInMap"),
            Keep::Pred(_) => f.write_str("Pred(..)"),
            Keep::Script(script) => write!(f, "Script({})", script.origin()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Transient {
    pub keymap: KeymapId,
    pub keep: Keep,
    /// Idle time since the last key. An unreachable deadline disables the timeout.
    pub timeout: Option<Duration>,
    /// Fires once after removal. Rust callbacks run inline, scripts after the editor borrow ends.
    pub on_exit: Option<Callback>,
    pub echo: Option<Arc<str>>,
}

pub fn push_transient(cx: &mut Cx<'_>, t: Transient) -> TransientId {
    let ed = cx.editor();
    let view = ed.focused_frame().and_then(|frame| ed.focused_view(frame));
    push_in(cx, t, Scope::Shared(view))
}

/// [`push_transient`] for `view` alone. The view need not have focus yet.
pub fn push_transient_for(cx: &mut Cx<'_>, t: Transient, view: ViewId) -> TransientId {
    push_in(cx, t, Scope::Only(view))
}

/// If the command closes a prompt, its repeat keys belong to the window receiving the next key.
pub fn push_repeat(cx: &mut Cx<'_>, inv: InvocationId, t: Transient) -> TransientId {
    let id = push_transient(cx, t);
    crate::prompt::launch::leaves_repeat(cx.editor(), inv, id);
    id
}

pub(crate) fn move_to(ed: &mut Editor, id: TransientId, view: ViewId) {
    let engine = ed.ext.get_mut::<Engine>();
    if let Some(entry) = engine.and_then(|e| e.transients.entry_mut(id)) {
        entry.scope = match entry.scope {
            Scope::Shared(_) => Scope::Shared(Some(view)),
            Scope::Only(_) => Scope::Only(view),
        };
    }
}

fn push_in(cx: &mut Cx<'_>, mut t: Transient, scope: Scope) -> TransientId {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    // `KeyNames` expands `\[command]` using the bindings in force before the transient joins the stack.
    if let Some(echo) = t.echo.as_ref().filter(|echo| echo.contains("\\[")) {
        let named = super::describe::KeyNames::here(ed).substitute(echo).into_owned();
        t.echo = Some(Arc::from(named));
    }
    let (timeout, echo) = (t.timeout, t.echo.clone());
    let id = Engine::of_mut(ed).transients.push(t, now, scope);
    if let Some(due) = timeout.and_then(|after| now.checked_add(after)) {
        arm_timeout(ed, id, due);
    }
    if let Some(echo) = echo {
        show_echo(ed, echo);
    }
    ed.routing_changed(RouteChange::Transient);
    id
}

pub fn pop_transient(cx: &mut Cx<'_>, id: TransientId) {
    let ed = cx.editor();
    let Some(ended) = ed.ext.get_mut::<Engine>().and_then(|e| e.transients.remove(id)) else {
        return;
    };
    if let Some(timer) = ended.timer {
        ed.timers.cancel(timer);
    }
    if let Some(echo) = &ended.t.echo {
        ed.clear_echo_if(echo);
    }
    ed.routing_changed(RouteChange::Transient);
    if let Some(on_exit) = &ended.t.on_exit {
        cx.fire(on_exit, Vec::new(), None);
    }
}

/// One-shots and prefix arguments typed in a closing prompt must not escape to the next view.
pub(crate) fn end_one_shots(cx: &mut Cx<'_>, view: ViewId) {
    let Some(engine) = cx.editor().ext.get::<Engine>() else {
        return;
    };
    let ended: SmallVec<[TransientId; 2]> = engine
        .transients
        .live()
        .filter(|e| {
            matches!(e.scope, Scope::Shared(Some(v)) | Scope::Only(v) if v == view)
                && matches!(e.t.keep, Keep::OneShot)
        })
        .map(|e| e.id)
        .collect();
    for id in ended {
        super::prefix_arg::drop_with(cx, id);
        pop_transient(cx, id);
    }
}

pub fn is_active(ed: &Editor, id: TransientId) -> bool {
    Engine::of(ed).is_some_and(|e| e.transients.active().iter().any(|(active, _)| *active == id))
}

/// A transient may read text without changing the buffer's modal state.
pub fn allow_ime(ed: &mut Editor, id: TransientId, view: ViewId, buffer: BufferId) {
    if let Some(entry) = Engine::of_mut(ed).transients.entry_mut(id) {
        entry.ime = Some((view, buffer));
    }
}

pub(crate) fn ime_owner(ed: &Editor, view: &View) -> Option<TransientId> {
    let entry = Engine::of(ed)?
        .transients
        .for_view(ed, Some(view.id))
        .find(|entry| entry.ime == Some((view.id, view.buffer)))?;
    ed.frames
        .iter()
        .any(|(id, frame)| frame.focused && ed.focused_view(id) == Some(view.id))
        .then_some(entry.id)
}

pub(crate) fn taking_keys(ed: &Editor, view: ViewId) -> SmallVec<[TransientId; 4]> {
    let engine = Engine::of(ed);
    let taking = engine.map(|e| e.transients.taking_keys(ed, Some(view)));
    taking.into_iter().flatten().map(|(id, _)| id).collect()
}

/// Whether any transient is active. The UI must not send keys past the core then (`TermRoute`).
pub fn transients_active(ed: &Editor) -> bool {
    Engine::of(ed).is_some_and(|e| !e.transients.active().is_empty())
}

/// Removing the sequence and its prefixes would leave any other consumed maps active on replay.
pub(crate) fn ended_besides_prefixes(ed: &Editor, prefix: Option<TransientId>) -> bool {
    Engine::of(ed).is_some_and(|engine| {
        engine
            .transients
            .ended
            .borrow()
            .iter()
            .any(|&id| Some(id) != engine.prefix.transient && Some(id) != prefix)
    })
}

/// Excludes one-shot prefix arguments and repeat maps.
pub(crate) fn interaction_ended(ed: &Editor) -> bool {
    Engine::of(ed).is_some_and(|engine| {
        let ended = engine.transients.ended.borrow();
        engine
            .transients
            .stack
            .iter()
            .any(|e| ended.contains(&e.id) && !matches!(e.t.keep, Keep::OneShot))
    })
}

fn asks_for_command_here(ed: &Editor, binding: &Binding) -> bool {
    let Binding::Command(call) = binding else {
        return false;
    };
    call.args.is_none()
        && ed
            .reg
            .commands
            .id(&call.name)
            .and_then(|id| ed.reg.commands.get(id))
            .is_some_and(|def| {
                def.args.iter().any(|arg| {
                    matches!(
                        arg,
                        crate::command::ArgSpec::Command {
                            query: crate::command::CommandQuery::Here,
                            ..
                        }
                    )
                })
            })
}

/// Use the view that opened the picker to decide which transients survive.
/// A command can belong to the interaction by declaration even after its key is unbound.
pub fn finish_command_choice(core: &AsyncCx, view: ViewId, command: CommandId) -> CmdResult {
    let ended = core.read(|r| {
        let ed = r.editor();
        let mut ended = SmallVec::<[TransientId; 2]>::new();
        let Some(engine) = Engine::of(ed) else {
            return ended;
        };
        let Some(def) = ed.reg.commands.get(command) else {
            return ended;
        };
        let mut keys = None;
        for entry in engine.transients.for_view(ed, Some(view)) {
            if !matches!(entry.t.keep, Keep::WhileInMap) {
                break;
            }
            let map = entry.t.keymap;
            if crate::menu::engine::inspecting(ed, map, &def.name) {
                break;
            }
            if let CommandPlace::States(names) = &def.place
                && super::resolve::walk(ed, &[map]).iter().any(|&id| {
                    ed.reg
                        .keymaps
                        .get(id)
                        .is_some_and(|km| names.iter().any(|name| name == &*km.name))
                })
            {
                break;
            }
            let bound = keys.get_or_insert_with(|| super::describe::where_is(r, core, view, command));
            if bound
                .placements
                .iter()
                .any(|p| p.layer.kind == super::layer::LayerKind::Transient(entry.id))
            {
                break;
            }
            ended.push(entry.id);
        }
        ended
    })?;
    if !ended.is_empty() {
        core.update(|cx| {
            for id in ended {
                pop_transient(cx, id);
            }
        })?;
    }
    Ok(())
}

pub(crate) trait Sequence {
    /// The binding that won, before the remap pass (`None`: nothing bound the sequence).
    fn winner(&self) -> Option<&Binding>;

    fn effective(&self) -> Option<&Binding> {
        self.winner()
    }

    fn own_binding(&self, keymap: KeymapId) -> Option<Binding>;

    fn script_holds(&self, f: &dyn KeyScript) -> bool;
}

/// Restore the newest remaining echo because dispatch clears the echo area before a command.
pub(crate) fn settle_completed(cx: &mut Cx<'_>) {
    if end_ended(cx)
        && let Some(echo) = newest_echo(cx.editor())
    {
        show_echo(cx.editor(), echo);
    }
}

/// For unclaimed sequences, restore the echo only if no message would be lost.
pub(crate) fn settle_unclaimed(cx: &mut Cx<'_>) {
    if !end_ended(cx) {
        return;
    }
    let ed = cx.editor();
    let empty = ed
        .focused_frame()
        .and_then(|f| ed.frames.get(f))
        .is_some_and(|f| f.echo.message.is_none() && f.echo.held.is_none());
    if empty && let Some(echo) = newest_echo(ed) {
        show_echo(ed, echo);
    }
}

/// Return whether the stack had entries, even if none ended, so dispatch can restore the echo.
fn end_ended(cx: &mut Cx<'_>) -> bool {
    let Some(transients) = cx.editor().ext.get_mut::<Engine>().map(|e| &mut e.transients) else {
        return false;
    };
    if transients.stack.is_empty() {
        return false;
    }
    let ended = transients.ended.get_mut().clone();
    for id in ended {
        pop_transient(cx, id);
    }
    true
}

fn newest_echo(ed: &Editor) -> Option<Arc<str>> {
    let view = ed.focused_view(ed.focused_frame()?)?;
    Engine::of(ed)?
        .transients
        .for_view(ed, Some(view))
        .find_map(|e| e.t.echo.clone())
}

/// Resolution may update the cells under `AsyncCx::read`. Stack changes wait for `update`.
#[derive(Default)]
pub(crate) struct Transients {
    latest: u64,
    stack: Vec<Entry>,
    sequences: Cell<u64>,
    /// Transients a completed sequence ended that are still on the stack, newest first.
    ended: RefCell<SmallVec<[TransientId; 2]>>,
    report: RefCell<Option<Unresolved>>,
    last_key: Option<Instant>,
}

impl Transients {
    fn push(&mut self, t: Transient, now: Instant, scope: Scope) -> TransientId {
        self.latest += 1;
        let id = TransientId(self.latest);
        self.stack.push(Entry {
            id,
            t,
            pushed: now,
            timer: None,
            scope,
            ime: None,
        });
        id
    }

    fn remove(&mut self, id: TransientId) -> Option<Entry> {
        let at = self.stack.iter().position(|e| e.id == id)?;
        self.ended.get_mut().retain(|e| *e != id);
        Some(self.stack.remove(at))
    }

    pub(crate) fn active(&self) -> SmallVec<[(TransientId, KeymapId); 4]> {
        self.live().map(|e| (e.id, e.t.keymap)).collect()
    }

    pub(crate) fn taking_keys(
        &self,
        ed: &Editor,
        to: Option<ViewId>,
    ) -> SmallVec<[(TransientId, KeymapId); 4]> {
        self.for_view(ed, to).map(|e| (e.id, e.t.keymap)).collect()
    }

    fn for_view(&self, ed: &Editor, to: Option<ViewId>) -> impl Iterator<Item = &Entry> {
        let is_prompt = move |view| ed.views.get(view).is_some_and(|v| v.role == ViewRole::Prompt);
        self.live().filter(move |e| match (e.scope, to) {
            (Scope::Only(from), Some(to)) => from == to,
            (Scope::Shared(Some(from)), Some(to)) if from != to => {
                !is_prompt(from)
                    && !is_prompt(to)
                    && ed
                        .frame_showing(from)
                        .is_some_and(|frame| ed.frame_showing(to) == Some(frame))
            }
            _ => true,
        })
    }

    fn live(&self) -> impl Iterator<Item = &Entry> {
        // A copy of the few ended ids: no cell stays borrowed while the caller iterates.
        let ended = self.ended.borrow().clone();
        self.stack.iter().rev().filter(move |e| !ended.contains(&e.id))
    }

    /// A newer transient that stays protects older ones except one-shots.
    /// Skip keep rules for entries that sat out this sequence.
    pub(crate) fn complete(
        &self,
        ed: &Editor,
        to: Option<ViewId>,
        seq: &dyn Sequence,
        report: Option<Unresolved>,
    ) -> bool {
        // No cell stays borrowed while a rule runs: a script predicate may look keys up meanwhile.
        let mut ended: SmallVec<[TransientId; 2]> = SmallVec::new();
        let mut a_newer_one_stays = false;
        for entry in self.for_view(ed, to) {
            let (id, keymap) = (entry.id, entry.t.keymap);
            let stays = match &entry.t.keep {
                Keep::OneShot => false,
                _ if a_newer_one_stays => true,
                Keep::WhileInMap => seq.winner().is_some_and(|binding| {
                    seq.own_binding(keymap).is_some_and(|own| own.same(binding))
                        || seq.effective().is_some_and(|effective| {
                            asks_for_command_here(ed, effective)
                                || matches!(effective, Binding::Command(call)
                                    if crate::menu::engine::inspecting(ed, keymap, &call.name))
                        })
                }),
                Keep::Pred(holds) => holds(ed),
                Keep::Script(f) => seq.script_holds(f.as_ref()),
            };
            if stays {
                a_newer_one_stays = true;
            } else {
                ended.push(id);
            }
        }
        self.sequences.set(self.sequences.get() + 1);
        *self.report.borrow_mut() = report;
        self.ended.borrow_mut().extend(ended.iter().copied());
        !ended.is_empty()
    }

    pub(crate) fn sequences(&self) -> u64 {
        self.sequences.get()
    }

    pub(crate) fn has_ended(&self) -> bool {
        !self.ended.borrow().is_empty()
    }

    pub(crate) fn take_report(&mut self) -> Option<Unresolved> {
        self.report.get_mut().take()
    }

    fn entry_mut(&mut self, id: TransientId) -> Option<&mut Entry> {
        self.stack.iter_mut().find(|e| e.id == id)
    }
}

#[derive(Clone, Copy)]
enum Scope {
    /// Ordinary windows in a frame share keys. Prompts keep their own. Without a view all keys count.
    Shared(Option<ViewId>),
    Only(ViewId),
}

struct Entry {
    id: TransientId,
    t: Transient,
    /// The last key may predate this push, so idle time starts no earlier than this.
    pushed: Instant,
    timer: Option<TimerId>,
    scope: Scope,
    ime: Option<(ViewId, BufferId)>,
}

impl Entry {
    fn deadline(&self, last_key: Option<Instant>) -> Option<Instant> {
        let idle_since = last_key.map_or(self.pushed, |key| key.max(self.pushed));
        idle_since.checked_add(self.t.timeout?)
    }
}

pub(crate) fn last_key(ed: &Editor) -> Option<Instant> {
    Engine::of(ed)?.transients.last_key
}

/// Input can run before an overdue timer. End idle maps before this key restarts their clocks.
pub(crate) fn key_arrived(cx: &mut Cx<'_>) {
    let now = cx.services().clock.now();
    let Some(engine) = cx.editor().ext.get_mut::<Engine>() else {
        return;
    };
    let transients = &mut engine.transients;
    let previous = transients.last_key.replace(now);
    if transients.stack.is_empty() {
        return;
    }
    let expired: SmallVec<[TransientId; 2]> = transients
        .live()
        .filter(|entry| entry.deadline(previous).is_some_and(|due| due <= now))
        .map(|entry| entry.id)
        .collect();
    for id in expired {
        pop_transient(cx, id);
    }
}

fn arm_timeout(ed: &mut Editor, id: TransientId, due: Instant) {
    let timer = ed.timers.add(due, None, timeout_callback(id));
    if let Some(entry) = ed
        .ext
        .get_mut::<Engine>()
        .and_then(|e| e.transients.entry_mut(id))
    {
        entry.timer = Some(timer);
    }
}

fn timeout_callback(id: TransientId) -> Callback {
    Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
        expire(cx, id);
        Ok(Value::Nil)
    }))
}

fn expire(cx: &mut Cx<'_>, id: TransientId) {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let Some(transients) = ed.ext.get_mut::<Engine>().map(|e| &mut e.transients) else {
        return;
    };
    let last_key = transients.last_key;
    let Some(entry) = transients.entry_mut(id) else {
        return;
    };
    entry.timer = None;
    match entry.deadline(last_key) {
        Some(due) if due <= now => pop_transient(cx, id),
        Some(due) => arm_timeout(ed, id, due),
        None => {}
    }
}

/// Transient echoes stay out of `Messages`.
fn show_echo(ed: &mut Editor, echo: Arc<str>) {
    if let Some(frame) = ed.focused_frame() {
        crate::prompt::echo::post(ed, frame, echo, None);
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use rustc_hash::FxHashMap;

    use super::*;

    fn stack(ed: &mut Editor, keymap: KeymapId, keep: Keep) -> TransientId {
        let t = Transient {
            keymap,
            keep,
            timeout: None,
            on_exit: None,
            echo: None,
        };
        Engine::of_mut(ed)
            .transients
            .push(t, Instant::now(), Scope::Shared(None))
    }

    fn complete(ed: &Editor, seq: &Seq, report: Option<Unresolved>) -> bool {
        Engine::of(ed).is_some_and(|e| e.transients.complete(ed, None, seq, report))
    }

    #[derive(Default)]
    struct Seq {
        effective: Option<Binding>,
        winner: Option<Binding>,
        own: FxHashMap<KeymapId, Binding>,
    }

    impl Sequence for Seq {
        fn winner(&self) -> Option<&Binding> {
            self.winner.as_ref()
        }

        fn effective(&self) -> Option<&Binding> {
            self.effective.as_ref().or(self.winner())
        }

        fn own_binding(&self, keymap: KeymapId) -> Option<Binding> {
            self.own.get(&keymap).cloned()
        }

        fn script_holds(&self, _f: &dyn KeyScript) -> bool {
            false
        }
    }

    #[test]
    fn shared_transients_stay_in_their_frame() {
        let t = crate::server::tests::TestCore::new();
        t.update(|cx| {
            let ed = cx.editor();
            let owner = ed.focused_frame().unwrap();
            let from = ed.focused_view(owner).unwrap();
            let id = stack(ed, KeymapId(100), Keep::WhileInMap);
            move_to(ed, id, from);
            let buffer = ed.views[from].buffer;
            crate::view::tab::new_tab(ed, owner, None, buffer).unwrap();
            let sibling = ed.focused_view(owner).unwrap();
            assert!(taking_keys(ed, sibling).contains(&id));
            let frame = ed.create_frame(buffer, (640, 480), 1.0);
            let other = ed.focused_view(frame).unwrap();
            assert!(!taking_keys(ed, other).contains(&id));
            assert!(taking_keys(ed, from).contains(&id));
        });
    }

    #[test]
    fn one_shot_exit_cannot_see_another_expired_map() {
        let t = crate::server::tests::TestCore::new();
        t.update(|cx| {
            let older = stack(cx.editor(), KeymapId(100), Keep::OneShot);
            let seen = Rc::new(std::cell::Cell::new(None));
            let log = seen.clone();
            push_transient(
                cx,
                Transient {
                    keymap: KeymapId(101),
                    keep: Keep::OneShot,
                    timeout: None,
                    echo: None,
                    on_exit: Some(Callback::Rust(Rc::new(move |cx, _| {
                        log.set(Some(is_active(cx.editor(), older)));
                        Ok(crate::value::Value::Nil)
                    }))),
                },
            );
            assert!(complete(cx.editor(), &Seq::default(), None));
            end_ended(cx);
            assert_eq!(seen.get(), Some(false));
        });
    }

    #[test]
    fn a_remap_into_or_out_of_the_command_picker_controls_deferral() {
        use crate::command::{ArgSpec, CommandDef, CommandQuery, Handler};
        let t = crate::server::tests::TestCore::new();
        t.update(|cx| {
            let ed = cx.editor();
            let unit = ed.units.open("picker");
            Registrar::new(ed, unit, crate::registry::OwnerClass::User)
                .command(
                    CommandDef::anywhere("test.pick", "Pick a command.", Handler::Sync(|_, _, _| Ok(())))
                        .with_args([ArgSpec::Command {
                            prompt: "Pick: ".into(),
                            query: CommandQuery::Here,
                        }]),
                )
                .unwrap();
            let id = stack(ed, KeymapId(100), Keep::WhileInMap);
            let mut seq = Seq {
                winner: Some(Binding::command("test.a")),
                effective: Some(Binding::command("test.pick")),
                ..Default::default()
            };
            assert!(!complete(ed, &seq, None));
            assert!(is_active(ed, id));
            std::mem::swap(&mut seq.winner, &mut seq.effective);
            assert!(complete(ed, &seq, None));
        });
    }
}
