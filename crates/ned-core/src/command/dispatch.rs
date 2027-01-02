// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Hold the input gate before the first foreground poll. Each poll that returns normally
//! commits its segment. Nested calls share the outer id and transactions and leave the gate alone.
//! Hooks run in installation order. Those taking a [`Cx`] run with the editor borrowed
//! and must never call Lua directly.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt;
use std::panic::AssertUnwindSafe;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use futures_util::FutureExt;
use futures_util::future::LocalBoxFuture;
use ned_base::budget::{self, SpanId};
use ned_base::{
    BufferId, CancelToken, CommandId, ErrorKind, FrameId, InputSeq, InvocationId, KeymapId, PromptId,
    ScriptRef, ViewId, trace,
};
use ned_display::{
    Hit, InputEvent, InputOrigin, Key, KeyCode, KeyInput, KeyOrText, KeySeq, PointerKind, TextSource,
};
use ned_platform::ImeCommitPolicy;
use smallvec::SmallVec;

use super::args::{self, ArgResolver, ArgValue, Args};
use super::def::{CmdError, CmdFlags, CmdOutcome, CmdResult, CommandDef, Handler, Outcome};
use super::history::{CommandHistory, Repeatable};
use super::invocation::{Invocation, InvokeOrigin, Prefix};
use super::lazy::{self, LazyPackage, Target, target_at};
use crate::cx::{AsyncCx, Cx};
use crate::edit::commit;
use crate::edit::open_tx::{Checkpoint, TxOwner};
use crate::editor::{Editor, RouteChange};
use crate::event::kinds::EventKind;
use crate::keymap::map::{CommandCall, PrefixScale};
use crate::keymap::prefix_arg;
use crate::keymap::repeat;
use crate::keymap::resolve::{self, LookupOpts, Outcome as Looked, Resolution};
use crate::keymap::transient::{self, TransientId};
use crate::list::grammar::RowWait;
use crate::prompt::launch::{self, Carry, Launch};
use crate::registry::{RegisterError, Registrar};
use crate::runtime::supervisor::{Stopwatch, WorkName};
use crate::runtime::task::{self, TaskScope};
use crate::select::each::{run_each, run_each_script};
use crate::select::ops;
use crate::value::{ScriptError, Value};
use crate::view::pointer::HitFrame;

#[derive(Clone, Debug)]
pub struct ResolvedCall {
    pub command: CommandId,
    pub keys: KeySeq,
    pub origin: InvokeOrigin,
    /// Replayed holders never expire.
    pub input: InputOrigin,
    /// Supplied arguments bypass the declared ones.
    pub args: Option<Args>,
    /// With `None`, an outermost invocation takes the pending prefix.
    pub prefix: Option<Prefix>,
    pub shift_translated: bool,
    pub frame: FrameId,
    pub view: ViewId,
    pub press: Option<Arc<KeyInput>>,
}

impl ResolvedCall {
    pub(crate) fn mouse(
        ed: &Editor,
        name: &str,
        args: Option<Args>,
        frame: FrameId,
        view: ViewId,
    ) -> Option<ResolvedCall> {
        Some(ResolvedCall {
            command: ed.reg.commands.id(name)?,
            keys: KeySeq::Keys(SmallVec::new()),
            origin: InvokeOrigin::Mouse,
            input: InputOrigin::Interactive,
            args,
            // A prefix typed before the press stays for the next key.
            prefix: Some(Prefix::None),
            shift_translated: false,
            frame,
            view,
            press: None,
        })
    }
}

struct Plan {
    inv: Invocation,
    entry: Option<task::Nested>,
    rows: Option<RowWait>,
    def: CommandDef,
    args: Option<Args>,
    nested: bool,
    /// The prompt it acts in. A launcher can start in a prompt and act in the window behind it.
    prompt: Option<PromptId>,
}

struct Ran {
    args: Option<Args>,
    result: CmdResult,
    automatic_region: Option<BufferId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Interrupted {
    Nothing,
    /// A prefix binding can still claim this key before it reaches the worker.
    PendingPrefix,
    /// Work that offered the key as its cancel.
    Worker,
    /// A macro replay, which takes the whole press.
    Replay,
}

struct Wait {
    package: Rc<dyn LazyPackage>,
    command: CommandId,
    keys: KeySeq,
    spot: Spot,
}

#[derive(Debug, PartialEq, Eq)]
struct Spot {
    target: Target,
    transients: SmallVec<[TransientId; 4]>,
}

impl Spot {
    fn of(ed: &Editor, view: ViewId) -> Spot {
        Spot {
            target: target_at(ed, view),
            transients: transient::taking_keys(ed, view),
        }
    }
}

/// Record the event only after loading, since the package can change its binding.
#[derive(Debug)]
struct Waiting {
    event: InputEvent,
    pending: SmallVec<[Key; 4]>,
    typed: SmallVec<[Key; 4]>,
    pending_at: Option<(FrameId, ViewId)>,
    spot: Spot,
    /// Message when loading succeeds but the event can no longer run.
    again: Arc<str>,
    loaded: Rc<RefCell<Option<CmdResult>>>,
    /// Input handled during loading invalidates the waiting event.
    overtaken: bool,
}

/// Release the gate even if the load task is dropped.
struct LoadEnd {
    core: AsyncCx,
    id: InvocationId,
    loaded: Rc<RefCell<Option<CmdResult>>>,
}

impl Drop for LoadEnd {
    fn drop(&mut self) {
        self.loaded.borrow_mut().get_or_insert(Err(CmdError::Cancelled));
        self.core.runtime().gate.finish(self.id);
    }
}

#[derive(Debug, Default)]
pub struct Dispatcher {
    pending: SmallVec<[Key; 4]>,
    /// The pending prefix as typed: `pending` holds the keys that `keys.fallbacks` put in their place.
    typed: SmallVec<[Key; 4]>,
    pending_at: Option<(FrameId, ViewId)>,
    waiting: Option<Waiting>,
    ime_commits: ImeCommitPolicy,
    hit_frame: Option<HitFrame>,
}

impl Dispatcher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn prefix_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn input(&mut self, core: &AsyncCx, ev: InputEvent) {
        let _span = budget::span(SpanId::InputDispatch);
        let moved = matches!(
            ev,
            InputEvent::Pointer {
                kind: PointerKind::Move,
                ..
            }
        );
        // Only pointer movement can reuse a stale hit's frame. Other input can change it.
        let mut hit_frame = self.hit_frame.take().filter(|_| moved);
        if let InputEvent::Pointer {
            kind: kind @ (PointerKind::Press { .. } | PointerKind::Release { .. }),
            ..
        } = ev
            && core
                .update(|cx| crate::list::mouse::spent(cx.editor(), kind))
                .unwrap_or(false)
        {
            return;
        }
        // The UI can still have queued panel input when the hide request makes the editor current.
        if matches!(
            ev,
            InputEvent::Key {
                origin: InputOrigin::Interactive,
                ..
            } | InputEvent::Text {
                source: TextSource::Ime,
                ..
            } | InputEvent::Preedit { .. }
        ) && core
            .read(|r| crate::server::quick_hiding(r.editor()))
            .unwrap_or(false)
        {
            return;
        }
        if !core.runtime().gate.is_idle() {
            crate::prompt::choice::yield_to_input(core, &ev);
        }
        if self.waiting.is_some() && acts(&ev) {
            self.overtake(core);
        }
        // An unbound press or a frame switch can move point without running a command.
        // Focus changes made by a command itself don't pass through input dispatch.
        let input = match &ev {
            InputEvent::Key { .. } | InputEvent::Focus { .. } | InputEvent::Wheel { .. } => true,
            InputEvent::Preedit { text, .. } => !text.is_empty(),
            _ => acts(&ev),
        };
        if input {
            let rt = core.runtime();
            let typing = matches!(
                ev,
                InputEvent::Key { .. } | InputEvent::Text { .. } | InputEvent::Preedit { .. }
            );
            rt.running.borrow_mut().note_input(typing.then_some(&rt.gate));
            // A process may switch off echo without printing anything. Check
            // before key lookup, macro recording and the recent-key log.
            if typing && !rt.gate.is_idle() {
                core.update_unborrowed(crate::prompt::buffer::sync_secrets);
            }
        }
        match ev {
            InputEvent::Key {
                bypassed: true,
                chord,
                origin,
                ..
            } => {
                // The UI already sent the key to the focused terminal. Clear the echo as [t] would.
                core.update_unborrowed(|cx| {
                    cx.editor().note_input();
                    cx.editor().clear_echo();
                });
                if self.typed_interrupt(core, &chord, origin, None) == Interrupted::Replay {
                    self.failed_keys(core, "Cancelled".into());
                }
            }
            InputEvent::Key {
                interrupt: Some(_), ..
            } => {
                // A queued launcher may have started replay after the UI bumped the generation.
                core.update_unborrowed(|cx| {
                    cx.editor().note_input();
                    crate::view::pointer::cancel_drag(cx.editor());
                    super::kbd_macro::stop_replay(cx);
                });
                self.clear_prefix(core);
            }
            InputEvent::Key {
                key, chord, origin, ..
            } => {
                if let Some(wait) = self.key(core, Some(&key), &chord, origin, None) {
                    let event = InputEvent::Key {
                        seq: InputSeq::default(),
                        key,
                        chord,
                        interrupt: None,
                        bypassed: false,
                        origin,
                    };
                    self.set_aside(core, event, wait);
                }
            }
            InputEvent::KeyUp { press } => core.update_unborrowed(|cx| {
                if let Some(router) = cx.editor().reg.hooks.term_router.clone() {
                    router.key_released(cx.editor(), press);
                }
            }),
            InputEvent::Text { text, source, .. } => {
                // Terminals need a press for IME commits, even a single character.
                let press = (source == TextSource::Ime).then(|| KeyInput::text_only(&text));
                if press.is_some() {
                    // Clear preedit with the commit so the text never appears twice.
                    let mut deliver = false;
                    core.update_unborrowed(|cx| {
                        let ed = cx.editor();
                        deliver = self.destination(ed, Some(source)).is_some_and(|(_, view, _)| {
                            crate::decor::preedit::Compositions::accepts_commit(ed, view)
                        });
                        if let Some(sink) = cx.editor().reg.hooks.dispatch.preedit.clone() {
                            sink.preedit(cx, "", None);
                        }
                    });
                    if !deliver {
                        return;
                    }
                }
                let typed = KeyOrText::Text(text);
                let origin = InputOrigin::Interactive;
                if let Some(wait) = self.key(core, press.as_ref(), &typed, origin, Some(source))
                    && let KeyOrText::Text(text) = typed
                {
                    let seq = InputSeq::default();
                    self.set_aside(core, InputEvent::Text { seq, text, source }, wait);
                }
            }
            InputEvent::Focus { frame, focused } => {
                core.update_unborrowed(|cx| {
                    let ed = cx.editor();
                    if focused {
                        // The next key can precede the old window's focus loss in this batch.
                        if !crate::server::focus_frame(ed, frame) {
                            return;
                        }
                    } else {
                        let Some(f) = ed.frames.get_mut(frame).filter(|f| f.focused) else {
                            return;
                        };
                        f.focused = false;
                        ed.routing_changed(RouteChange::Focus);
                        ed.queue_event(EventKind::FocusChanged, None, Vec::new());
                    }
                    crate::clipboard::focus_changed(cx, focused);
                });
                self.drop_moved_prefix(core);
            }
            mut ev @ (InputEvent::Pointer { .. } | InputEvent::Wheel { .. }) => {
                crate::view::pointer::resolve_stale_hit(core, &mut ev, &mut hit_frame);
                if let Some(call) = text_click(core, &ev) {
                    let wait = core.read(|r| {
                        Some(Wait {
                            package: lazy::package_of(r.editor(), call.command)?,
                            command: call.command,
                            keys: call.keys.clone(),
                            spot: Spot::of(r.editor(), call.view),
                        })
                    });
                    if let Ok(Some(wait)) = wait {
                        self.set_aside(core, ev, wait);
                        return;
                    }
                    self.clear_prefix(core);
                    dispatch(core, call);
                    return;
                }
                let call = core.update(|cx| {
                    if acts(&ev) || matches!(ev, InputEvent::Wheel { .. }) {
                        cx.editor().note_input();
                    }
                    let sink = cx.editor().reg.hooks.dispatch.pointer.clone()?;
                    sink.pointer(cx, &ev)
                });
                match call {
                    Ok(Some(call)) => dispatch(core, call),
                    Ok(None) => self.hit_frame = hit_frame.filter(|_| moved),
                    Err(err) => tracing::error!(target: "ned_core", "{err}"),
                }
                self.drop_moved_prefix(core);
            }
            InputEvent::Preedit { text, cursor, .. } => core.update_unborrowed(|cx| {
                if !text.is_empty() {
                    cx.editor().note_input();
                }
                if let Some(sink) = cx.editor().reg.hooks.dispatch.preedit.clone() {
                    sink.preedit(cx, &text, cursor);
                }
            }),
        }
    }

