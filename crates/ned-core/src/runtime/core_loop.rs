// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The core loop waits without borrowing the editor. Each turn publishes changes before
//! answering callers waiting for the views. An idle loop arms no timers or self-wakes.

use std::cell::Cell;
use std::collections::VecDeque;
use std::future::{Future, pending, ready};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use ned_base::budget::{self, SpanId, StageTimes};
use ned_base::trace::{self, PanicReport};
use ned_base::{FrameId, InputSeq, defer_drop};
use ned_display::{
    BufferIndex, InputEvent, InputLane, InputOrigin, LifecycleEvent, QuitSource, UiMsg, Urgency,
};
use ned_text::Text;
use tokio::sync::oneshot;

use super::inbox::{Apply, ServiceLane, ServiceMsg, WakeKey};
use super::supervisor::{Elapsed, Stage, Stopwatch, WorkName};
use crate::api_registry::ApiView;
use crate::command::def::CmdError;
use crate::command::dispatch::{self, Dispatcher, ResolvedCall};
use crate::command::lookup;
use crate::cx::AsyncCx;
use crate::edit::commit;
use crate::edit::open_tx::{Caps, EditError, Origin, TxRef};
use crate::event::bus;
use crate::prompt::messages::{self, MESSAGES_LIMIT};
use crate::redisplay::Redisplay;
use crate::redisplay::index::{SelSnapshots, api_view, selections_sig};
use crate::registry::{RegisterError, Registrar};
use crate::server::{self, End};

pub const INPUT_SLICE: Duration = Duration::from_millis(8);
pub const SERVICE_BUDGET: Duration = Duration::from_millis(4);
/// Budget for one `Apply` closure or applier call and for the service step when input waits at an open gate.
pub const APPLY_BUDGET: Duration = Duration::from_millis(2);
pub const EVENT_ROUNDS: u32 = 8;
/// Consecutive self-wakes before the loop backs off to the next external wake.
pub const MAX_SELF_WAKES: u32 = 64;
pub const EXIT_COMMAND: &str = "editor.exit";
/// Platform quit asks even on a persistent server. A window close can just detach the frame.
pub const QUIT_COMMAND: &str = "server.exit";

#[derive(Clone, Debug, Default)]
pub struct PublishedViews {
    pub api: Arc<ArcSwap<ApiView>>,
    pub rescue: Arc<ArcSwap<BufferIndex>>,
}

#[derive(Debug, Default)]
pub struct CoreStats {
    turns: Cell<u64>,
    wakeups: Cell<u64>,
    self_wakes: Cell<u64>,
    inputs: Cell<u64>,
    services: Cell<u64>,
    work_left: Cell<bool>,
    skipped_redisplay: Cell<bool>,
}

impl CoreStats {
    pub fn turns(&self) -> u64 {
        self.turns.get()
    }

    pub fn wakeups(&self) -> u64 {
        self.wakeups.get()
    }

    pub fn self_wakes(&self) -> u64 {
        self.self_wakes.get()
    }

    /// Includes keys queued behind a held gate.
    pub fn inputs(&self) -> u64 {
        self.inputs.get()
    }

    pub fn services(&self) -> u64 {
        self.services.get()
    }

    pub fn work_left(&self) -> bool {
        self.work_left.get()
    }

    pub fn skipped_redisplay(&self) -> bool {
        self.skipped_redisplay.get()
    }
}

enum Wake {
    GateExpired,
    Queued,
    Input(UiMsg),
    InputClosed,
    Service(ServiceMsg),
    Dirty,
    Quiet,
    Timer,
    Spinner,
    Deferred,
}

/// Requests that can change the target of a key belong in order with the keys.
fn ordered(msg: &UiMsg) -> bool {
    match msg {
        UiMsg::Lifecycle(LifecycleEvent::QuitRequested { source }) => source.asks(),
        UiMsg::Lifecycle(LifecycleEvent::CloseRequested { .. } | LifecycleEvent::DroppedFiles { .. })
        | UiMsg::QuestionShown(_) => true,
        _ => false,
    }
}

pub struct CoreLoop {
    core: AsyncCx,
    input: InputLane,
    service: ServiceLane,
    dispatcher: Dispatcher,
    redisplay: Redisplay,
    published: PublishedViews,
    api_version: u64,
    /// The signature of the selections the published API view holds.
    api_selections: u64,
    api_snapshots: SelSnapshots,
    queued: VecDeque<UiMsg>,
    /// Interactive input held in order during macro replay. It returns to the front of
    /// `queued` once replay ends.
    held: VecDeque<UiMsg>,
    deferred: bool,
    self_wakes: u32,
    redisplay_skipped: bool,
    unpublished: Vec<oneshot::Sender<()>>,
    exit: bool,
}

impl CoreLoop {
    pub fn new(core: AsyncCx, input: InputLane, service: ServiceLane, published: PublishedViews) -> Self {
        Self {
            core,
            input,
            service,
            dispatcher: Dispatcher::new(),
            redisplay: Redisplay::new(),
            published,
            api_version: 0,
            api_selections: 0,
            api_snapshots: SelSnapshots::default(),
            queued: VecDeque::new(),
            held: VecDeque::new(),
            deferred: false,
            self_wakes: 0,
            redisplay_skipped: false,
            unpublished: Vec::new(),
            exit: false,
        }
    }

    pub fn published(&self) -> PublishedViews {
        self.published.clone()
    }

    pub fn core(&self) -> &AsyncCx {
        &self.core
    }

    pub async fn run(mut self) {
        loop {
            let interrupt = Arc::clone(&self.core.services().interrupt);
            interrupt.set_gate_held(self.core.runtime().gate.held());
            let wake = self.wait().await;
            if matches!(wake, Wake::InputClosed) {
                break;
            }
            let batch = Stopwatch::start();
            self.core.runtime().oracle.begin_batch(Stage::Wake, batch);
            {
                let core = self.core.clone();
                let _turn = core.runtime().turn();
                let _busy = interrupt.busy();
                self.turn(wake);
            }
            let elapsed = batch.elapsed();
            budget::record(SpanId::CoreBatch, elapsed.wall);
            self.core.runtime().oracle.record_batch(elapsed.busy);
            if self.exit {
                break;
            }
            if !self.deferred && self.held.is_empty() && !self.input_waiting() {
                self.core.runtime().idle.notify_waiters();
            }
            tokio::task::yield_now().await;
        }
    }