    /// Keep the prefix argument armed while the package loads.
    fn set_aside(&mut self, core: &AsyncCx, event: InputEvent, wait: Wait) {
        let Wait {
            package,
            command,
            keys,
            spot,
        } = wait;
        let started = core.update(|cx| {
            let ed = cx.editor();
            let name = Arc::clone(&ed.reg.commands.get(command)?.name);
            Some((ed.cmdloop.new_invocation(), name))
        });
        let Ok(Some((id, name))) = started else {
            return;
        };
        let origin = match event {
            InputEvent::Key { origin, .. } => origin,
            _ => InputOrigin::Interactive,
        };
        let gate = &core.runtime().gate;
        gate.hold_until_prompt(id, name, core.services().clock.now(), origin);
        let loaded = Rc::new(RefCell::new(None));
        self.waiting = Some(Waiting {
            event,
            pending: self.pending.clone(),
            typed: self.typed.clone(),
            pending_at: self.pending_at,
            spot,
            again: Arc::from(format!(
                "Package {} is loaded: press {keys} again",
                package.name()
            )),
            loaded: Rc::clone(&loaded),
            overtaken: false,
        });
        self.clear_prefix(core);
        let cancel = CancelToken::quit_scoped(&core.services().interrupt.quit);
        let end = LoadEnd {
            core: core.clone(),
            id,
            loaded,
        };
        core.spawn_cooperative(TaskScope::QuitScoped, "pkg.wait", cancel.clone(), async move {
            let loaded = lazy::load(&end.core, &*package, &cancel).await;
            *end.loaded.borrow_mut() = Some(loaded);
        });
    }

    /// Handle the returned event before any other input. Discard it if its target has changed.
    pub(crate) fn returned(&mut self, core: &AsyncCx) -> Option<InputEvent> {
        let mut loaded = self.waiting.as_ref()?.loaded.borrow_mut().take()?;
        let waiting = self.waiting.take()?;
        let source = match waiting.event {
            InputEvent::Text { source, .. } => Some(source),
            _ => None,
        };
        if loaded.is_ok() && !waiting.overtaken {
            self.pending.clone_from(&waiting.pending);
            self.pending_at = waiting.pending_at;
            let looked = trace::catch(|| {
                core.read(|r| {
                    let view = match waiting.event {
                        // A click acts in the window clicked, wherever the keyboard's input goes.
                        InputEvent::Pointer {
                            hit: Some(Hit { view, .. }),
                            ..
                        } => view?,
                        _ => self.destination(r.editor(), source)?.1,
                    };
                    // The package can bind the prefix as typed, not only what stood in for it.
                    let prefix = resolve::lookup(r, core, view, &waiting.typed, LookupOpts::default());
                    Some((Spot::of(r.editor(), view), prefix))
                })
            });
            let now = looked.unwrap_or_else(|panic| {
                loaded = Err(CmdError::Internal(panic));
                Ok(None)
            });
            if let Ok(Some((spot, prefix))) = now
                && spot == waiting.spot
            {
                if prefix.outcome == Looked::Prefix {
                    self.pending = SmallVec::from_slice(prefix.keys.keys());
                }
                self.typed = waiting.typed;
                return Some(waiting.event);
            }
            self.pending.clear();
            self.pending_at = None;
        }
        if !waiting.overtaken {
            drop_waiting(core, &waiting);
        }
        let why = match loaded {
            Ok(()) => CmdError::UserLiteral(Arc::clone(&waiting.again)),
            // The input that overtook the event quit.
            Err(CmdError::Quit) if waiting.overtaken => return None,
            Err(err) => err,
        };
        core.update_unborrowed(|cx| {
            if matches!(why, CmdError::Internal(_)) {
                cx.editor().taint();
            }
            cx.editor().report_error("pkg.load", &why);
        });
        None
    }

    fn overtake(&mut self, core: &AsyncCx) {
        if let Some(waiting) = self.waiting.as_mut().filter(|w| !w.overtaken) {
            waiting.overtaken = true;
            drop_waiting(core, waiting);
        }
    }

    fn destination(&self, ed: &Editor, source: Option<TextSource>) -> Option<(FrameId, ViewId, bool)> {
        let focused = ed.focused_frame()?;
        // Finish a local sequence before routing keys to a prompt in another frame.
        let elsewhere = self
            .pending
            .is_empty()
            .then(|| crate::prompt::buffer::question_elsewhere(ed, focused))
            .flatten();
        let (frame, view) = match elsewhere {
            Some(question) => question,
            None => (focused, ed.focused_view(focused)?),
        };
        // A click earlier in this batch can have changed the destination since the UI's last draw.
        if source == Some(TextSource::Ime) && self.ime_commits == ImeCommitPolicy::CheckDestination {
            let target = ed.views.get(view)?;
            let buffer = ed.buffers.get(target.buffer)?;
            let terminal = buffer.ext.get::<crate::term::TermViewSource>().is_some();
            if !crate::modal::accepts_ime_at(ed, target, terminal) {
                return None;
            }
        }
        Some((frame, view, frame != focused))
    }

    fn key(
        &mut self,
        core: &AsyncCx,
        key: Option<&KeyInput>,
        chord: &KeyOrText,
        origin: InputOrigin,
        source: Option<TextSource>,
    ) -> Option<Wait> {
        self.drop_moved_prefix(core);
        let mut interrupted = self.typed_interrupt(core, chord, origin, source);
        if interrupted == Interrupted::Replay {
            self.failed_keys(core, "Cancelled".into());
            return None;
        }
        if let Some(id) = core.runtime().gate.unseen_exit.get()
            && core
                .read(|r| {
                    let ed = r.editor();
                    self.destination(ed, source)
                        .is_some_and(|(_, view, _)| crate::prompt::buffer::of_view(ed, view) == Some(id))
                })
                .unwrap_or(false)
        {
            if origin == InputOrigin::Replay {
                core.update_unborrowed(|cx| {
                    super::kbd_macro::drop_input(cx);
                });
            }
            return None;
        }
        // Stop before lookup can interpret a recorded character as a command or answer a password prompt.
        if origin == InputOrigin::Replay
            && let Ok(Some(why)) = core.read(|r| {
                let ed = r.editor();
                let view = self.destination(ed, source).map(|(_, view, _)| view);
                let masked = view.is_some_and(|v| secret_input(ed, v));
                super::kbd_macro::replay_blocked(ed, view, masked)
            })
        {
            core.update_unborrowed(|cx| {
                if super::kbd_macro::drop_input(cx) {
                    cx.editor().message(why);
                }
            });
            return None;
        }
        if core
            .update(|cx| {
                cx.editor().note_input();
                if source == Some(TextSource::Ime) || prefix_arg::armed(cx.editor()).is_given() {
                    let Some((frame, view, _)) = self.destination(cx.editor(), source) else {
                        return true;
                    };
                    prefix_arg::entering_view(cx, frame, view);
                }
                transient::key_arrived(cx);
                let Some(consumed) = chord.key() else {
                    return false;
                };
                // A modal continuation card can outlive the resolver's prefix.
                let hooks: SmallVec<[_; 4]> =
                    cx.editor().reg.hooks.dispatch.pending.iter().cloned().collect();
                hooks.iter().any(|hook| hook.consume(cx, consumed))
            })
            .unwrap_or(false)
        {
            if origin == InputOrigin::Replay {
                core.update_unborrowed(|cx| {
                    if let Some(sink) = cx.editor().reg.hooks.dispatch.macros.clone() {
                        sink.input(cx, key, chord, origin);
                        super::kbd_macro::replay_finished(cx, false);
                    }
                });
            }
            return None;
        }
        let resolved = core.read(|r| {
            let ed = r.editor();
            let (frame, view, elsewhere) = self.destination(ed, source)?;
            let hooks = &ed.reg.hooks.dispatch;
            let sinks = (hooks.macros.clone(), hooks.lossage.clone());
            let found = resolve::resolve(r, core, view, &self.pending, chord);
            if let Resolution::Lazy(command) = found {
                let typed = self.pending.iter().copied().chain(chord.key());
                return Some(Err(Wait {
                    package: lazy::package_of(ed, command)?,
                    command,
                    keys: KeySeq::Keys(typed.collect()),
                    spot: Spot::of(ed, view),
                }));
            }
            let launch = match &found {
                Resolution::Command {
                    command,
                    local,
                    holder,
                    ..
                } => Launch::of(ed, view, *command, || *local && prompt_bound(ed, view, *holder)),
                _ => None,
            };
            // Replay was checked before resolution. Only an undefined key can still need masking.
            let secret = (origin == InputOrigin::Interactive || matches!(found, Resolution::Undefined(_)))
                && secret_input(ed, view);
            Some(Ok((frame, view, found, sinks, launch, secret, elsewhere)))
        });
        let (frame, view, found, (macros, lossage), launch, secret, elsewhere) = match resolved {
            Ok(Some(Ok(resolved))) => resolved,
            Ok(Some(Err(wait))) => return Some(wait),
            Ok(None) | Err(_) => return None,
        };
        if interrupted == Interrupted::PendingPrefix {
            // An unbound interrupt may dispatch keymap.undefined to end a transient.
            interrupted = match found {
                Resolution::Aborted | Resolution::Command { holder: None, .. } => {
                    core.services().interrupt.quit.bump();
                    Interrupted::Worker
                }
                _ => Interrupted::Nothing,
            };
        }
        if elsewhere {
            core.update_unborrowed(|cx| crate::server::raise(cx.editor(), frame));
        }
        if let Some(sink) = lossage.filter(|_| origin == InputOrigin::Interactive && !secret) {
            sink.key(chord, command_of(&found), view);
        }
        if let Some(sink) = macros.filter(|m| m.recording()) {
            core.update_unborrowed(|cx| {
                if secret && origin == InputOrigin::Interactive {
                    sink.masked_input(cx);
                } else {
                    sink.input(cx, key, chord, origin);
                    if origin == InputOrigin::Replay
                        && matches!(
                            found,
                            Resolution::Undefined(_) | Resolution::Unknown { .. } | Resolution::Aborted
                        )
                    {
                        // No command will run the post-invocation hook for this input.
                        super::kbd_macro::replay_finished(cx, true);
                    }
                }
            });
        }
        match found {
            Resolution::Prefix(keys) => {
                if self.pending.is_empty() {
                    self.pending_at = Some((frame, view));
                }
                self.typed.extend(chord.key());
                self.pending = keys.keys().iter().copied().collect();
                prefix_changed(core, Some(&keys));
            }
            Resolution::Command {
                command,
                keys,
                text,
                shift_translated,
                args,
                prefix: scale,
                repeat,
                ..
            } => {
                self.clear_prefix(core);
                let rule = repeat.map(|repeat| (args.clone(), scale, repeat));
                let args = match args {
                    Some(values) => binding_args(core, command, &values),
                    None => text.map(|t| Args(SmallVec::from_elem(ArgValue::Text(Arc::from(t)), 1))),
                };
                let invoke_origin = match origin {
                    InputOrigin::Interactive => InvokeOrigin::Key,
                    InputOrigin::Replay => InvokeOrigin::Macro,
                };
                let view = launch.as_ref().map_or(view, Launch::origin);
                dispatch_launch(
                    core,
                    ResolvedCall {
                        command,
                        keys,
                        origin: invoke_origin,
                        input: origin,
                        args,
                        prefix: scale.and_then(|scale| scaled_prefix(core, scale)),
                        shift_translated,
                        frame,
                        view,
                        // Keep text-only presses for IME commits. Terminals send replayed text as keystrokes.
                        press: key
                            .filter(|k| !k.is_text_only() || origin == InputOrigin::Interactive)
                            .map(|k| Arc::new(k.clone())),
                    },
                    launch,
                    rule,
                    origin == InputOrigin::Interactive && interrupted == Interrupted::Nothing,
                );
            }
            Resolution::Lazy(_) => {}
            Resolution::Undefined(keys) => self.failed_keys(core, resolve::undefined_text(&keys, secret)),
            Resolution::Unknown { name, .. } => self.failed_keys(core, format!("{name} is not defined")),
            Resolution::Aborted => self.failed_keys(core, "Cancelled".into()),
        }
        None
    }