    fn turn(&mut self, wake: Wake) {
        let stats = &self.core.runtime().stats;
        stats.wakeups.set(stats.wakeups.get() + 1);
        if matches!(wake, Wake::Spinner) {
            stats.turns.set(stats.turns.get() + 1);
            self.guarded("spinner", |l| {
                let services = l.core.services();
                l.redisplay
                    .turn_spinners(services.clock.now(), &services.publisher);
            });
            return;
        }
        let handled_ui = self.guarded("wake", |l| l.handle(wake)).unwrap_or(false);
        let had_input = self.input_step() || handled_ui;
        let services_left = self.guarded("services", Self::service_step).unwrap_or(false);
        self.guarded("timers", Self::timer_step);
        let events_left = self.guarded("events", Self::event_step).unwrap_or(false);
        self.guarded("background", Self::background_step);
        // What a prompt that opened in this turn finds queued was typed before anyone could see it.
        self.settle_lookups();
        if self.guarded("publish", |l| l.publish_step(had_input)).is_none() {
            self.redisplay.forget();
        }
        for caller in self.unpublished.drain(..) {
            let _ = caller.send(());
        }
        // Background work and publication can queue events after delivery. Their wakes are
        // suppressed inside the turn, so check for listeners before going idle.
        let queued = self
            .core
            .read(|r| crate::event::bus::awaited(r.editor()))
            .unwrap_or(false);
        let left = services_left || events_left || queued;
        self.deferred = left && self.self_wakes < MAX_SELF_WAKES;
        if left && self.self_wakes >= MAX_SELF_WAKES {
            tracing::warn!(
                target: "ned_core",
                "{MAX_SELF_WAKES} self-wakes in a row; waiting for the next external wake"
            );
        }
        let stats = &self.core.runtime().stats;
        stats.work_left.set(self.deferred);
        stats.skipped_redisplay.set(self.redisplay_skipped);
        stats.turns.set(stats.turns.get() + 1);
    }

    fn guarded<R>(&mut self, what: &str, step: impl FnOnce(&mut Self) -> R) -> Option<R> {
        match trace::catch(|| step(self)) {
            Ok(r) => Some(r),
            Err(panic) => {
                self.contain(what, panic);
                None
            }
        }
    }

    async fn wait(&mut self) -> Wake {
        loop {
            let wake = self.next_wake().await;
            if matches!(wake, Wake::Input(_)) {
                self.count_input();
            }
            match wake {
                // Exit closes the gate before the request that stops the loop arrives.
                Wake::Input(UiMsg::Lifecycle(LifecycleEvent::QuitRequested {
                    source: QuitSource::Ended,
                })) => return wake,
                Wake::Input(_) | Wake::Service(_) if self.core.runtime().gate.closed() => continue,
                Wake::Input(UiMsg::Input(event)) if !self.core.runtime().gate.open() => {
                    if let Some(menu) = self.core.runtime().gate.pending_menu() {
                        menu.push(&self.core.runtime().gate, event);
                    } else if matches!(event, InputEvent::Key { .. } | InputEvent::Focus { .. })
                        && lookup::any(&self.core)
                    {
                        // A quit or focus change can end the lookup's hold on these keys.
                        return Wake::Input(UiMsg::Input(event));
                    } else {
                        self.queued.push_back(UiMsg::Input(event));
                    }
                }
                wake => return wake,
            }
        }
    }

    async fn next_wake(&mut self) -> Wake {
        let core = &self.core;
        let rt = core.runtime();
        let clock = Arc::clone(&core.services().clock);
        let sleep = |at: Option<Instant>| wait_for(at.map(|t| clock.sleep_until(t)));
        let sleep_recurring = |at: Option<Instant>| wait_for(at.map(|t| clock.sleep_until_recurring(t)));
        let deadline = rt.gate.deadline();
        let quiet = self.redisplay_skipped.then(|| rt.gate.quiet_until()).flatten();
        let (timer, recurring) = core.read(|r| r.editor().timers.deadlines()).unwrap_or_default();
        let spin = self.redisplay.spinners.clock.next;
        let open = rt.gate.open();
        let queued = !self.queued.is_empty() || !rt.front.is_empty();
        tokio::select! {
            biased;
            () = sleep(deadline) => Wake::GateExpired,
            () = ready(()), if open && queued => Wake::Queued,
            m = self.input.recv() => m.map_or(Wake::InputClosed, Wake::Input),
            Some(m) = self.service.recv() => Wake::Service(m),
            () = rt.wake.woken() => Wake::Dirty,
            () = sleep(quiet) => Wake::Quiet,
            () = sleep(timer) => Wake::Timer,
            () = sleep_recurring(recurring) => Wake::Timer,
            () = sleep_recurring(spin) => Wake::Spinner,
            () = ready(()), if self.deferred => Wake::Deferred,
        }
    }

    fn count_input(&self) {
        let stats = &self.core.runtime().stats;
        stats.inputs.set(stats.inputs.get() + 1);
    }

    fn handle(&mut self, wake: Wake) -> bool {
        let mut ui = false;
        match wake {
            Wake::Deferred => {
                self.self_wakes += 1;
                let stats = &self.core.runtime().stats;
                stats.self_wakes.set(stats.self_wakes.get() + 1);
                return false;
            }
            Wake::GateExpired => self.background_expired(),
            Wake::Input(msg @ UiMsg::Input(_)) => self.queued.push_back(msg),
            Wake::Input(msg) if ordered(&msg) => self.queued.push_back(msg),
            Wake::Input(msg) => {
                self.ui_msg(msg);
                ui = true;
            }
            Wake::Service(m) => self.service_msg(m),
            Wake::Queued | Wake::Dirty | Wake::Quiet | Wake::Timer | Wake::Spinner | Wake::InputClosed => {}
        }
        self.self_wakes = 0;
        ui
    }

    /// Detached tokens still receive interrupts while a worker holds an `InterruptOffer`.
    fn background_expired(&mut self) {
        // One that looks something up does not expire: it keeps the gate or lends it.
        self.settle_lookups();
        let core = &self.core;
        let rt = core.runtime();
        let now = core.services().clock.now();
        for (inv, name) in rt.gate.expired(now) {
            let busy: Option<Arc<str>> = (!rt.gate.shows_worker(inv)).then(|| format!("⋯ {name}").into());
            rt.gate.background(inv);
            if let Some(running) = rt.running.borrow_mut().get_mut(inv) {
                running.cancel.detach();
                running.region = core
                    .read(|r| crate::select::ops::RegionAtResume::of(r.editor(), running.view))
                    .ok()
                    .flatten();
                // Edits after backgrounding start a new undo node.
                running.generation += 1;
                running.busy.clone_from(&busy);
            }
            if let Some(text) = busy {
                core.update_unborrowed(|cx| {
                    cx.editor().messages.push(Arc::clone(&text));
                    cx.editor().echo_progress(text);
                });
            }
        }
    }