    /// Only stopping a replay consumes the interrupt key.
    fn typed_interrupt(
        &self,
        core: &AsyncCx,
        chord: &KeyOrText,
        origin: InputOrigin,
        source: Option<TextSource>,
    ) -> Interrupted {
        let gate = &core.runtime().gate;
        if source.is_some() || origin != InputOrigin::Interactive || !gate.interrupts(chord) {
            return Interrupted::Nothing;
        }
        if core
            .update(|cx| {
                crate::view::pointer::cancel_drag(cx.editor());
                super::kbd_macro::stop_replay(cx)
            })
            .unwrap_or(false)
        {
            core.services().interrupt.quit.bump();
            return Interrupted::Replay;
        }
        if gate.can_interrupt_worker() {
            if self.prefix_pending() {
                return Interrupted::PendingPrefix;
            }
            core.services().interrupt.quit.bump();
            return Interrupted::Worker;
        }
        Interrupted::Nothing
    }

    fn failed_keys(&mut self, core: &AsyncCx, message: String) {
        self.clear_prefix(core);
        core.update_unborrowed(|cx| cx.editor().message(message));
    }

    /// Work between input events can invalidate the cached frame.
    pub(crate) fn forget_hit_frame(&mut self) {
        self.hit_frame = None;
    }

    /// Focus, a click or a new prompt can move the keyboard between two keys of a sequence.
    fn drop_moved_prefix(&mut self, core: &AsyncCx) {
        let Some(at) = self.pending_at else { return };
        let here = core.read(|r| {
            self.destination(r.editor(), None)
                .map(|(frame, view, _)| (frame, view))
        });
        if here.ok().flatten() == Some(at) {
            return;
        }
        core.update_unborrowed(|cx| {
            let argument = prefix_arg::drop_armed(cx);
            if let Some(sink) = &cx.editor().reg.hooks.dispatch.macros {
                sink.prefix_dropped(&self.typed);
                sink.prefix_dropped(&argument);
            }
        });
        self.clear_prefix(core);
    }

    pub(crate) fn clear_prefix(&mut self, core: &AsyncCx) {
        self.typed.clear();
        self.pending_at = None;
        if !self.pending.is_empty() {
            self.pending.clear();
            prefix_changed(core, None);
        }
    }
}

/// Keep masked prompts and hidden terminal input out of both macros and recent keys.
fn secret_input(ed: &Editor, view: ViewId) -> bool {
    if let Some(buffer) = ed.views.get(view).and_then(|v| ed.buffers.get(v.buffer))
        && matches!(buffer.kind, crate::buffer::BufferKind::Terminal(_))
        && let Some(router) = &ed.reg.hooks.term_router
    {
        return router.hidden_input(ed, buffer);
    }
    crate::prompt::buffer::is_masked(ed, view)
}

fn acts(ev: &InputEvent) -> bool {
    match ev {
        InputEvent::Key { interrupt, .. } => interrupt.is_none(),
        InputEvent::Text { .. } => true,
        InputEvent::Pointer { kind, .. } => matches!(kind, PointerKind::Press { .. }),
        InputEvent::KeyUp { .. }
        | InputEvent::Focus { .. }
        | InputEvent::Wheel { .. }
        | InputEvent::Preedit { .. } => false,
    }
}

/// Discard the prefix and its argument from the recording too. Replay treats this as failure.
fn drop_waiting(core: &AsyncCx, waiting: &Waiting) {
    core.update_unborrowed(|cx| {
        let argument = prefix_arg::drop_armed(cx);
        let macros = cx.editor().reg.hooks.dispatch.macros.clone();
        match (&waiting.event, macros) {
            (
                InputEvent::Key {
                    key,
                    chord,
                    origin: InputOrigin::Replay,
                    ..
                },
                Some(sink),
            ) => {
                sink.input(cx, Some(key), chord, InputOrigin::Replay);
                super::kbd_macro::replay_finished(cx, true);
            }
            (_, Some(sink)) => {
                sink.prefix_dropped(&waiting.typed);
                sink.prefix_dropped(&argument);
            }
            (_, None) => {}
        }
    });
}

fn prefix_changed(core: &AsyncCx, pending: Option<&KeySeq>) {
    core.update_unborrowed(|cx| {
        cx.editor().routing_changed(RouteChange::Transient);
        let hooks = cx.editor().reg.hooks.dispatch.pending.clone();
        for hook in hooks {
            hook.changed(cx, pending);
        }
    });
}

fn scaled_prefix(core: &AsyncCx, scale: PrefixScale) -> Option<Prefix> {
    core.update(|cx| {
        let typed = match cx.editor().reg.hooks.dispatch.prefix.clone() {
            Some(source) => source.take(cx),
            None => Prefix::None,
        };
        scale.apply(typed)
    })
    .ok()
}

/// The prompt owns prefix maps created by sequences bound in its local map or its parents.
/// A prefix that leads to an independent map still launches commands outside the prompt.
fn prompt_bound(ed: &Editor, view: ViewId, holder: Option<KeymapId>) -> bool {
    let Some(local) = ed
        .views
        .get(view)
        .and_then(|v| crate::prompt::buffer::local_map(ed, v.buffer))
    else {
        return true;
    };
    let Some(holder) = holder else {
        return true;
    };
    let own = resolve::walk(ed, &[local]);
    if own.contains(&holder) {
        return true;
    }
    let Some(held) = ed.reg.keymaps.get(holder) else {
        return true;
    };
    // A sequence's prefix maps are named after the map and the keys that lead there.
    own.iter().filter_map(|map| ed.reg.keymaps.get(*map)).any(|map| {
        held.name
            .strip_prefix(&*map.name)
            .is_some_and(|rest| rest.starts_with(' '))
    })
}

fn command_of(found: &Resolution) -> Option<CommandId> {
    match found {
        Resolution::Command { command, .. } => Some(*command),
        _ => None,
    }
}

pub fn dispatch(core: &AsyncCx, call: ResolvedCall) {
    dispatch_launch(core, call, None, None, false);
}

/// An open prompt overrides `call.view` with its origin window. Its first child can inherit
/// the input if it offers completion and the parent is not secret.
pub fn dispatch_from_prompt(core: &AsyncCx, mut call: ResolvedCall, prompt: PromptId, carry: Arc<str>) {
    let launch = core
        .read(|r| Launch::from_prompt(r.editor(), prompt, Carry::Text(carry)))
        .ok()
        .flatten();
    if let Some(launch) = &launch {
        call.view = launch.origin();
    }
    dispatch_launch(core, call, launch, None, false);
}

type RepeatRule = (Option<Arc<[Value]>>, Option<PrefixScale>, repeat::Repeat);

fn dispatch_launch(
    core: &AsyncCx,
    call: ResolvedCall,
    launch: Option<Launch>,
    rule: Option<RepeatRule>,
    typed: bool,
) {
    let Ok(Some((id, def))) = core.update(|cx| {
        cx.editor().clear_echo();
        let def = cx.editor().reg.commands.get(call.command).cloned()?;
        let id = cx.editor().cmdloop.new_invocation();
        if let Some((args, prefix, repeat)) = rule {
            repeat::note_key(
                cx.editor(),
                id,
                CommandCall {
                    name: Arc::clone(&def.name),
                    args,
                    prefix,
                    repeat: Some(repeat),
                },
            );
        }
        Some((id, def))
    }) else {
        return;
    };
    let name = Arc::clone(&def.name);
    let rt = core.runtime();
    if !def.flags.contains(CmdFlags::BACKGROUND) {
        let now = core.services().clock.now();
        // A launcher's typed-ahead keys wait for its prompt, the child of the one it was started from.
        if launch.is_some() {
            rt.gate.hold_until_prompt(id, Arc::clone(&name), now, call.input);
        } else {
            rt.gate.hold(id, Arc::clone(&name), now, call.input);
        }
    }
    let mut fut: LocalBoxFuture<'static, CmdOutcome> =
        Box::pin(invoke(core.clone(), call, id, launch, typed, None));
    let mut cx = Context::from_waker(Waker::noop());
    let poll = Stopwatch::start();
    let polled = task::poll_segment(core, Some(id), None, None, fut.as_mut(), &mut cx);
    rt.oracle
        .name_work(WorkName::Label(Arc::clone(&name)), poll.busy());
    match polled {
        Ok(Poll::Ready(outcome)) => complete(core, id, &name, outcome),
        Ok(Poll::Pending) => {
            let task_core = core.clone();
            let task_name = Arc::clone(&name);
            let rest = async move {
                let mut unfinished = Unfinished {
                    core: task_core.clone(),
                    id,
                    completed: false,
                };
                let outcome = AssertUnwindSafe(fut)
                    .catch_unwind()
                    .await
                    .unwrap_or_else(|payload| Err(CmdError::Internal(trace::report(&*payload))));
                complete(&task_core, id, &task_name, outcome);
                unfinished.completed = true;
            };
            task::spawn_tracked(
                core,
                TaskScope::Foreground(id),
                &name,
                Box::pin(rest),
                false,
                None,
                None,
            );
        }
        Err(panic) => complete(core, id, &name, Err(CmdError::Internal(panic))),
    }
}

/// Runs without the input gate, in its own task for undo grouping. Failures go to the caller
/// instead of the echo area.
pub async fn run_outermost(core: &AsyncCx, call: ResolvedCall) -> CmdOutcome {
    run_outermost_with(core, call, &CancelToken::never()).await
}

tokio::task_local! {
    static SCRIPT_ERROR_DATA: Rc<Cell<Option<ScriptRef>>>;
}

/// Keep a script command's error data for its caller, including across nested calls.
pub async fn with_script_error_data(
    command: impl Future<Output = CmdResult>,
) -> Result<(), (CmdError, Option<ScriptRef>)> {
    let data = Rc::new(Cell::new(None));
    SCRIPT_ERROR_DATA
        .scope(Rc::clone(&data), command)
        .await
        .map_err(|err| (err, data.take()))
}

pub fn set_script_error_data(data: impl FnOnce() -> ScriptRef) {
    let _ = SCRIPT_ERROR_DATA.try_with(|slot| slot.set(Some(data())));
}

/// Caller cancellation yields [`CmdError::Cancelled`], even if the command sees a quit.
/// An independent quit yields [`CmdError::Quit`].
pub async fn run_outermost_with(core: &AsyncCx, call: ResolvedCall, cancel: &CancelToken) -> CmdOutcome {
    let started = core.update(|cx| {
        let ed = cx.editor();
        let name = Arc::clone(&ed.reg.commands.get(call.command)?.name);
        Some((ed.cmdloop.new_invocation(), name))
    });
    let Ok(Some((id, name))) = started else {
        return Err(CmdError::user("No such command"));
    };
    let (done, finished) = tokio::sync::oneshot::channel();
    let task_core = core.clone();
    let caller = cancel.clone();
    let rest = async move {
        let mut unfinished = Unfinished {
            core: task_core.clone(),
            id,
            completed: false,
        };
        let command = invoke(task_core.clone(), call, id, None, false, Some(&caller));
        let mut invoked = std::pin::pin!(AssertUnwindSafe(command).catch_unwind());
        let caught = tokio::select! {
            // A caller that gave up before the command's first poll wins: the command never begins.
            biased;
            () = caller.cancelled() => {
                // A running command needs to see its token cancelled, just as on quit.
                let began = task_core
                    .update(|cx| {
                        let running = cx.runtime().running.borrow();
                        running.get(id).map(|running| running.cancel.cancel()).is_some()
                    })
                    .unwrap_or(false);
                if began {
                    invoked.await
                } else {
                    Ok(Err(CmdError::Cancelled))
                }
            }
            caught = &mut invoked => caught,
        };
        let outcome = caught.unwrap_or_else(|payload| Err(CmdError::Internal(trace::report(&*payload))));
        let outcome = settle(&task_core, id, outcome).map_err(|err| match err {
            // `settle` cannot tell the caller's cancel from a quit.
            CmdError::Quit if caller.is_cancelled() => CmdError::Cancelled,
            err => err,
        });
        unfinished.completed = true;
        let _ = done.send(outcome);
    };
    // An outer command runs in its own task, outside the caller's task-local scope.
    let rest: LocalBoxFuture<'static, ()> = match SCRIPT_ERROR_DATA.try_with(Rc::clone) {
        Ok(data) => Box::pin(SCRIPT_ERROR_DATA.scope(data, rest)),
        Err(_) => Box::pin(rest),
    };
    task::spawn_tracked(core, TaskScope::Foreground(id), &name, rest, false, None, None);
    finished.await.unwrap_or(Err(CmdError::Cancelled))
}

/// Inherits the outer prefix. Supplied arguments bypass prompting.
pub async fn run_nested(
    core: &AsyncCx,
    outer: &Invocation,
    command: CommandId,
    origin: InvokeOrigin,
    args: Option<Args>,
) -> CmdResult {
    nest(core, outer, command, origin, args, false).await
}

async fn nest(
    core: &AsyncCx,
    outer: &Invocation,
    command: CommandId,
    origin: InvokeOrigin,
    args: Option<Args>,
    typed: bool,
) -> CmdResult {
    let call = ResolvedCall {
        command,
        keys: outer.keys.clone(),
        origin,
        input: InputOrigin::Interactive,
        args,
        prefix: Some(outer.prefix),
        shift_translated: false,
        frame: outer.frame,
        view: outer.view,
        press: outer.press.clone(),
    };
    lazy::load_first(core, outer.id, outer.view, command).await?;
    let (mut plan, before) = core.update(|cx| {
        let before = commit::checkpoints(cx.editor());
        begin(cx, &call, outer.id, Some(outer), typed).map(|plan| (plan, before))
    })??;
    let entry = plan.entry.take();
    let run = async {
        let ran = run_plan(core, &mut plan).await;
        core.update(|cx| end(cx, &plan, &ran, &before, None))?;
        ran.result
    };
    match &entry {
        Some(entry) => entry.during(run).await,
        None => run.await,
    }
}

/// Register the launcher before `begin` so its prompts open as children of the original prompt.
async fn invoke(
    core: AsyncCx,
    call: ResolvedCall,
    id: InvocationId,
    launch: Option<Launch>,
    typed: bool,
    caller: Option<&CancelToken>,
) -> CmdOutcome {
    let launched = launch.is_some();
    let ready = lazy::load_first(&core, id, call.view, call.command).await;
    let mut plan = core.update(|cx| {
        let plan = ready.and_then(|()| {
            if let Some(launch) = launch {
                launch::begin(cx, id, launch);
            }
            begin(cx, &call, id, None, typed)
        });
        if plan.is_err() {
            if launched {
                launch::forget(cx.editor(), id);
            }
            if call.input == InputOrigin::Replay {
                super::kbd_macro::replay_finished(cx, true);
            }
        }
        plan
    })??;
    let ran = run_plan(&core, &mut plan).await;
    let launcher_result = core.update(|cx| {
        let command = end(cx, &plan, &ran, &[], caller);
        launched.then(|| launch::end(cx, id, command, ran.result.clone()))
    })?;
    launcher_result.unwrap_or(ran.result).map(|()| Outcome::Done)
}

/// Take the pending prefix even for refused commands so transient `on_exit` runs before
/// the refusal message. Deferred `command.pre` subscribers run as this update ends.
fn begin(
    cx: &mut Cx<'_>,
    call: &ResolvedCall,
    id: InvocationId,
    outer: Option<&Invocation>,
    typed: bool,
) -> Result<Plan, CmdError> {
    let nested = outer.is_some();
    // Check before taking the prefix pops the completed transients.
    let typed = typed && !transient::interaction_ended(cx.editor());
    let prefix = match (call.prefix, cx.editor().reg.hooks.dispatch.prefix.clone()) {
        (Some(prefix), _) => prefix,
        (None, Some(source)) if !nested => source.take(cx),
        (None, _) => Prefix::None,
    };
    let ed = cx.editor();
    let def = ed
        .reg
        .commands
        .get(call.command)
        .cloned()
        .ok_or_else(|| CmdError::user("No such command"))?;
    if let Some(why) = &def.unavailable {
        return Err(CmdError::User(Arc::clone(why)));
    }
    let view = ed
        .views
        .get(call.view)
        .ok_or_else(|| CmdError::user(crate::view::WINDOW_CLOSED))?;
    let buffer = view.buffer;
    // Internal commands run by code (e.g. askpass during a refresh) need no stable section.
    let by_code = def.place == super::CommandPlace::Internal
        && matches!(call.origin, InvokeOrigin::Lua | InvokeOrigin::Api(_));
    // Let the command picker and menus take their own input during a refresh.
    // The selected action comes through here again with its own target.
    let choosing = def.name.as_ref() == "command.execute" || def.name.starts_with("menu.");
    if !by_code
        && !choosing
        && !def.flags.contains(CmdFlags::BUFFER_DIRECTORY)
        && crate::redisplay::DisplayUpdate::target_changed(ed, call.view, buffer)
    {
        return Err(CmdError::user(
            "The section is changing. Try again when the view updates.",
        ));
    }
    if def.flags.contains(CmdFlags::MC_BLOCKED) {
        ed.flush(buffer);
        if ed.views[call.view].sels.len() > 1 {
            return Err(CmdError::user("This command requires a single cursor"));
        }
    }
    if def.flags.contains(CmdFlags::REQUIRES_WRITABLE)
        && let Some(b) = ed.buffers.get(buffer)
    {
        if b.flags.contains(crate::buffer::BufferFlags::LOADING) {
            return Err(CmdError::user(crate::edit::readonly::loading_message(b.name())));
        }
        if b.flags.contains(crate::buffer::BufferFlags::READ_ONLY) {
            return Err(CmdError::user(crate::files::marks::refusal(ed, buffer)));
        }
        // Even a writable buffer can show read-only rows from another buffer.
        if let Some(refusal) = crate::view::rows::refusal(ed, call.view) {
            return Err(CmdError::user(refusal.to_string()));
        }
    }
    let within = crate::prompt::buffer::of_view(ed, call.view);
    let mut history = CommandHistory::of(ed, within);
    let last = history.as_ref().and_then(|history| history.last_command);
    // Counts of two or more in either direction get their own undo node and break the run.
    let amalgamating = !nested && def.flags.contains(CmdFlags::AMALGAMATE);
    let run = match (amalgamating, prefix.numeric().unsigned_abs() < 2) {
        (true, true) => history.map(|history| history.amalgamate(def.id, id)),
        (true, false) => {
            if let Some(history) = &mut history {
                history.end_run();
            }
            None
        }
        (false, _) => None,
    };
    let prompt = match outer {
        Some(outer) => outer.prompt,
        None => launch::launching(ed, id).or(within),
    };
    let recording_end = super::kbd_macro::recording_end(ed);
    let rt = cx.runtime();
    let cancel = match rt.running.borrow().get(id) {
        Some(outer) => outer.cancel.clone(),
        None => CancelToken::quit_scoped(&cx.services().interrupt.quit),
    };
    let inv = Invocation {
        id,
        command: def.id,
        frame: call.frame,
        view: call.view,
        buffer,
        prompt,
        prefix,
        keys: call.keys.clone(),
        origin: call.origin,
        last,
        shift_translated: call.shift_translated,
        cancel,
        press: call.press.clone(),
        typed,
    };
    let entry = rt
        .running
        .borrow_mut()
        .begin(&cx.core(), &inv, run, recording_end);
    let active = entry.as_ref().map(task::Nested::enter);
    if !nested {
        let name = Value::Str(Arc::clone(&def.name));
        crate::event::bus::deliver_now(cx, EventKind::CommandPre, Some(buffer), vec![name]);
    }
    let depth = depth_of(cx, id);
    let (seen, seen_depth) = launch::observed(cx.editor(), id, depth);
    if seen == id {
        each_observer(cx, |observer, cx| observer.begin(cx, &inv, &def, depth));
    } else {
        let as_seen = Invocation {
            id: seen,
            ..inv.clone()
        };
        each_observer(cx, |observer, cx| {
            observer.begin(cx, &as_seen, &def, seen_depth);
        });
    }
    drop(active);
    Ok(Plan {
        rows: RowWait::queue(cx.editor(), &inv, def.flags),
        inv,
        entry,
        def,
        args: call.args.clone(),
        nested,
        prompt: within,
    })
}