    /// Use the core clock so machine load cannot split a manual-clock test's input batch.
    fn input_step(&mut self) -> bool {
        let clock = Arc::clone(&self.core.services().clock);
        let started = clock.now();
        let mut had_input = false;
        self.release_held();
        while !self.core.runtime().gate.closed()
            && clock.now().saturating_duration_since(started) < INPUT_SLICE
        {
            self.settle_lookups();
            let gate = &self.core.runtime().gate;
            let menu = gate.pending_menu();
            if menu.is_none() && !gate.open() {
                break;
            }
            // A key that waited for its package goes before what was typed after it, and in its macro's place.
            let returned = menu
                .is_none()
                .then(|| self.dispatcher.returned(&self.core))
                .flatten();
            let waited = returned.is_some();
            let Some(msg) = returned.map(UiMsg::Input).or_else(|| self.next_input()) else {
                break;
            };
            if menu.is_some() && ordered(&msg) {
                self.queued.push_front(msg);
                break;
            }
            if let Some(menu) = menu
                && let UiMsg::Input(event) = msg
            {
                menu.push(&self.core.runtime().gate, event);
                continue;
            }
            // A release changes nothing on screen by itself, so it asks for no frame.
            had_input |= !matches!(msg, UiMsg::Input(InputEvent::KeyUp { .. }));
            if !waited && (self.holds(&msg) || (ordered(&msg) && !self.held.is_empty())) {
                self.held.push_back(msg);
                continue;
            }
            if let Err(panic) = trace::catch(|| self.ui_msg(msg)) {
                self.dispatcher.clear_prefix(&self.core);
                self.contain("input", panic);
            }
            self.release_held();
        }
        self.dispatcher.forget_hit_frame();
        had_input
    }

    fn settle_lookups(&mut self) {
        if !self.core.runtime().gate.closed() && lookup::any(&self.core) {
            self.guarded("lookup", Self::settle_input);
        }
    }

    fn settle_input(&mut self) {
        let core = self.core.clone();
        lookup::resume(&core);
        if lookup::waits(&core) {
            let mut came = core.runtime().front.take();
            came.append(&mut self.held);
            came.append(&mut self.queued);
            while let Some(msg) = came.pop_front().or_else(|| self.take_input()) {
                match msg {
                    UiMsg::Input(event) if lookup::quit(&core, &event, &mut self.queued) => {}
                    // The focus tells whose keys follow, so it does not wait with them.
                    UiMsg::Input(event @ InputEvent::Focus { .. }) => {
                        self.dispatcher.input(&core, event);
                        lookup::focus_moved(&core, &mut self.queued);
                    }
                    msg => {
                        self.handle(Wake::Input(msg));
                    }
                }
                if !lookup::waits(&core) {
                    break;
                }
            }
            self.queued.append(&mut came);
        }
        lookup::settle(&core, &mut self.queued);
    }

    /// Keep presses, releases, focus and pointer events in order. Interrupts can still stop replay.
    fn holds(&self, msg: &UiMsg) -> bool {
        let interactive = match msg {
            UiMsg::Input(InputEvent::Key {
                chord,
                origin,
                interrupt,
                ..
            }) => {
                *origin != InputOrigin::Replay
                    && interrupt.is_none()
                    && !self.core.runtime().gate.interrupts(chord)
            }
            UiMsg::Input(_) | UiMsg::Lifecycle(LifecycleEvent::DroppedFiles { .. }) => true,
            _ => false,
        };
        interactive && self.replaying()
    }

    fn replaying(&self) -> bool {
        self.core
            .read(|r| crate::command::kbd_macro::replay_pending(r.editor()))
            .unwrap_or(false)
    }

    fn release_held(&mut self) {
        if self.held.is_empty() || self.replaying() {
            return;
        }
        while let Some(msg) = self.held.pop_back() {
            self.queued.push_front(msg);
        }
    }

    fn next_input(&mut self) -> Option<UiMsg> {
        self.core
            .runtime()
            .front
            .pop()
            .or_else(|| self.queued.pop_front())
            .or_else(|| self.take_input())
    }

    fn take_input(&mut self) -> Option<UiMsg> {
        let msg = self.input.try_recv()?;
        self.count_input();
        Some(msg)
    }