async fn run_plan(core: &AsyncCx, plan: &mut Plan) -> Ran {
    let args = match &plan.args {
        Some(args) => args.clone(),
        None => match args::resolve_all(core, &plan.inv, &plan.def.args).await {
            Ok(args) => args,
            Err(err) => {
                return Ran {
                    args: None,
                    result: Err(err),
                    automatic_region: None,
                };
            }
        },
    };
    let mut automatic_region = None;
    let result = run_handler(core, plan, &args, &mut automatic_region).await;
    let args = core
        .update(|cx| {
            let resolved = cx.editor().ext.get_mut::<HandlerArgs>()?;
            resolved.0.remove(&plan.inv.id)
        })
        .ok()
        .flatten()
        .unwrap_or(args);
    Ran {
        args: Some(args),
        result,
        automatic_region,
    }
}

#[derive(Debug, Default)]
struct HandlerArgs(HashMap<InvocationId, Args>);

/// Handlers that prompt for their own arguments record them here so `command.repeat` skips prompting.
pub fn resolved_args(ed: &mut Editor, inv: &Invocation, args: Args) {
    ed.ext.get_or_default::<HandlerArgs>().0.insert(inv.id, args);
}

/// A suffix with context outside its command arguments cannot be replayed. Do not
/// fall back to an earlier operation either (for example a push before a dry run).
pub(crate) fn prevent_repeat(cx: &mut Cx<'_>, inv: &Invocation) {
    let mut running = cx.runtime().running.borrow_mut();
    let Some((_, prompt, entry)) = running.get_mut(inv.id).and_then(|r| r.by_name.as_mut()) else {
        return;
    };
    *entry = None;
    let prompt = *prompt;
    drop(running);
    if let Some(history) = CommandHistory::of(cx.editor(), prompt) {
        history.clear_repeat(inv.id);
    }
}

/// Includes enclosing invocations.
pub fn invoked_by(cx: &Cx<'_>, inv: &Invocation, origin: InvokeOrigin) -> bool {
    inv.origin == origin
        || cx
            .runtime()
            .running
            .borrow()
            .get(inv.id)
            .is_some_and(|r| r.stack().any(|outer| outer.origin == origin))
}

pub fn replays(cx: &Cx<'_>, inv: &Invocation) -> bool {
    invoked_by(cx, inv, InvokeOrigin::Macro) || invoked_by(cx, inv, InvokeOrigin::Repeat)
}

/// Record the target even if newer input has taken over. Return whether the repeat can
/// still bind its final key, which happens before the post-invocation hooks run.
pub fn repeated(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    command: CommandId,
    args: Args,
    prompt: Option<PromptId>,
) -> bool {
    let current = CommandHistory::of(cx.editor(), prompt).is_some_and(|h| h.last_from <= inv.id);
    let mut running = cx.runtime().running.borrow_mut();
    let Some(outer) = running.get_mut(inv.id) else {
        return false;
    };
    if outer.stack().nth(1).is_none() || inv.origin == InvokeOrigin::MetaX {
        outer.repeated = Some((Box::new((command, inv.prefix, args)), prompt));
    }
    current && !outer.overtaken
}

async fn run_handler(
    core: &AsyncCx,
    plan: &mut Plan,
    args: &Args,
    automatic_region: &mut Option<BufferId>,
) -> CmdResult {
    plan.inv.cancel.check()?;
    if let Some(rows) = plan.rows.take() {
        rows.wait(core, &plan.inv).await?;
    }
    // A command.pre hook or argument reader can switch the buffer in this
    // window. Its selections and edit permissions belong to a different file.
    if plan.def.needs_same_buffer()
        && core.read(|r| crate::view::buffer_of(r.editor(), plan.inv.view))?? != plan.inv.buffer
    {
        return Err(crate::edit::prepared::changed());
    }
    let _span = budget::span(SpanId::Command);
    let flags = plan.def.flags & (CmdFlags::SHIFT_SELECT | CmdFlags::PUSH_MARK | CmdFlags::HORIZONTAL);
    let mut prepare = |cx: &mut Cx<'_>| {
        let mut remaining = flags;
        if !remaining.is_empty() && plan.nested {
            remaining.remove(enclosing_motion_flags(core, cx.editor(), &plan.inv));
        }
        if !remaining.is_empty() {
            *automatic_region = ops::before_command(cx.editor(), &plan.inv, remaining);
        }
    };
    match &plan.def.handler {
        Handler::Sync(f) => core.update(|cx| {
            prepare(cx);
            f(cx, &plan.inv, args)
        })?,
        Handler::Each(f) => core.update(|cx| {
            prepare(cx);
            run_each(cx, &plan.inv, |s| f(s, args))
        })?,
        Handler::Async(f) => {
            if !flags.is_empty() {
                core.update(prepare)?;
            }
            f(core.clone(), plan.inv.clone(), args.clone()).await
        }
        Handler::Alias(alias) => {
            if !flags.is_empty() {
                core.update(prepare)?;
            }
            let mut outer = plan.inv.clone();
            if let Some(scale) = alias.scale {
                outer.prefix = scale.apply(outer.prefix);
            }
            let args = alias
                .args
                .as_deref()
                .and_then(|values| binding_args(core, alias.target, values));
            // Like a direct key binding, an alias can take back a pending request.
            Box::pin(nest(core, &outer, alias.target, outer.origin, args, outer.typed)).await
        }
        Handler::Lazy(package) => Err(CmdError::user(format!(
            "Package {} is not loaded",
            package.name()
        ))),
        Handler::Script { run, per_selection } => {
            if !flags.is_empty() {
                core.update(prepare)?;
            }
            let host = core.read(|r| r.editor().reg.hooks.script_host.clone())?;
            let script = host.and_then(|h| h.function(run)).ok_or_else(|| {
                CmdError::failed(ErrorKind::Unsupported, &"no script runtime runs this command")
            })?;
            let values: Vec<Value> = core.read(|r| {
                let commands = &r.editor().reg.commands;
                args.0.iter().map(|arg| arg.to_value(commands)).collect()
            })?;
            if *per_selection {
                return run_each_script(core, &plan.inv, script, values).await;
            }
            script
                .start(core, values, plan.inv.cancel.clone())
                .await
                .map(|_| ())
                .map_err(script_command_error)
        }
    }
}

/// A delegated jump can still push the mark if its enclosing motion did not.
fn enclosing_motion_flags(core: &AsyncCx, ed: &Editor, inv: &Invocation) -> CmdFlags {
    let running = core.runtime().running.borrow();
    let Some(run) = running.get(inv.id) else {
        return CmdFlags::empty();
    };
    run.stack()
        .skip(1)
        .filter(|parent| parent.view == inv.view && parent.buffer == inv.buffer)
        .filter_map(|parent| ed.reg.commands.get(parent.command))
        .filter(|def| def.flags.contains(CmdFlags::SHIFT_SELECT))
        .fold(CmdFlags::empty(), |flags, def| flags | def.flags)
}

/// In a command, `ned.user_error` goes only to the echo area.
fn script_command_error(e: ScriptError) -> CmdError {
    match e {
        ScriptError::Raised {
            kind: ErrorKind::User,
            message,
            ..
        } => CmdError::User(message),
        e => CmdError::from(e),
    }
}

fn end(
    cx: &mut Cx<'_>,
    plan: &Plan,
    ran: &Ran,
    before: &[(BufferId, Checkpoint)],
    caller: Option<&CancelToken>,
) -> CommandId {
    let owner = TxOwner::Segment(plan.inv.id);
    let result = &ran.result;
    if plan.def.is_yank() {
        cx.editor().kill.finish_paste(&plan.inv, result);
    }
    match result {
        Ok(()) => commit::commit_owned(cx, owner),
        // A nested error can be caught. Its caller still owns the edits made before the call.
        Err(_) => commit::rollback_to_owned(cx.editor(), before, |o| o == owner),
    }
    if let Some(buffer) = ran.automatic_region {
        ops::finish_motion(cx.editor(), plan.inv.view, buffer);
    }
    // Remove secret input from the buffer before the next command can read it.
    crate::prompt::buffer::sync_secret_of(cx, plan.inv.view);
    crate::prompt::buffer::keep_in_input(cx.editor(), plan.inv.view);
    if !plan.def.flags.contains(CmdFlags::KEEP_GOAL) {
        clear_goals(cx, plan);
    }
    // Before a nested invocation leaves the stack, so the observers see the depth it began at.
    let depth = depth_of(cx, plan.inv.id);
    observe_end(cx, plan, depth, result);
    let mut running = cx.runtime().running.borrow_mut();
    if plan.nested {
        if matches!(plan.inv.origin, InvokeOrigin::MetaX | InvokeOrigin::Menu)
            && let Some(outer) = running.get_mut(plan.inv.id)
        {
            outer.by_name = Some((plan.def.id, plan.prompt, repeatable(plan, ran).map(Box::new)));
        }
        return plan.def.id;
    }
    let outer = running.get_mut(plan.inv.id);
    let overtaken = outer.as_ref().is_some_and(|r| r.overtaken);
    // Repeating by name records the target, even when the launcher itself has NO_REPEAT.
    let target = outer.and_then(|outer| {
        if let Some((entry, prompt)) = outer.repeated.take() {
            Some((entry.0, prompt, Some(entry)))
        } else {
            outer.by_name.take()
        }
    });
    drop(running);
    let (this, prompt, ran) = match target {
        Some((id, prompt, entry)) => (id, prompt, entry.filter(|_| result.is_ok()).map(|entry| *entry)),
        None => (plan.def.id, plan.prompt, repeatable(plan, ran)),
    };
    let ed = cx.editor();
    if let Some(history) = CommandHistory::of(ed, prompt) {
        history.ended(plan.inv.id, this, ran.as_ref());
    }
    ed.queue_event(
        EventKind::CommandPost,
        Some(plan.inv.buffer),
        vec![Value::Str(Arc::clone(&plan.def.name))],
    );
    let hooks = ed.reg.hooks.dispatch.post.clone();
    let ended = CommandEnd {
        inv: &plan.inv,
        overtaken,
        caller,
        command: this,
        repeatable: ran,
        outcome: result.clone().map(|()| Outcome::Done),
        prompt,
    };
    for hook in hooks {
        hook.after(cx, &ended);
    }
    this
}

/// A masked answer belongs to its command alone, including one chosen by name.
fn reads_secret(specs: &[args::ArgSpec]) -> bool {
    specs.iter().any(|spec| {
        matches!(
            spec,
            args::ArgSpec::Text {
                initial: args::Initial::Masked,
                ..
            }
        )
    })
}

fn repeatable(plan: &Plan, ran: &Ran) -> Option<Repeatable> {
    if ran.result.is_err() || plan.def.flags.contains(CmdFlags::NO_REPEAT) || reads_secret(&plan.def.args) {
        return None;
    }
    Some((plan.def.id, plan.inv.prefix, ran.args.clone()?))
}

/// Treat launchers as nested and a chain closed by a successful launcher as successful
/// even though its root ends with `Cancelled`. This keeps one jump per chain.
fn observe_end(cx: &mut Cx<'_>, plan: &Plan, depth: usize, result: &CmdResult) {
    let id = plan.inv.id;
    let resolved = launch::resolved(cx.editor(), id);
    if resolved && !plan.nested {
        launch::forget_resolved(cx.editor(), id);
    }
    let succeeded: CmdResult = Ok(());
    let result = if resolved { &succeeded } else { result };
    let (seen, seen_depth) = launch::observed(cx.editor(), id, depth);
    if seen == id {
        each_observer(cx, |observer, cx| {
            observer.end(cx, &plan.inv, &plan.def, depth, result);
        });
        return;
    }
    let as_seen = Invocation {
        id: seen,
        ..plan.inv.clone()
    };
    each_observer(cx, |observer, cx| {
        observer.end(cx, &as_seen, &plan.def, seen_depth, result);
    });
}

pub(crate) fn depth_of(cx: &Cx<'_>, id: InvocationId) -> usize {
    cx.runtime()
        .running
        .borrow()
        .get(id)
        .map_or(1, |running| running.stack().count())
}

/// Clone one observer at a time to avoid allocating a list on every invocation.
fn each_observer(cx: &mut Cx<'_>, mut f: impl FnMut(&dyn InvocationObserver, &mut Cx<'_>)) {
    let mut i = 0;
    while let Some(observer) = cx.editor().reg.hooks.dispatch.observers.get(i).cloned() {
        f(&*observer, cx);
        i += 1;
    }
}

fn clear_goals(cx: &mut Cx<'_>, plan: &Plan) {
    let ed = cx.editor();
    let view = plan.inv.view;
    if crate::view::flushed_buffer_of(ed, view).is_err() {
        return;
    }
    if !ed.views[view].sels.as_slice().iter().any(|s| s.goal.is_some())
        || CommandHistory::of(ed, plan.prompt).is_some_and(|h| h.last_from > plan.inv.id)
    {
        return;
    }
    ed.views[view].sels.clear_goals();
}

/// A panic during segment commit or shutdown can drop the task while it holds the gate.
struct Unfinished {
    core: AsyncCx,
    id: InvocationId,
    completed: bool,
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        if !self.completed {
            let rt = self.core.runtime();
            rt.gate.finish(self.id);
            let busy = rt.running.borrow_mut().remove(self.id).and_then(|r| r.busy);
            let id = self.id;
            self.core
                .services()
                .core
                .apply("command end", move |cx| forget(cx.editor(), id, busy.as_ref()));
        }
    }
}

fn complete(core: &AsyncCx, id: InvocationId, name: &Arc<str>, outcome: CmdOutcome) {
    if let Err(err) = settle(core, id, outcome) {
        core.update_unborrowed(|cx| cx.editor().report_error(name, &err));
    }
}

fn forget(ed: &mut Editor, id: InvocationId, busy: Option<&Arc<str>>) {
    repeat::take_note(ed, id);
    crate::prompt::buffer::forget_named_args(ed, id);
    if let Some(busy) = busy {
        ed.clear_echo_if(busy);
    }
}

fn settle(core: &AsyncCx, id: InvocationId, outcome: CmdOutcome) -> CmdOutcome {
    let rt = core.runtime();
    rt.gate.finish(id);
    let running = rt.running.borrow_mut().remove(id);
    core.update_unborrowed(|cx| forget(cx.editor(), id, running.as_ref().and_then(|r| r.busy.as_ref())));
    let outcome = outcome.map_err(|err| {
        let quit = running.as_ref().is_some_and(|r| r.cancel.is_cancelled());
        let err = match err {
            CmdError::Cancelled if quit => CmdError::Quit,
            err => err,
        };
        core.update_unborrowed(|cx| {
            commit::rollback_owned(cx, |o| o == TxOwner::Segment(id));
            if matches!(err, CmdError::Internal(_)) {
                cx.editor().taint();
            }
        });
        err
    });
    rt.changed();
    outcome
}

pub trait PrefixSource {
    fn take(&self, cx: &mut Cx<'_>) -> Prefix;
}

/// The outermost invocation that just finished. Another command may already be last in the history.
pub struct CommandEnd<'a> {
    pub inv: &'a Invocation,
    pub(crate) overtaken: bool,
    /// The task that requested an outer command through [`run_outermost_with`].
    pub caller: Option<&'a CancelToken>,
    /// The command it ran, including the target chosen by `command.execute`.
    pub command: CommandId,
    pub repeatable: Option<Repeatable>,
    pub outcome: CmdOutcome,
    prompt: Option<PromptId>,
}

impl CommandEnd<'_> {
    pub(crate) fn last_in<'a>(&self, ed: &'a mut Editor) -> Option<&'a mut CommandHistory> {
        CommandHistory::of(ed, self.prompt).filter(|history| history.last_from == self.inv.id)
    }
}

pub trait PostInvocationHook {
    /// Called with the command that finished, before it leaves the stack.
    fn after(&self, cx: &mut Cx<'_>, ended: &CommandEnd<'_>);
}