    fn ui_msg(&mut self, msg: UiMsg) {
        let core = self.core.clone();
        if matches!(msg, UiMsg::Input(_)) {
            self.enter(Stage::Input);
        } else {
            self.enter(Stage::Window);
            self.dispatcher.forget_hit_frame();
        }
        match msg {
            UiMsg::Input(ev) => {
                let seq = ev.seq();
                if let Some(seq) = seq {
                    self.note_input(seq);
                }
                self.dispatcher.input(&core, ev);
                if let Some(seq) = seq {
                    self.redisplay.note_dispatched(seq, budget::monotonic_us());
                }
            }
            UiMsg::QuestionShown(id) => core.update_unborrowed(|cx| {
                cx.gate().release_question(id);
                let now = cx.services().clock.now();
                crate::prompt::buffer::displayed(cx.editor(), id, now);
            }),
            UiMsg::Resize {
                frame,
                size_px,
                scale,
            } => core.update_unborrowed(|cx| {
                let ed = cx.editor();
                ed.dirty_mut().geometry = true;
                let Some(f) = ed.frames.get_mut(frame) else {
                    return;
                };
                f.size_px = size_px;
                f.scale = scale;
                // Width-dependent buffers such as man pages need to reflow.
                crate::view::ops::layout_changed(ed, frame);
            }),
            UiMsg::Metrics(table) => {
                core.update_unborrowed(|cx| crate::view::frame::set_metrics(cx, None, table));
            }
            // A new frame must reach the UI before it can retry the first font book.
            UiMsg::FontsUnavailable => core.update_unborrowed(|cx| {
                cx.editor().ext.remove::<crate::view::frame::InitialFontMetrics>();
            }),
            UiMsg::FrameMetrics { frame, table } => {
                core.update_unborrowed(|cx| crate::view::frame::set_metrics(cx, Some(frame), table));
            }
            UiMsg::Lifecycle(LifecycleEvent::QuitRequested { source }) => self.quit_requested(source),
            UiMsg::Lifecycle(LifecycleEvent::SessionEnding) => {
                core.update_unborrowed(|cx| self.exit |= !server::end(cx, End::SessionEnding(None)));
            }
            UiMsg::Logout(ready) => {
                core.update_unborrowed(|cx| {
                    server::end(cx, End::SessionEnding(Some(ready)));
                });
            }
            UiMsg::Lifecycle(LifecycleEvent::OpenFiles(paths)) => server::open_files(&core, paths, None),
            UiMsg::Lifecycle(LifecycleEvent::DroppedFiles {
                frame,
                attachment,
                paths,
            }) => {
                if core.read(|r| server::matches_attachment(r.editor(), frame, attachment)) == Ok(true) {
                    server::open_files(&core, paths, Some(frame));
                }
            }
            UiMsg::Lifecycle(LifecycleEvent::Reopen) => core.update_unborrowed(server::reopen),
            UiMsg::Lifecycle(LifecycleEvent::Command(name)) => self.menu_command(name),
            UiMsg::Lifecycle(LifecycleEvent::QuickTerminalKey) => {
                core.update_unborrowed(server::quick_key_pressed);
            }
            UiMsg::Lifecycle(LifecycleEvent::QuickTerminalLeft { frame }) => {
                core.update_unborrowed(|cx| server::quick_focus_left(cx, frame));
            }
            UiMsg::Lifecycle(LifecycleEvent::CloseRequested { frame, attachment }) => {
                self.close_requested(frame, attachment);
            }
            UiMsg::Lifecycle(LifecycleEvent::WindowLost { frame, attachment }) => {
                core.update_unborrowed(|cx| {
                    if server::matches_attachment(cx.editor(), frame, attachment) {
                        self.exit |= !server::window_lost(cx, frame);
                    }
                });
            }
            UiMsg::Lifecycle(event) => self.redisplay.spinners.lifecycle(event),
            UiMsg::UiReady { frame, attachment } => {
                core.update_unborrowed(|cx| server::window_result(cx, frame, attachment, Ok(())));
            }
            UiMsg::FrameFailed { frame, attachment, reason } => {
                core.update_unborrowed(|cx| server::window_result(cx, frame, attachment, Err(reason)));
            }
            UiMsg::Clipboard(client) => *core.runtime().clipboard.borrow_mut() = Some(client),
            UiMsg::Display(event) => core.update_unborrowed(|cx| server::display_event(cx, event)),
            UiMsg::Note(text) => core.update_unborrowed(|cx| cx.editor().message(text)),
            UiMsg::FontKept { reason, family } => core.update_unborrowed(|cx| {
                cx.editor()
                    .message(format!("[ned][warning] {reason}; drawing with `{family}`"));
            }),
            UiMsg::GpuChanged {
                backend,
                adapter,
                refused,
            } => core.update_unborrowed(|cx| {
                let backend = backend.name();
                cx.editor().message(match refused {
                    None => format!("[ned] render.backend `{backend}`: drawing on {adapter}"),
                    Some(why) => format!(
                        "[ned][warning] render.backend `{backend}` gave no device ({why}); drawing on {adapter}"
                    ),
                });
            }),
        }
    }

    /// Raise the frame for a platform quit because answers go to the focused window.
    fn quit_requested(&mut self, source: QuitSource) {
        if source == QuitSource::Ended {
            self.exit = true;
        } else if source.asks() {
            let mut frame = None;
            self.core.update_unborrowed(|cx| frame = server::asking_frame(cx));
            match frame.filter(|frame| self.run_in(*frame, QUIT_COMMAND)) {
                Some(frame) => self
                    .core
                    .update_unborrowed(|cx| server::raise(cx.editor(), frame)),
                None => self.end_unasked("a quit with no frame to ask in"),
            }
        } else {
            self.end_unasked("an interrupt");
        }
    }

    fn menu_command(&mut self, name: &'static str) {
        let mut frame = None;
        self.core
            .update_unborrowed(|cx| frame = server::command_frame(cx));
        if let Some(frame) = frame
            && !self.run_in(frame, name)
        {
            self.core.update_unborrowed(|cx| {
                cx.editor()
                    .message(format!("the menu's command `{name}` is not defined"));
            });
        }
    }

    /// The application makes recovery copies after the loop stops.
    fn end_unasked(&mut self, why: &'static str) {
        let mut handled = false;
        self.core
            .update_unborrowed(|cx| handled = server::end(cx, End::Unasked(why)));
        self.exit |= !handled;
    }

    /// A second close can arrive before the UI learns that the frame was detached.
    fn close_requested(&mut self, frame: FrameId, attachment: u64) {
        let attached = self
            .core
            .read(|r| server::matches_attachment(r.editor(), frame, attachment));
        if attached == Ok(true) && !self.run_in(frame, EXIT_COMMAND) {
            self.exit = true;
        }
    }

    fn run_in(&self, frame: FrameId, name: &str) -> bool {
        use ned_display::TermState;

        use crate::buffer::BufferKind;
        use crate::command::{ArgValue, Args};
        use crate::term::TermViewSource;
        use crate::value::Value;

        let call = self.core.read(|r| {
            let ed = r.editor();
            let view = match name {
                QUIT_COMMAND | EXIT_COMMAND | "frame.new" => ed.frames.get(frame)?.tab()?.selected,
                _ => ed.focused_view(frame)?,
            };
            let buffer = ed.buffers.get(ed.views.get(view)?.buffer)?;
            let name = match (name, &buffer.kind) {
                ("clipboard.copy", BufferKind::Terminal(_)) => "terminal.copy_region",
                ("clipboard.paste", BufferKind::Terminal(_)) => "terminal.paste_clipboard",
                ("select.buffer", BufferKind::Terminal(_))
                    if buffer.ext.get::<TermViewSource>().is_some_and(|source| {
                        matches!(source.state, TermState::Char | TermState::Passthrough)
                    }) =>
                {
                    let args = Args(smallvec::smallvec![ArgValue::Text(Arc::from(name))]);
                    return ResolvedCall::mouse(ed, "terminal.copy_select", Some(args), frame, view);
                }
                _ => name,
            };
            // A stale mark must never cut text outside the visible selection.
            let args = matches!(name, "edit.kill_region" | "clipboard.copy")
                .then(|| Args(smallvec::smallvec![ArgValue::Value(Value::Bool(true))]));
            ResolvedCall::mouse(ed, name, args, frame, view)
        });
        let Ok(Some(call)) = call else {
            return false;
        };
        dispatch::dispatch(&self.core, call);
        true
    }

    fn note_input(&mut self, seq: InputSeq) {
        let now = budget::monotonic_us();
        self.redisplay.note_input(
            seq,
            StageTimes {
                core_start: now,
                ..StageTimes::default()
            },
        );
    }

    /// After exit is decided, reject edits so callers never see success for a lost edit.
    fn service_step(&mut self) -> bool {
        let started = Instant::now();
        while started.elapsed() < self.service_budget() {
            let Some(msg) = self.service.try_recv() else {
                break;
            };
            self.service_msg(msg);
        }
        while started.elapsed() < self.service_budget() {
            let streams = &self.core.runtime().streams;
            let Some((mut stream, _stepping)) = streams.take_ready() else {
                break;
            };
            self.enter(Stage::Services);
            let mut origin = "stream";
            let call = Stopwatch::start();
            let stepped = trace::catch(|| {
                origin = stream.origin();
                self.core.update(|cx| stream.step(cx))
            });
            self.timed(origin, call.elapsed());
            match stepped {
                Ok(Ok(progress)) => streams.put_back(stream, progress),
                Ok(Err(reentrant)) => {
                    tracing::error!(target: "ned_core", "{reentrant}");
                    streams.put_back(stream, super::batch_apply::Progress::More);
                }
                Err(panic) => {
                    drop(stream);
                    self.contain(origin, panic);
                }
            }
        }
        !self.core.runtime().gate.closed() && self.core.runtime().streams.has_ready()
    }

    fn input_waiting(&self) -> bool {
        !self.input.is_empty() || !self.queued.is_empty() || !self.core.runtime().front.is_empty()
    }

    fn service_budget(&self) -> Duration {
        // The preceding call in this same batch may have decided to exit.
        if self.core.runtime().gate.closed() {
            return Duration::ZERO;
        }
        if self.input_waiting() && self.core.runtime().gate.open() {
            APPLY_BUDGET
        } else {
            SERVICE_BUDGET
        }
    }

    fn service_msg(&mut self, msg: ServiceMsg) {
        self.enter(Stage::Services);
        let stats = &self.core.runtime().stats;
        stats.services.set(stats.services.get() + 1);
        match msg {
            ServiceMsg::Apply(apply) => self.apply(apply),
            ServiceMsg::Wake(WakeKey::Stream(id)) => self.core.runtime().streams.mark_ready(id),
            // A wake alone lets redisplay retry a skipped snapshot once the UI takes the last one.
            ServiceMsg::Wake(WakeKey::Redisplay | WakeKey::Terminal(_) | WakeKey::Feature(_)) => {}
            ServiceMsg::Spawn(start) => start(&self.core),
            ServiceMsg::Published(caller) => self.unpublished.push(caller),
        }
    }

    fn apply(&mut self, apply: Apply) {
        let Apply { origin, f } = apply;
        let call = Stopwatch::start();
        let result = trace::catch(|| self.core.update(|cx| f(cx)));
        self.timed(origin, call.elapsed());
        match result {
            Ok(Ok(())) => {}
            Ok(Err(reentrant)) => tracing::error!(target: "ned_core", "{reentrant}"),
            Err(panic) => self.contain(origin, panic),
        }
    }

    /// Records wall time for the call's budget and busy time for the stall oracle.
    fn timed(&self, origin: &'static str, elapsed: Elapsed) {
        budget::record(SpanId::ServiceApply, elapsed.wall);
        let oracle = self.core.stalls();
        oracle.record_apply(origin, elapsed.busy);
        oracle.name_work(WorkName::Origin(origin), elapsed.busy);
    }

    fn enter(&self, stage: Stage) {
        self.core.runtime().oracle.enter(stage);
    }

    /// No transaction may span steps, so a panic rolls back all open transactions.
    fn contain(&self, origin: &str, panic: PanicReport) {
        self.core.update_unborrowed(|cx| {
            commit::rollback_owned(cx, |_| true);
            cx.editor().taint();
            cx.editor().report_error(origin, &CmdError::Internal(panic));
        });
    }

    fn timer_step(&mut self) {
        let now = self.core.services().clock.now();
        let due = self
            .core
            .read(|r| r.editor().timers.next_due())
            .ok()
            .flatten()
            .is_some_and(|t| t <= now);
        if due {
            self.enter(Stage::Timers);
            self.core.update_unborrowed(|cx| {
                for (_, callback) in cx.editor().timers.take_due(now) {
                    cx.fire(&callback, Vec::new(), None);
                }
            });
        }
    }

    fn event_step(&mut self) -> bool {
        self.enter(Stage::Events);
        for _ in 0..EVENT_ROUNDS {
            let delivered = self.core.update(|cx| {
                let events = cx.editor().take_events();
                let any = !events.is_empty();
                bus::deliver(cx, events);
                any
            });
            if !matches!(delivered, Ok(true)) {
                return false;
            }
        }
        self.core.read(|r| r.editor().has_events()).unwrap_or(false)
    }

    fn background_step(&mut self) {
        self.enter(Stage::Background);
        let steps = self
            .core
            .read(|r| r.editor().reg.hooks.background.clone())
            .unwrap_or_default();
        for step in steps {
            let call = Stopwatch::start();
            let result = trace::catch(|| self.core.update(|cx| (step.step)(cx)));
            self.timed(step.purpose, call.elapsed());
            if let Err(panic) = result {
                self.contain(step.purpose, panic);
            }
        }
    }

    fn publish_step(&mut self, had_input: bool) {
        self.enter(Stage::Publish);
        Self::sync_messages(&self.core);
        self.publish_views();
        let core = &self.core;
        let rt = core.runtime();
        let now = core.services().clock.now();
        let quiet = rt.gate.quiet_until().is_some_and(|t| now < t);
        if quiet {
            self.redisplay_skipped = true;
            return;
        }
        self.redisplay_skipped = false;
        let why = if had_input {
            Urgency::Input
        } else {
            Urgency::Background
        };
        let publisher = core.services().publisher.clone();
        if !publisher.should_build(why) {
            return;
        }
        rt.oracle.enter(Stage::Redisplay);
        let redisplay = &mut self.redisplay;
        let built = trace::catch(|| core.update(|cx| redisplay.run(cx, why)));
        if let Some((buffer, busy)) = redisplay.take_slowest_view() {
            rt.oracle.name_work(WorkName::View(buffer), busy);
        }
        match built {
            Ok(Ok(Some(mut snapshot))) => {
                let _span = budget::span(SpanId::Publish);
                snapshot.times.published = budget::monotonic_us();
                match why {
                    Urgency::Input => publisher.publish_input(snapshot),
                    Urgency::Background => publisher.publish(snapshot),
                }
            }
            Ok(Ok(None)) => {}
            Ok(Err(reentrant)) => tracing::error!(target: "ned_core", "{reentrant}"),
            Err(panic) => {
                self.redisplay.forget();
                self.contain("redisplay", panic);
            }
        }
    }