/// Nested invocations share their outer id. Depth starts at 1.
pub trait InvocationObserver {
    /// Before argument resolution. Outermost calls have already dispatched `command.pre`.
    fn begin(&self, cx: &mut Cx<'_>, inv: &Invocation, def: &CommandDef, depth: usize);

    /// After commit or rollback, before post-invocation hooks. Panics and dropped tasks can skip
    /// this callback. Observers that need cleanup must also check for vanished invocations.
    fn end(&self, cx: &mut Cx<'_>, inv: &Invocation, def: &CommandDef, depth: usize, result: &CmdResult);
}

pub trait MacroSink {
    /// Includes counting inputs during replay.
    fn recording(&self) -> bool;

    fn key(&self, cx: &mut Cx<'_>, key: &KeyInput);

    /// `chord` is what the keymaps saw. Text without a press has no `key`.
    fn input(&self, cx: &mut Cx<'_>, key: Option<&KeyInput>, chord: &KeyOrText, origin: InputOrigin) {
        let _ = (chord, origin);
        if let Some(key) = key {
            self.key(cx, key);
        }
    }

    fn masked_input(&self, cx: &mut Cx<'_>) {
        let _ = cx;
    }

    /// The prefix argument is dropped with the keys.
    fn prefix_dropped(&self, keys: &[Key]) {
        let _ = keys;
    }
}

/// Excludes replay. Avoid taking a [`Cx`] here to save an update per key.
pub trait LossageSink {
    fn key(&self, chord: &KeyOrText, command: Option<CommandId>, view: ViewId);
}

pub trait PendingKeysHook {
    /// `None` when the sequence completes or is dropped.
    fn changed(&self, _cx: &mut Cx<'_>, _pending: Option<&KeySeq>) {}

    /// Handles navigation within a visible prefix display while leaving the prefix pending.
    fn consume(&self, _cx: &mut Cx<'_>, _key: Key) -> bool {
        false
    }
}

pub trait PointerSink {
    /// The dispatcher runs the returned command before the next input.
    fn pointer(&self, cx: &mut Cx<'_>, ev: &InputEvent) -> Option<ResolvedCall>;
}

/// When the editor is busy, fall back to normal argument resolution.
fn binding_args(core: &AsyncCx, command: CommandId, values: &[Value]) -> Option<Args> {
    core.read(|r| {
        let commands = &r.editor().reg.commands;
        let specs = commands.get(command).map(|def| Arc::clone(&def.args));
        let specs = specs.as_deref().unwrap_or(&[]);
        Args(
            values
                .iter()
                .enumerate()
                .map(|(i, value)| ArgValue::of_value(specs.get(i), value, commands))
                .collect(),
        )
    })
    .ok()
}

/// A binding for editable text receives the clicked byte position as its first argument.
fn text_click(core: &AsyncCx, ev: &InputEvent) -> Option<ResolvedCall> {
    use crate::buffer::BufferKind;
    use crate::keymap::map::Binding;
    use crate::keymap::resolve::Via;
    use crate::view::ops::{self, Place};
    use ned_display::{FnKey, HitArea, HitTarget, MouseButton, PointerKind};

    let InputEvent::Pointer {
        kind: PointerKind::Press {
            button: MouseButton::Left,
            ..
        },
        hit:
            Some(Hit {
                view: Some(view),
                area: HitArea::Body,
                target: HitTarget::Pos(pos),
                ..
            }),
        frame,
        mods,
        ..
    } = *ev
    else {
        return None;
    };
    let key = Key::new(KeyCode::Fn(FnKey::Mouse1), mods);
    let (command, keys, values) = core
        .read(|r| {
            let ed = r.editor();
            let buffer = ed.buffers.get(ed.views.get(view)?.buffer)?;
            if !matches!(buffer.kind, BufferKind::File | BufferKind::Scratch)
                || !ops::locate(ed, view)
                    .is_some_and(|l| l.frame == frame && matches!(l.place, Place::Window | Place::Side))
            {
                return None;
            }
            let lookup = resolve::lookup(
                r,
                core,
                view,
                &[key],
                LookupOpts {
                    fallbacks: false,
                    ..LookupOpts::default()
                },
            );
            let source = lookup.source?;
            let Looked::Command(command) = lookup.outcome else {
                return None;
            };
            if source.found.via != Via::Key {
                return None;
            }
            let Binding::Command(call) = &source.effective().binding else {
                return None;
            };
            Some((command, lookup.keys, call.args.clone()))
        })
        .ok()??;
    core.update(|cx| {
        cx.editor().note_input();
        ops::select(cx.editor(), view)
    })
    .ok()?
    .ok()?;
    let mut args = values
        .and_then(|v| binding_args(core, command, &v))
        .unwrap_or_default();
    args.0.insert(0, ArgValue::Number(i64::try_from(pos).ok()?));
    Some(ResolvedCall {
        command,
        keys,
        origin: InvokeOrigin::Mouse,
        input: InputOrigin::Interactive,
        args: Some(args),
        prefix: None,
        shift_translated: false,
        frame,
        view,
        press: None,
    })
}

pub trait PreeditSink {
    /// The preedit is `text` (empty: cleared) with its cursor as a byte range.
    fn preedit(&self, cx: &mut Cx<'_>, text: &str, cursor: Option<(u32, u32)>);
}

#[derive(Default)]
pub struct DispatchHooks {
    pub args: Option<Rc<dyn ArgResolver>>,
    pub prefix: Option<Rc<dyn PrefixSource>>,
    pub post: Vec<Rc<dyn PostInvocationHook>>,
    pub observers: Vec<Rc<dyn InvocationObserver>>,
    /// Installed only during recording or replay.
    pub macros: Option<Rc<dyn MacroSink>>,
    pub lossage: Option<Rc<dyn LossageSink>>,
    pub pending: Vec<Rc<dyn PendingKeysHook>>,
    pub pointer: Option<Rc<dyn PointerSink>>,
    pub preedit: Option<Rc<dyn PreeditSink>>,
}

impl fmt::Debug for DispatchHooks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DispatchHooks")
            .field("args", &self.args.is_some())
            .field("prefix", &self.prefix.is_some())
            .field("post", &self.post.len())
            .field("observers", &self.observers.len())
            .field("macros", &self.macros.is_some())
            .field("lossage", &self.lossage.is_some())
            .field("pending", &self.pending.len())
            .field("pointer", &self.pointer.is_some())
            .field("preedit", &self.preedit.is_some())
            .finish()
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_base::InputSeq;
    use ned_display::{Hit, HitArea, HitTarget, Mods, MouseButton, PointerKind, Urgency, hit_test};
    use ned_text::Text;

    use super::*;
    use crate::buffer::BufferSpec;
    use crate::command::lossage;
    use crate::decor::preedit::Compositions;
    use crate::keymap::Binding;
    use crate::modal;
    use crate::redisplay::Redisplay;
    use crate::registry::OwnerClass;
    use crate::server::tests::TestCore;
    use crate::view::{ops, window::Axis};

    fn shown_text(t: &TestCore, text: &str) -> ned_display::Snapshot {
        t.update(|cx| {
            let ed = cx.editor();
            let view = ed.focused_view(ed.focused_frame().unwrap()).unwrap();
            let buffer = ed.create_buffer(BufferSpec::scratch("notes").with_text(Text::from(text)));
            ops::show(ed, view, buffer).unwrap();
            Redisplay::new().run(cx, Urgency::Input).unwrap()
        })
    }

    fn left_press(frame: &ned_display::FrameSnap, x: u32, y: u32) -> InputEvent {
        let geom = frame.views[0].geom;
        let pos = (
            geom.rect.x as f32 + (geom.text_x() + x) as f32,
            geom.rect.y as f32 + y as f32,
        );
        InputEvent::Pointer {
            seq: InputSeq(1),
            frame: frame.id,
            kind: PointerKind::Press {
                button: MouseButton::Left,
                clicks: 1,
            },
            hit: hit_test(frame, pos.0, pos.1),
            pos,
            mods: Mods::empty(),
        }
    }

    struct Seen(Rc<RefCell<Vec<(String, usize)>>>);

    impl InvocationObserver for Seen {
        fn begin(&self, _: &mut Cx<'_>, _: &Invocation, def: &CommandDef, depth: usize) {
            self.0.borrow_mut().push((def.name.to_string(), depth));
        }
        fn end(&self, _: &mut Cx<'_>, _: &Invocation, _: &CommandDef, _: usize, _: &CmdResult) {}
    }

    #[test]
    fn a_lazy_key_or_click_waits_untouched_and_is_handled_once() {
        for (event, keys_go_to, overtaken) in [
            ("key", "the window", false),
            ("key", "the window", true),
            ("click", "the window", false),
            ("click", "a prompt", false),
            ("click", "another frame", false),
        ] {
            let t = TestCore::new();
            let local = tokio::task::LocalSet::new();
            let _guard = local.enter();
            let snapshot = shown_text(&t, "one\n");
            let shown = snapshot.frames[0].views[0].id;
            match keys_go_to {
                "a prompt" => {
                    let asker = crate::prompt::Asker::for_task(&t.core, CancelToken::detached())
                        .unwrap()
                        .unwrap();
                    let spec = args::ArgSpec::Command {
                        prompt: "Command: ".into(),
                        query: crate::command::CommandQuery::All,
                    };
                    let core = t.core.clone();
                    local.spawn_local(async move {
                        let _ = crate::prompt::ask(&core, asker, &spec, None).await;
                    });
                    local.block_on(&t.rt, tokio::task::yield_now());
                }
                "another frame" => t.update(|cx| {
                    let ed = cx.editor();
                    let buffer = ed.views[shown].buffer;
                    let other = ed.create_frame(buffer, (640, 480), 1.0);
                    for (id, frame) in ed.frames.iter_mut() {
                        frame.focused = id == other;
                    }
                }),
                _ => {}
            }
            let focused = t.read(|ed| ed.focused_view(ed.focused_frame().unwrap()));
            assert_eq!(focused == Some(shown), keys_go_to == "the window");
            let input = |spec: &str| InputEvent::Key {
                seq: InputSeq(1),
                key: KeyInput::try_spec(spec).unwrap().remove(0),
                chord: KeyOrText::Chord(ned_display::parse_keys(spec).unwrap().keys()[0]),
                interrupt: None,
                bypassed: false,
                origin: InputOrigin::Interactive,
            };
            let event = match event {
                "click" => left_press(&snapshot.frames[0], 9, 1),
                _ => input("<f5>"),
            };
            let package = Rc::new(lazy::testing::Package::default());
            let seen = Rc::new(RefCell::new(Vec::new()));
            let ran = Rc::new(RefCell::new(Vec::new()));
            fn define(ed: &mut Editor, unit: &str, name: &str, handler: Handler) -> ned_base::UnitId {
                let unit = ed.units.open(unit);
                let mut reg = Registrar::new(ed, unit, OwnerClass::User);
                reg.command(CommandDef::anywhere(name, "Run.", handler)).unwrap();
                for key in ["<f5>", "<mouse-1>"] {
                    reg.bind("global", key, Binding::command(name)).unwrap();
                }
                unit
            }
            t.update(|cx| {
                let ed = cx.editor();
                let waits = Handler::Lazy(Rc::<lazy::testing::Package>::clone(&package));
                let stands_in = define(ed, "pack (lazy)", "pkg.lazy.pack", waits);
                let unit = ed.units.open("test");
                Registrar::new(ed, unit, OwnerClass::User)
                    .invocation_observer(Rc::new(Seen(Rc::clone(&seen))));
                ed.ext.insert(Ran(Rc::clone(&ran)));
                package.config.replace(Some(Box::new(move |cx| {
                    crate::unit::rollback(cx, stands_in);
                    let run = Handler::Sync(|cx, inv, args| {
                        let ran = Rc::clone(&cx.editor().ext.get::<Ran>().unwrap().0);
                        ran.borrow_mut().push((inv.keys.to_string(), args.0.len()));
                        Ok(())
                    });
                    define(cx.editor(), "pack", "pack.run", run);
                })));
            });
            let mut dispatcher = Dispatcher::new();
            let gate = &t.core.runtime().gate;
            dispatcher.input(&t.core, event.clone());
            assert!(!gate.open(), "what is typed next waits");
            assert!(dispatcher.returned(&t.core).is_none(), "the package still loads");
            // Releasing an earlier key must not cancel the waiting key or click.
            dispatcher.input(&t.core, InputEvent::KeyUp { press: InputSeq(9) });
            if overtaken {
                dispatcher.input(&t.core, input("<f6>"));
            }
            local.block_on(&t.rt, async {
                for _ in 0..10 {
                    tokio::task::yield_now().await;
                }
            });
            assert!(gate.open());
            assert_eq!(t.read(|ed| ed.cmdloop.outside.last_command), None);
            assert!(seen.borrow().is_empty());
            let returned = dispatcher.returned(&t.core);
            assert_eq!(returned.is_none(), overtaken);
            if let Some(returned) = returned {
                dispatcher.input(&t.core, returned);
                assert_eq!(seen.take(), [("pack.run".to_owned(), 1)], "{event:?}");
                let click = matches!(event, InputEvent::Pointer { .. });
                let keys = if click { "<mouse-1>" } else { "<f5>" };
                assert_eq!(ran.take(), [(keys.to_owned(), usize::from(click))]);
            } else {
                assert!(ran.borrow().is_empty());
            }
            assert!(dispatcher.returned(&t.core).is_none());
            assert_eq!(package.loads.get(), 1);
        }
    }

    struct Ran(Rc<RefCell<Vec<(String, usize)>>>);

    #[test]
    fn a_changing_section_holds_back_commands_but_not_internal_ones_code_runs() {
        let t = TestCore::new();
        shown_text(&t, "status\n");
        let hold = crate::redisplay::DisplayUpdate::default();
        let calls = t.update(|cx| {
            let ed = cx.editor();
            let unit = ed.units.open("guard-test");
            let mut reg = Registrar::new(ed, unit, OwnerClass::User);
            let ok = Handler::Sync(|_, _, _| Ok(()));
            let internal = CommandDef::at(
                super::super::StaticPlace::Internal,
                "test.inside",
                "Run.",
                ok.clone(),
            );
            reg.command(internal).unwrap();
            reg.command(CommandDef::anywhere("test.anywhere", "Run.", ok))
                .unwrap();
            let inv = ed.test_invocation(ed.reg.commands.id("test.inside").unwrap());
            hold.begin(ed.buffers.get_mut(inv.buffer).unwrap());
            [
                ("test.inside", InvokeOrigin::Lua, true),
                ("test.inside", InvokeOrigin::Key, false),
                ("test.anywhere", InvokeOrigin::Lua, false),
            ]
            .map(|(name, origin, runs)| {
                let mut call = ResolvedCall::mouse(ed, name, None, inv.frame, inv.view).unwrap();
                call.origin = origin;
                ((call, ed.cmdloop.new_invocation()), runs)
            })
        });
        for ((call, id), runs) in calls {
            let name = t.read(|ed| ed.reg.commands.get(call.command).unwrap().name.clone());
            let outcome = tokio::task::LocalSet::new()
                .block_on(&t.rt, invoke(t.core.clone(), call, id, None, false, None));
            match settle(&t.core, id, outcome) {
                Ok(_) => assert!(runs, "{name} ran while the section changed"),
                Err(CmdError::User(err)) => assert!(!runs, "{name}: {err}"),
                Err(err) => panic!("{name}: {err}"),
            }
        }
        drop(hold);
    }

    #[test]
    fn a_status_refresh_allows_review_and_revocation_for_the_same_directory() {
        for name in ["project.review_trust", "project.revoke_trust"] {
            let t = TestCore::new();
            shown_text(&t, "status\n");
            let hold = crate::redisplay::DisplayUpdate::default();
            t.update(|cx| {
                let ed = cx.editor();
                let inv = ed.test_invocation(ed.reg.commands.id(name).unwrap());
                hold.begin(ed.buffers.get_mut(inv.buffer).unwrap());
                assert!(crate::redisplay::DisplayUpdate::target_changed(
                    ed, inv.view, inv.buffer
                ));
                let call = ResolvedCall::mouse(ed, name, None, inv.frame, inv.view).unwrap();
                let id = ed.cmdloop.new_invocation();
                let plan = begin(cx, &call, id, None, false).unwrap();
                assert!(plan.def.needs_same_buffer());
            });
        }
    }

    fn moved(event: &InputEvent, kind: PointerKind, dx: f32) -> InputEvent {
        let InputEvent::Pointer {
            frame,
            hit,
            pos,
            mods,
            ..
        } = event.clone()
        else {
            panic!("expected a pointer event");
        };
        InputEvent::Pointer {
            seq: InputSeq(2),
            frame,
            kind,
            hit,
            pos: (pos.0 + dx, pos.1),
            mods,
        }
    }

    #[test]
    fn a_click_on_a_line_an_edit_replaced_does_nothing() {
        let t = TestCore::new();
        let snapshot = shown_text(&t, "a.txt\nb.txt\nc.txt\n");
        let frame = &snapshot.frames[0];
        let view = frame.views[0].id;
        let click = left_press(frame, 1, 21);
        let buffer = t.read(|ed| ed.views[view].buffer);
        t.update(|cx| cx.edit(buffer).unwrap().replace(6..12, "bb.txt\n").unwrap());
        Dispatcher::new().input(&t.core, click);
        assert_eq!(t.read(|ed| ed.views[view].sels.primary().head), 0, "not c.txt");
    }

    #[test]
    fn a_drag_ends_when_an_edit_replaces_the_character_pressed() {
        let t = TestCore::new();
        let snapshot = shown_text(&t, "abc\n");
        let frame = &snapshot.frames[0];
        let view = frame.views[0].id;
        let mut dispatcher = Dispatcher::new();
        let press = left_press(frame, 9, 1);
        dispatcher.input(&t.core, press.clone());
        let buffer = t.read(|ed| ed.views[view].buffer);
        t.update(|cx| cx.edit(buffer).unwrap().replace(1..2, "LONG").unwrap());
        dispatcher.input(&t.core, moved(&left_press(frame, 1, 1), PointerKind::Move, 0.0));
        let sel = t.read(|ed| *ed.views[view].sels.primary());
        assert!(
            sel.mark.is_none_or(|mark| mark == sel.head),
            "nothing is selected, not aLONG: {sel:?}"
        );
    }

    #[test]
    fn a_click_on_a_terminal_the_window_no_longer_shows_does_nothing() {
        let t = TestCore::new();
        let snapshot = shown_text(&t, "one\n");
        let frame = &snapshot.frames[0];
        let view = frame.views[0].id;
        let geom = frame.views[0].geom;
        let shown = t.read(|ed| ed.views[view].buffer);
        let terminal_hit = |buffer| InputEvent::Pointer {
            seq: InputSeq(1),
            frame: frame.id,
            kind: PointerKind::Press {
                button: MouseButton::Middle,
                clicks: 1,
            },
            hit: Some(Hit {
                view: Some(view),
                float: None,
                area: HitArea::Terminal,
                row: 0,
                target: HitTarget::Cell {
                    col: 0,
                    px: (0, 0),
                    cell: (geom.cell_w, geom.cell_h),
                },
                buffer: Some(buffer),
                version: ned_base::Version::ZERO,
                inline: false,
                void: false,
            }),
            pos: (0.0, 0.0),
            mods: Mods::empty(),
        };
        let other = t.update(|cx| {
            cx.editor()
                .create_buffer(BufferSpec::scratch("other").with_text(Text::from("x")))
        });
        let mut queued = terminal_hit(other);
        crate::view::pointer::resolve_stale_hit(&t.core, &mut queued, &mut None);
        assert!(
            matches!(queued, InputEvent::Pointer { hit: None, .. }),
            "aimed at a program no longer shown"
        );
        let mut current = terminal_hit(shown);
        crate::view::pointer::resolve_stale_hit(&t.core, &mut current, &mut None);
        assert!(matches!(current, InputEvent::Pointer { hit: Some(_), .. }));
    }

    #[test]
    fn a_click_follows_a_right_to_left_character_past_text_inserted_at_its_start() {
        let t = TestCore::new();
        let snapshot = shown_text(&t, "one\nאב\n");
        let frame = &snapshot.frames[0];
        let view = &frame.views[0];
        let ned_display::ViewContent::Text(body) = &view.content else {
            panic!("expected text");
        };
        let run = &body.rows[1].runs[0];
        let click = left_press(frame, run.x + run.w - 1, 21);
        t.update(|cx| cx.edit(body.buffer).unwrap().insert("one\n".len(), "ג").unwrap());
        Dispatcher::new().input(&t.core, click);
        assert_eq!(t.read(|ed| ed.views[view.id].sels.primary().head), "one\nג".len());
    }

    fn check_rtl_run(text: &str, flag: ned_display::RunFlags, shown: &str) {
        let t = TestCore::new();
        let snapshot = shown_text(&t, text);
        let frame = &snapshot.frames[0];
        let view = &frame.views[0];
        let ned_display::ViewContent::Text(body) = &view.content else {
            panic!("expected text");
        };
        let row = &body.rows[0];
        let run = row.runs.iter().find(|r| r.flags.contains(flag)).unwrap();
        assert!(run.w > u32::from(view.geom.cell_w));
        assert_eq!(row.run_text(run).trim_end(), shown);
        let stop = row
            .map
            .stops
            .iter()
            .find(|s| s.target == ned_display::HitTarget::Pos(2))
            .unwrap();
        assert_eq!((stop.x, stop.w), (run.x, run.w));
        let mut dispatcher = Dispatcher::new();
        for (x, byte) in [
            (run.x - 1, 3),
            (run.x + run.w, 0),
            (run.x, 2),
            (run.x + run.w - 1, 2),
        ] {
            dispatcher.input(&t.core, left_press(frame, x, 1));
            assert_eq!(
                t.read(|ed| ed.views[view.id].sels.primary().head),
                byte,
                "pixel {x}"
            );
        }
        let clicked = t.update(|cx| Redisplay::new().run(cx, Urgency::Input).unwrap());
        let ned_display::ViewContent::Text(body) = &clicked.frames[0].views[0].content else {
            panic!("expected text");
        };
        assert_eq!(
            body.cursors[0].x, run.x,
            "the cursor starts at the run's left edge"
        );
    }

    #[test]
    fn tabs_and_control_escapes_in_right_to_left_text_take_clicks_across_their_width() {
        check_rtl_run("א\tב", ned_display::RunFlags::TAB, "");
        check_rtl_run("א\x01ב", ned_display::RunFlags::ESCAPE, "^A");
    }

    fn bind_x(reg: &mut Registrar<'_>, state: &str) -> CommandId {
        let command = reg
            .command(CommandDef::anywhere(
                "test.x",
                "Record x.",
                Handler::Sync(|_, _, _| Ok(())),
            ))
            .unwrap();
        reg.bind(state, "x", Binding::command("test.x")).unwrap();
        command
    }

    #[test]
    fn a_cancelled_text_transient_cannot_send_its_commit_to_normal_state() {
        use crate::keymap::{Keep, Transient, pop_transient, push_transient};

        for ime_commits in [ImeCommitPolicy::Deliver, ImeCommitPolicy::CheckDestination] {
            let t = TestCore::new();
            let local = tokio::task::LocalSet::new();
            let _guard = local.enter();
            let (view, id) = t.update(|cx| {
                let ed = cx.editor();
                let view = ed.focused_view(ed.focused_frame().unwrap()).unwrap();
                let buffer = ed.views[view].buffer;
                let normal = ed.reg.states.id("normal").unwrap();
                let unit = ed.units.open("test");
                let mut reg = Registrar::new(ed, unit, OwnerClass::User);
                bind_x(&mut reg, "normal");
                let keymap = reg.keymap("test-search");
                modal::enter(cx, buffer, normal).unwrap();
                let id = push_transient(
                    cx,
                    Transient {
                        keymap,
                        keep: Keep::WhileInMap,
                        timeout: None,
                        on_exit: None,
                        echo: None,
                    },
                );
                transient::allow_ime(cx.editor(), id, view, buffer);
                (view, id)
            });
            let mut dispatcher = Dispatcher {
                ime_commits,
                ..Dispatcher::new()
            };
            dispatcher.input(
                &t.core,
                InputEvent::Preedit {
                    seq: InputSeq(1),
                    text: "x".into(),
                    cursor: None,
                },
            );
            assert!(t.read(|ed| Compositions::of(ed, view, 0).is_some()));
            t.update(|cx| pop_transient(cx, id));
            assert!(t.read(|ed| Compositions::of(ed, view, 0).is_none()));
            dispatcher.input(
                &t.core,
                InputEvent::Text {
                    seq: InputSeq(2),
                    text: "x".into(),
                    source: TextSource::Ime,
                },
            );
            assert!(t.read(lossage::recent).is_empty());
        }
    }

    #[test]
    fn a_click_and_ime_commit_in_one_batch_use_the_clicked_views_permission() {
        click_and_commit(ImeCommitPolicy::CheckDestination, "normal", false);
        click_and_commit(ImeCommitPolicy::CheckDestination, "insert", true);
        click_and_commit(ImeCommitPolicy::Deliver, "normal", true);
    }

    fn click_and_commit(ime_commits: ImeCommitPolicy, state: &str, should_run: bool) {
        let t = TestCore::new();
        let local = tokio::task::LocalSet::new();
        let _guard = local.enter();
        let (source, destination, command) = t.update(|cx| {
            let ed = cx.editor();
            let source = ed.focused_view(ed.focused_frame().unwrap()).unwrap();
            let buffer = ed.create_buffer(BufferSpec::scratch("target").with_text(Text::from("keep me\n")));
            let state_id = ed.reg.states.id(state).unwrap();
            let unit = ed.units.open("test");
            let mut reg = Registrar::new(ed, unit, OwnerClass::User);
            let command = bind_x(&mut reg, state);
            modal::enter(cx, buffer, state_id).unwrap();
            let destination = ops::split_showing(cx, source, Axis::Horizontal, true, None, buffer).unwrap();
            (source, destination, command)
        });
        let mut dispatcher = Dispatcher {
            ime_commits,
            ..Dispatcher::new()
        };
        dispatcher.input(
            &t.core,
            InputEvent::Preedit {
                seq: InputSeq(1),
                text: "x".into(),
                cursor: None,
            },
        );
        let snapshot = t.update(|cx| Redisplay::new().run(cx, Urgency::Input).unwrap());
        let frame = &snapshot.frames[0];
        assert!(frame.ime.allowed);
        assert!(t.read(|ed| Compositions::of(ed, source, 0).is_some()));
        let geom = &frame.views.iter().find(|v| v.id == destination).unwrap().geom;
        let pos = ((geom.rect.x + 40) as f32, (geom.rect.y + 8) as f32);
        let click = InputEvent::Pointer {
            seq: InputSeq(2),
            frame: frame.id,
            kind: PointerKind::Press {
                button: MouseButton::Left,
                clicks: 1,
            },
            hit: hit_test(frame, pos.0, pos.1),
            pos,
            mods: Mods::empty(),
        };
        let commit = InputEvent::Text {
            seq: InputSeq(3),
            text: "x".into(),
            source: TextSource::Ime,
        };
        for event in [click, commit] {
            dispatcher.input(&t.core, event);
        }
        t.read(|ed| {
            assert_eq!(ed.focused_view(frame.id), Some(destination));
            assert!(Compositions::of(ed, source, 0).is_none());
            assert_eq!(ed.cmdloop.outside.last_command, should_run.then_some(command));
            assert_eq!(lossage::recent(ed).len(), usize::from(should_run));
        });
    }
}