    pub fn sync_messages(core: &AsyncCx) {
        core.update_unborrowed(|cx| {
            let ed = cx.editor();
            let Some(buffer) = ed.messages.buffer else {
                return;
            };
            let lines = ed.messages.take_unsynced();
            // Errors still reach the echo area and the in-memory log after the buffers close.
            if lines.is_empty() || ed.ending() {
                return;
            }
            let followers = messages::followers(ed, buffer);
            let text: String = lines.iter().map(|(l, _)| format!("{l}\n")).collect();
            let appended = cx
                .edit_with(buffer, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
                .and_then(|mut tx| append_log(&mut tx, &text));
            match appended {
                Ok(dropped) => {
                    let at = cx.services().clock.wall();
                    crate::prompt::messages_look::appended(cx.editor(), buffer, &lines, dropped, at);
                    if dropped > 0 {
                        let lines = u32::try_from(dropped).unwrap_or(u32::MAX);
                        for (id, view) in cx.editor().views.iter_mut() {
                            if view.buffer == buffer && !followers.contains(&id) {
                                let mut top = view.layout.top();
                                top.block = top.block.saturating_sub(lines);
                                view.layout.adjust_top(top);
                            }
                        }
                    }
                    messages::follow(cx.editor(), buffer, &followers);
                }
                Err(err) => tracing::error!(target: "ned_core", "cannot append to Messages: {err}"),
            }
        });
    }

    fn publish_views(&mut self) {
        let redisplay = &mut self.redisplay;
        let snapshots = &mut self.api_snapshots;
        let api = Arc::clone(&self.published.api);
        let (version, published_selections) = (self.api_version + 1, self.api_selections);
        let views = self.core.update(|cx| {
            let ed = cx.editor();
            let index = redisplay.index(ed);
            let selections = selections_sig(ed);
            let current = api.load();
            let same = Arc::ptr_eq(&current.buffers, &index)
                && Arc::ptr_eq(&current.diagnostics, &ed.diagnostics.snapshot())
                && selections == published_selections;
            let view = (!same).then(|| api_view(ed, Arc::clone(&index), version, snapshots));
            (index, view, selections)
        });
        let Ok((index, view, selections)) = views else {
            return;
        };
        if !Arc::ptr_eq(&self.published.rescue.load(), &index) {
            defer_drop(self.published.rescue.swap(index));
        }
        if let Some(view) = view {
            self.api_version = version;
            self.api_selections = selections;
            defer_drop(self.published.api.swap(Arc::new(view)));
        }
    }
}

fn append_log(tx: &mut TxRef<'_>, text: &str) -> Result<usize, EditError> {
    let end = tx.text().map_or(0, Text::len);
    tx.insert(end, text)?;
    let lines = tx.text().map_or(0, |t| t.line_count() as usize);
    let Some(excess) = lines.checked_sub(MESSAGES_LIMIT).filter(|n| *n > 0) else {
        return Ok(0);
    };
    let first_kept = u32::try_from(excess).unwrap_or(u32::MAX);
    let cut = tx.text().map_or(0, |t| t.line_range(first_kept).start);
    tx.replace(0..cut, "")?;
    Ok(excess)
}

async fn wait_for(sleep: Option<impl Future<Output = ()>>) {
    match sleep {
        Some(sleep) => sleep.await,
        None => pending().await,
    }
}

#[cfg(test)]
#[test]
fn a_decided_end_skips_the_rest_of_the_batch_but_hears_the_exit() {
    let t = crate::server::tests::TestCore::new();
    let (ui, input) = ned_display::input_lane();
    let (calls, lane) = super::service_lane();
    let mut core = CoreLoop::new(t.core.clone(), input, lane, PublishedViews::default());
    calls.apply("exit", server::decide_end);
    calls.apply("later", |cx| cx.editor().message("too late"));
    core.service_step();
    assert!(t.read(crate::editor::Editor::ending));
    assert!(!t.read(|ed| ed.messages.lines().any(|line| line.contains("too late"))));
    ui.send(UiMsg::Lifecycle(LifecycleEvent::Command("test.late")));
    ui.send(UiMsg::Lifecycle(LifecycleEvent::QuitRequested {
        source: QuitSource::Ended,
    }));
    let wake = tokio::task::LocalSet::new().block_on(&t.rt, core.wait());
    core.handle(wake);
    assert!(core.exit);
}

#[cfg(test)]
#[test]
fn focus_waits_in_order_with_typing_during_macro_replay() {
    use crate::command::kbd_macro::{self, KbdMacro};
    use crate::command::{CommandDef, Handler};
    use crate::keymap::Binding;
    use ned_display::TextSource;

    #[derive(Default)]
    struct Destinations(Vec<FrameId>);

    let t = crate::server::tests::TestCore::new();
    let (tx, input) = ned_display::input_lane();
    let (_, lane) = super::service_lane();
    let mut core = CoreLoop::new(t.core.clone(), input, lane, PublishedViews::default());
    let (first, second) = t.update(|cx| {
        let first = server::current(cx.editor()).expect("the startup frame");
        let second = server::open_new_frame(cx, server::Frontend::Gui, None).expect("a display");
        let ed = cx.editor();
        server::focus_frame(ed, first);
        let unit = ed.units.open("test");
        let mut reg = Registrar::new(ed, unit, crate::registry::OwnerClass::User);
        let record = Handler::Sync(|cx, inv, _| {
            cx.editor().ext.get_or_default::<Destinations>().0.push(inv.frame);
            Ok(())
        });
        reg.command(CommandDef::anywhere("test.record", "Record the frame.", record))
            .expect("defined");
        reg.bind_printable("global", Binding::command("test.record"));
        ed.ext.insert(super::feed::InputFeed::new(tx.downgrade()));
        (first, second)
    });
    let text = |n| {
        UiMsg::Input(InputEvent::Text {
            seq: InputSeq(n),
            text: "z".into(),
            source: TextSource::Paste,
        })
    };
    t.update(|cx| {
        let keys = KbdMacro::parse("x").expect("macro");
        kbd_macro::call_macro(cx, &keys, Some(2), false, None).expect("start");
    });
    tx.send(text(1));
    tx.send(UiMsg::Input(InputEvent::Focus {
        frame: second,
        focused: true,
    }));
    tx.send(text(2));
    tokio::task::LocalSet::new().block_on(&t.rt, async {
        core.input_step();
    });
    let frames = t.read(|ed| ed.ext.get::<Destinations>().expect("commands ran").0.clone());
    assert_eq!(frames, [first, first, first, second]);
}

#[cfg(test)]
#[test]
fn a_custom_quit_key_interrupts_between_macro_rounds() {
    use crate::command::kbd_macro::{self, KbdMacro};
    use crate::keymap::Binding;
    use crate::option::store::{SetRequest, set_now};
    use crate::option::{OptScope, Source};
    use crate::value::Value;
    use ned_display::{KeyInput, KeyboardOpts, chord_of};

    let t = crate::server::tests::TestCore::new();
    let (tx, input) = ned_display::input_lane();
    let (_, lane) = super::service_lane();
    let core = CoreLoop::new(t.core.clone(), input, lane, PublishedViews::default());
    let key = KeyInput::try_spec("C-q").expect("key").remove(0);
    let chord = chord_of(&key, &KeyboardOpts::default()).expect("chord");
    t.update(|cx| {
        let ed = cx.editor();
        let unit = ed.units.open("keys");
        let mut reg = Registrar::new(ed, unit, crate::registry::OwnerClass::User);
        reg.bind("global", "C-q", Binding::command("keyboard.quit_dwim"))
            .expect("bind");
        let option = ed
            .reg
            .options
            .id(super::gate::INTERRUPT_KEYS.name)
            .expect("option");
        ed.ext.insert(super::feed::InputFeed::new(tx.downgrade()));
        set_now(
            cx,
            SetRequest {
                option,
                scope: OptScope::Global,
                value: Some(Value::List([Value::from("C-q")].into())),
                source: Source::Session,
            },
        )
        .expect("use quit key");
        let keys = KbdMacro::parse("a").expect("macro");
        kbd_macro::call_macro(cx, &keys, Some(2), false, None).expect("start");
        assert_eq!(chord.key(), Some(cx.gate().interrupt_key()));
    });
    assert!(core.replaying());
    assert!(
        core.holds(&UiMsg::Input(InputEvent::KeyUp { press: InputSeq(1) })),
        "a release does not overtake the press held before it"
    );
    assert!(!core.holds(&UiMsg::Input(InputEvent::Key {
        seq: InputSeq(1),
        key,
        chord,
        interrupt: None,
        bypassed: false,
        origin: InputOrigin::Interactive,
    })));
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod lookup_tests {
    use std::rc::Rc;

    use ned_base::{CancelToken, InvocationId};
    use ned_display::{InputSender, KeyInput, KeySeq, KeyboardOpts, chord_of};
    use smallvec::SmallVec;

    use super::*;
    use crate::command::args::{ArgSpec, ArgValue, Args, Initial};
    use crate::command::def::{CmdResult, CommandDef, Handler};
    use crate::command::invocation::{Invocation, InvokeOrigin, Prefix};
    use crate::cx::Cx;
    use crate::keymap::Binding;
    use crate::prompt::buffer::{self as prompts, Kind, Opening};
    use crate::prompt::{self, Asker};
    use crate::runtime::GateState;
    use crate::server::tests::TestCore;

    #[derive(Default)]
    struct Typed(String);

    fn typed(cx: &mut Cx<'_>, _: &Invocation, args: &Args) -> CmdResult {
        if let Some(ArgValue::Text(text)) = args.get(0) {
            cx.editor().ext.get_or_default::<Typed>().0.push_str(text);
        }
        Ok(())
    }

    #[derive(Default)]
    struct Ends {
        found: Rc<tokio::sync::Notify>,
        lost: Rc<tokio::sync::Notify>,
    }

    async fn pick(core: AsyncCx, inv: Invocation) -> CmdResult {
        let (found, lost) = core.update(|cx| {
            let ends = cx.editor().ext.get_or_default::<Ends>();
            (Rc::clone(&ends.found), Rc::clone(&ends.lost))
        })?;
        let work = async {
            tokio::select! {
                () = found.notified() => Ok(()),
                () = lost.notified() => Err(CmdError::user("lost")),
            }
        };
        let ((), asker) = lookup::look_up(&core, &inv, work).await?;
        let spec = ArgSpec::Text {
            prompt: "Pick: ".into(),
            history: None,
            initial: Initial::Empty,
        };
        prompt::ask(&core, asker, &spec, None).await.map(drop)
    }

    fn switch(cx: &mut Cx<'_>, _: &Invocation, _: &Args) -> CmdResult {
        let ed = cx.editor();
        let here = ed.focused_frame();
        let other = ed.frames.keys().find(|frame| Some(*frame) != here);
        server::focus_frame(ed, other.expect("another frame"));
        Ok(())
    }

    struct Looking {
        t: TestCore,
        local: Rc<tokio::task::LocalSet>,
        l: CoreLoop,
        ui: InputSender,
        inv: InvocationId,
        cancel: CancelToken,
    }

    impl Looking {
        fn with(test: impl FnOnce(&mut Looking)) {
            let t = TestCore::new();
            let (ui, input) = ned_display::input_lane();
            let (_, lane) = super::super::service_lane();
            let l = CoreLoop::new(t.core.clone(), input, lane, PublishedViews::default());
            t.update(|cx| {
                // Any other command lets the keyboard go at once.
                cx.gate().set_gate_ms(0);
                let ed = cx.editor();
                let unit = ed.units.open("test");
                let mut reg = Registrar::new(ed, unit, crate::registry::OwnerClass::User);
                let pick = Handler::Async(|core, inv, _| Box::pin(pick(core, inv)));
                for (name, handler) in [
                    ("test.pick", pick),
                    ("test.typed", Handler::Sync(typed)),
                    ("test.switch", Handler::Sync(switch)),
                ] {
                    let def = CommandDef::anywhere(name, "Test.", handler);
                    reg.command(def).expect("a command");
                }
                for map in ["global", "prompt"] {
                    reg.bind_printable(map, Binding::command("test.typed"));
                }
            });
            let local = Rc::new(tokio::task::LocalSet::new());
            let _in_local = local.enter();
            let mut looking = Looking {
                t,
                local: Rc::clone(&local),
                l,
                ui,
                inv: InvocationId(0),
                cancel: CancelToken::never(),
            };
            looking.pick();
            test(&mut looking);
        }

        fn pick(&mut self) {
            let core = self.t.core.clone();
            let call = self.t.update(|cx| {
                let ed = cx.editor();
                let frame = ed.focused_frame().expect("a frame");
                ResolvedCall {
                    command: ed.reg.commands.id("test.pick").expect("the command"),
                    keys: KeySeq::Keys(SmallVec::new()),
                    origin: InvokeOrigin::Key,
                    input: InputOrigin::Interactive,
                    args: None,
                    prefix: Some(Prefix::None),
                    shift_translated: false,
                    frame,
                    view: ed.focused_view(frame).expect("a view"),
                    press: None,
                }
            });
            dispatch::dispatch(&core, call);
            self.inv = InvocationId(self.t.read(|ed| ed.cmdloop.next_invocation.0) - 1);
            let running = core.runtime().running.borrow();
            self.cancel = running.get(self.inv).expect("the command runs").cancel.clone();
        }

        fn find(&self) {
            self.t
                .update(|cx| cx.editor().ext.get_or_default::<Ends>().found.notify_waiters());
            self.poll();
            assert_eq!(self.prompts(), 1, "the picker is open");
        }

        fn lose(&self) {
            self.t
                .update(|cx| cx.editor().ext.get_or_default::<Ends>().lost.notify_waiters());
            self.poll();
        }

        fn poll(&self) {
            self.local.block_on(&self.t.rt, async {
                for _ in 0..4 {
                    tokio::task::yield_now().await;
                }
            });
        }

        fn prompts(&self) -> usize {
            self.t.read(|ed| ed.prompts.len())
        }

        fn state(&self) -> Option<GateState> {
            self.t.core.runtime().gate.state(self.inv)
        }

        fn dispatched(&self) -> String {
            let typed = |ed: &crate::Editor| ed.ext.get::<Typed>().map_or_else(String::new, |t| t.0.clone());
            self.t.read(typed)
        }
    }

    fn key(spec: &str) -> UiMsg {
        let key = KeyInput::try_spec(spec).expect("a key").remove(0);
        let chord = chord_of(&key, &KeyboardOpts::default()).expect("a press");
        UiMsg::Input(InputEvent::Key {
            seq: InputSeq(1),
            key,
            chord,
            interrupt: None,
            bypassed: false,
            origin: InputOrigin::Interactive,
        })
    }

    fn open_prompt(cx: &mut Cx<'_>, inv: Option<InvocationId>, frame: Option<FrameId>) -> ned_base::PromptId {
        let ed = cx.editor();
        let mut asker = Asker::focused(ed, CancelToken::never()).expect("a frame");
        asker.inv = inv;
        if let Some(frame) = frame {
            asker.frame = frame;
            asker.origin = ed.focused_view(frame).expect("a view");
        }
        let opening = Opening::new(Kind::Text, "Password: ", "/".into());
        prompts::open(cx, &asker, opening, None).expect("a prompt").0
    }

    #[test]
    fn a_prompt_no_command_asks_never_ends_the_wait_for_the_picker() {
        Looking::with(|x| {
            let prompt = x.t.update(|cx| open_prompt(cx, None, None));
            x.l.turn(Wake::GateExpired);
            x.t.update(|cx| prompts::close(cx, prompt, None));
            x.ui.send(key("o"));
            x.l.turn(Wake::Dirty);
            assert_eq!(x.state(), Some(GateState::Held));
            x.t.update(|cx| {
                let ed = cx.editor();
                let scratch = ed.buffers.by_name("scratch").expect("scratch");
                let second = ed.create_frame(scratch, (640, 480), 1.0);
                open_prompt(cx, None, Some(second));
            });
            x.l.turn(Wake::GateExpired);
            assert_eq!(x.state(), Some(GateState::Held));
            assert_eq!(x.dispatched(), "");
        });
    }

    #[test]
    fn a_prompt_that_opens_right_after_the_picker_does_not_get_the_query() {
        for same_command in [false, true] {
            Looking::with(|x| {
                x.ui.send(key("o"));
                x.find();
                let inv = same_command.then_some(x.inv);
                x.t.update(|cx| open_prompt(cx, inv, None));
                x.l.turn(Wake::Dirty);
                assert_eq!(x.dispatched(), "", "asked by the same command: {same_command}");
                x.ui.send(key("h"));
                x.l.turn(Wake::Dirty);
                assert_eq!(x.dispatched(), "h");
            });
        }
    }

    #[test]
    fn a_failed_lookup_keeps_the_release_of_an_earlier_press() {
        Looking::with(|x| {
            x.ui.send(key("o"));
            x.ui.send(UiMsg::Input(InputEvent::KeyUp { press: InputSeq(9) }));
            x.lose();
            x.l.settle_lookups();
            assert!(matches!(
                x.l.queued.pop_front(),
                Some(UiMsg::Input(InputEvent::KeyUp { press: InputSeq(9) }))
            ));
            assert!(x.l.queued.is_empty());
        });
    }

    #[test]
    fn a_prompt_that_closes_as_the_lookup_fails_leaves_nothing_for_the_window() {
        Looking::with(|x| {
            let prompt = x.t.update(|cx| open_prompt(cx, None, None));
            x.l.turn(Wake::Dirty);
            // The rest of a password must not reach the window if SSH gives up.
            x.ui.send(key("o"));
            x.t.update(|cx| prompts::close(cx, prompt, None));
            x.lose();
            x.l.turn(Wake::Dirty);
            assert_eq!(x.dispatched(), "");
        });
    }

    #[test]
    fn keys_after_a_quit_never_reach_a_picker_that_just_opened() {
        Looking::with(|x| {
            for spec in ["o", "C-g", "x"] {
                x.ui.send(key(spec));
            }
            x.find();
            x.l.turn(Wake::Dirty);
            assert!(x.cancel.is_cancelled());
            assert_eq!(x.prompts(), 0, "the picker closes with the quit");
            assert_eq!(x.dispatched(), "");
            x.poll();
            x.l.turn(Wake::Dirty);
            assert_eq!(x.dispatched(), "x", "the window gets what follows the quit");
        });
    }

    #[test]
    fn a_menu_command_that_moves_the_focus_gives_the_other_lookup_its_keyboard() {
        Looking::with(|x| {
            let first = x.inv;
            x.t.update(|cx| {
                let ed = cx.editor();
                let scratch = ed.buffers.by_name("scratch").expect("scratch");
                let second = ed.create_frame(scratch, (640, 480), 1.0);
                server::focus_frame(ed, second);
            });
            x.l.turn(Wake::Dirty);
            x.pick();
            assert_eq!(x.state(), Some(GateState::Held));
            x.ui.send(UiMsg::Lifecycle(LifecycleEvent::Command("test.switch")));
            x.l.settle_lookups();
            assert_eq!(x.state(), Some(GateState::Prompting(1)));
            assert_eq!(x.t.core.runtime().gate.state(first), Some(GateState::Held));
        });
    }

    #[test]
    fn keys_after_a_quit_never_answer_a_prompt_that_opened_before_the_loop_saw_them() {
        Looking::with(|x| {
            for spec in ["o", "C-g", "y"] {
                x.ui.send(key(spec));
            }
            x.t.update(|cx| open_prompt(cx, None, None));
            x.l.turn(Wake::Dirty);
            assert!(x.cancel.is_cancelled());
            assert_eq!(x.dispatched(), "");
            x.ui.send(key("h"));
            x.l.turn(Wake::Dirty);
            assert_eq!(x.dispatched(), "h");
        });
    }
}
