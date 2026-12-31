// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The event bus delivers one round per `update`. Once a synchronous script callback
//! must wait for the editor borrow to end, defer all remaining synchronous callbacks
//! in the round to preserve delivery order across languages.
//! Put the view handle first in `args` so coalescing keeps views of the same buffer separate.

use std::cell::{Cell, RefCell};
use std::collections::hash_map::Entry as Slot;
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ned_base::{BufferId, CancelToken, ErrorKind, Kinded, ModeId, SubId, UnitId, ViewId, WireId};
use rustc_hash::FxHashMap;
use slotmap::SlotMap;
use smallvec::SmallVec;

use super::hooks::defer;
use super::kinds::{EventKind, EventName};
use crate::buffer::BufferKind;
use crate::command::def::CmdError;
use crate::cx::{AsyncCx, Cx};
use crate::editor::Editor;
use crate::mode::{self, ModeDef};
use crate::registry::{Defs, RegisterError, Registrar};
use crate::runtime::core_loop::EVENT_ROUNDS;
use crate::runtime::supervisor::{Elapsed, HandlerTime, Stopwatch};
use crate::runtime::task::TaskScope;
use crate::runtime::{StallOracle, Then};
use crate::value::{Callback, Handle, ScriptError, ScriptFn, ScriptTask, SourceLoc, Value};

pub const FAILURES_TO_DISABLE: u8 = 3;

pub const SLOW_CALL: Duration = Duration::from_millis(4);

const NAMED_IN_WARNING: usize = 4;

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum Scope {
    #[default]
    Global,
    Buffer(BufferId),
    /// Matches major and minor modes, including derived modes. Mode events use the modes they name.
    Mode(ModeId),
    /// The mode may be defined after the subscription.
    ModeNamed(Arc<str>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Runner {
    Emit,
    /// The first truthy answer wins.
    AskAny,
    AskAll,
}

#[derive(Clone, Debug)]
pub struct Subscription {
    pub id: SubId,
    pub kind: EventKind,
    /// Higher runs first; ties in registration order.
    pub priority: i16,
    pub scope: Scope,
    /// Removed before the first notification, or after a query callback finishes unless interrupted
    /// or cancelled.
    pub once: bool,
    /// Runs script notifications as detached tasks. Rust callbacks run synchronously and queries
    /// wait for each answer.
    pub is_async: bool,
    pub callback: Callback,
    pub owner: UnitId,
}

bitflags::bitflags! {
    /// Lua's `texts` filter uses `BufferKind`, independent of property kind.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub struct BufferKinds: u8 {
        const FILE = 1;
        const SCRATCH = 1 << 1;
        const SPECIAL = 1 << 2;
        const PROMPT = 1 << 3;
        const LOG = 1 << 4;
        const TERMINAL = 1 << 5;
    }
}

const KIND_NAMES: [(&str, BufferKinds); 6] = [
    ("file", BufferKinds::FILE),
    ("scratch", BufferKinds::SCRATCH),
    ("special", BufferKinds::SPECIAL),
    ("prompt", BufferKinds::PROMPT),
    ("log", BufferKinds::LOG),
    ("terminal", BufferKinds::TERMINAL),
];

impl BufferKinds {
    /// Log and terminal output would flood global subscribers.
    pub const DEFAULT: BufferKinds = BufferKinds::all()
        .difference(BufferKinds::LOG)
        .difference(BufferKinds::TERMINAL);

    pub fn of(kind: BufferKind) -> BufferKinds {
        match kind {
            BufferKind::File => BufferKinds::FILE,
            BufferKind::Scratch => BufferKinds::SCRATCH,
            BufferKind::Special => BufferKinds::SPECIAL,
            BufferKind::Prompt(_) => BufferKinds::PROMPT,
            BufferKind::Log => BufferKinds::LOG,
            BufferKind::Terminal(_) => BufferKinds::TERMINAL,
        }
    }

    pub fn named(name: &str) -> Option<BufferKinds> {
        KIND_NAMES
            .iter()
            .find(|(known, _)| *known == name)
            .map(|&(_, kind)| kind)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubOptions {
    /// Only filters global subscriptions with a buffer. Renames default to all kinds.
    pub kinds: Option<BufferKinds>,
    /// Keep the name so the mode or option can be defined later.
    pub about: Option<Arc<str>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SubStats {
    /// Synchronous calls.
    pub calls: u64,
    pub total: Duration,
    pub max: Duration,
    /// Failures in a row.
    pub failures: u8,
    pub disabled: bool,
}

/// Queued calls must skip subscribers disabled since queuing.
#[derive(Debug, Default)]
struct Health {
    label: Arc<str>,
    timing: HandlerTime,
    calls: Cell<u64>,
    total: Cell<Duration>,
    max: Cell<Duration>,
    failures: Cell<u8>,
    disabled: Cell<bool>,
    removed: Cell<bool>,
    /// Shared by all async calls, including a once-handler after it leaves the list.
    runs: Option<CancelToken>,
}

impl Health {
    fn skipped(&self) -> bool {
        self.disabled.get() || self.removed.get()
    }

    fn record(&self, elapsed: Elapsed, oracle: &StallOracle) {
        self.calls.set(self.calls.get() + 1);
        self.total.set(self.total.get() + elapsed.wall);
        self.max.set(self.max.get().max(elapsed.wall));
        oracle.record_handler(&self.timing, elapsed, SLOW_CALL);
    }

    /// Returns whether this failure disabled the subscriber.
    fn settle(&self, failed: bool) -> bool {
        if !failed {
            self.failures.set(0);
            return false;
        }
        let failures = self.failures.get().saturating_add(1);
        self.failures.set(failures);
        let disables = failures >= FAILURES_TO_DISABLE;
        self.disabled.set(disables);
        disables
    }

    fn stats(&self) -> SubStats {
        SubStats {
            calls: self.calls.get(),
            total: self.total.get(),
            max: self.max.get(),
            failures: self.failures.get(),
            disabled: self.disabled.get(),
        }
    }
}

struct Watched {
    inner: Rc<dyn ScriptFn>,
    health: Rc<Health>,
}

impl ScriptFn for Watched {
    fn call(&self, core: &AsyncCx, args: Vec<Value>) -> Result<Value, ScriptError> {
        if self.health.skipped() {
            return Ok(Value::Nil);
        }
        let watch = Stopwatch::start();
        let result = self.inner.call(core, args);
        self.health.record(watch.elapsed(), core.stalls());
        result
    }

    fn start(&self, core: &AsyncCx, args: Vec<Value>, cancel: CancelToken) -> ScriptTask {
        if self.health.skipped() {
            return Box::pin(std::future::ready(Ok(Value::Nil)));
        }
        // The task runtime measures time spent polling and excludes the wait between polls.
        self.inner.start(core, args, cancel)
    }

    fn origin(&self) -> SourceLoc {
        self.inner.origin()
    }
}

fn watched(callback: &Callback, health: &Rc<Health>) -> Callback {
    let health = Rc::clone(health);
    match callback {
        Callback::Rust(f) => {
            let f = Rc::clone(f);
            Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, args: &[Value]| {
                if health.skipped() {
                    return Ok(Value::Nil);
                }
                let watch = Stopwatch::start();
                let result = f(cx, args);
                health.record(watch.elapsed(), &cx.runtime().oracle);
                result
            }))
        }
        Callback::Script(inner) => Callback::Script(Rc::new(Watched {
            inner: Rc::clone(inner),
            health,
        })),
    }
}

/// A lazy trigger can subscribe to all modes or options. Its replay needs the one that changed.
type Trigger = Rc<dyn Fn(EventKind) -> Rc<dyn ScriptFn>>;

#[derive(Clone)]
struct Entry {
    sub: Subscription,
    opts: SubOptions,
    health: Rc<Health>,
    trigger: Option<Trigger>,
}

impl Entry {
    fn new(
        ed: &Editor,
        mut sub: Subscription,
        registration: Option<SubOptions>,
        trigger: Option<Trigger>,
    ) -> Self {
        let registered = registration.is_some();
        let opts = registration.unwrap_or_default();
        let event = if opts.about.is_some() {
            EventName {
                kind: sub.kind.clone(),
                about: opts.about.clone(),
            }
            .to_string()
        } else {
            sub.kind.name(&ed.reg)
        };
        // Keep timing details out of errors and vetoes.
        let reported = if registered { event.as_str() } else { "event" };
        let origin = match &sub.callback {
            Callback::Script(script) => format!("at {}", script.origin()),
            Callback::Rust(_) => String::from("(Rust)"),
        };
        let label = Arc::from(format!("{reported} handler {origin}"));
        let source = match (&sub.callback, ed.units.get(sub.owner)) {
            (Callback::Rust(_), Some(unit)) => format!("(Rust, {})", unit.name),
            _ => origin,
        };
        // One unit or script line can register several handlers for the same event.
        let name = format!("{event} handler {source} #{}", sub.id.to_wire());
        let health = Rc::new(Health {
            label,
            timing: HandlerTime::new(Arc::from(name)),
            runs: sub.is_async.then(CancelToken::detached),
            ..Health::default()
        });
        sub.callback = watched(&sub.callback, &health);
        Self {
            sub,
            opts,
            health,
            trigger,
        }
    }
}

/// The ned-api mirror runs inside `update` and must never call scripts.
pub trait EventMirror {
    fn event(&self, name: &str, buffer: Option<BufferId>, args: &[Value]);
}

/// Rust and Lua share one id allocator to prevent collisions.
#[derive(Clone, Default)]
pub struct Subscriptions {
    list: Vec<Entry>,
    ids: SlotMap<SubId, ()>,
    /// Skip the sweep for killed buffers when none have subscriptions.
    buffer_scoped: usize,
    mirror: Option<Rc<dyn EventMirror>>,
}

impl fmt::Debug for Subscriptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Subscriptions")
            .field("len", &self.list.len())
            .field("mirror", &self.mirror.is_some())
            .finish()
    }
}

impl Editor {
    /// Use [`Registrar::on`] for a handler that should go away on rollback.
    pub fn subscribe(&mut self, s: Subscription) -> SubId {
        self.add_subscription(s, None, None).0
    }

    fn add_subscription(
        &mut self,
        mut s: Subscription,
        registration: Option<SubOptions>,
        trigger: Option<Trigger>,
    ) -> (SubId, Option<CancelToken>) {
        let id = self.reg.subscriptions.ids.insert(());
        s.id = id;
        let entry = Entry::new(self, s, registration, trigger);
        let runs = entry.health.runs.clone();
        let subs = &mut self.reg.subscriptions;
        if matches!(entry.sub.scope, Scope::Buffer(_)) {
            subs.buffer_scoped += 1;
        }
        let at = subs
            .list
            .partition_point(|e| e.sub.priority >= entry.sub.priority);
        subs.list.insert(at, entry);
        (id, runs)
    }
}

impl Subscriptions {
    pub fn remove(&mut self, id: SubId) -> bool {
        let before = self.list.len();
        self.retain(|e| {
            if e.sub.id == id {
                e.health.removed.set(true);
                return false;
            }
            true
        });
        self.list.len() < before
    }

    /// Stop listening when the package loads, keeping events already queued for replay.
    pub fn spend_triggers(&mut self, owner: UnitId) {
        self.retain(|e| e.sub.owner != owner || e.trigger.is_none());
    }

    fn retain(&mut self, mut keep: impl FnMut(&Entry) -> bool) {
        let mut dropped_scoped = 0;
        let ids = &mut self.ids;
        self.list.retain(|e| {
            let kept = keep(e);
            if !kept {
                ids.remove(e.sub.id);
                dropped_scoped += usize::from(matches!(e.sub.scope, Scope::Buffer(_)));
            }
            kept
        });
        self.buffer_scoped -= dropped_scoped;
    }

    pub fn iter(&self) -> impl Iterator<Item = &Subscription> {
        self.list.iter().map(|e| &e.sub)
    }

    pub fn get(&self, id: SubId) -> Option<&Subscription> {
        self.entry(id).map(|e| &e.sub)
    }

    pub fn stats(&self, id: SubId) -> Option<SubStats> {
        self.entry(id).map(|e| e.health.stats())
    }

    pub fn len(&self) -> usize {
        self.list.len()
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    fn entry(&self, id: SubId) -> Option<&Entry> {
        self.list.iter().find(|e| e.sub.id == id)
    }

    /// Reloading a mode can give the same name a new id.
    pub(crate) fn rebind_mode(&mut self, old: ModeId, new: ModeId) {
        for e in &mut self.list {
            if e.sub.scope == Scope::Mode(old) {
                e.sub.scope = Scope::Mode(new);
            }
        }
    }
}

pub(crate) fn subscribe(reg: &mut Registrar<'_>, s: Subscription) -> SubId {
    subscribe_with(reg, s, SubOptions::default())
}

/// Rolling the unit back removes the subscription and cancels its async calls.
pub fn subscribe_with(reg: &mut Registrar<'_>, s: Subscription, opts: SubOptions) -> SubId {
    subscribe_entry(reg, s, opts, None)
}

/// A lazy package hears an event once per trigger unit, even if several scopes match.
/// Bind the concrete kind before deferring the call.
pub fn subscribe_trigger(
    reg: &mut Registrar<'_>,
    kind: EventKind,
    scope: Scope,
    trigger: impl Fn(EventKind) -> Rc<dyn ScriptFn> + 'static,
) {
    let sub = Subscription {
        id: SubId::default(),
        callback: Callback::Script(trigger(kind.clone())),
        kind,
        priority: 0,
        scope,
        once: false,
        is_async: false,
        owner: reg.unit(),
    };
    subscribe_entry(reg, sub, SubOptions::default(), Some(Rc::new(trigger)));
}

fn subscribe_entry(
    reg: &mut Registrar<'_>,
    mut s: Subscription,
    opts: SubOptions,
    trigger: Option<Trigger>,
) -> SubId {
    s.owner = reg.unit();
    let (id, runs) = reg.editor().add_subscription(s, Some(opts), trigger);
    reg.record(move |cx| {
        cx.editor().reg.subscriptions.remove(id);
        if let Some(runs) = runs {
            runs.cancel();
        }
    });
    id
}

pub fn mirror(reg: &mut Registrar<'_>, m: Rc<dyn EventMirror>) {
    let installed = Rc::clone(&m);
    let previous = reg.editor().reg.subscriptions.mirror.replace(m);
    reg.record(move |cx| {
        let slot = &mut cx.editor().reg.subscriptions.mirror;
        if slot
            .as_ref()
            .is_some_and(|current| Rc::ptr_eq(current, &installed))
        {
            *slot = previous;
        }
    });
}

#[derive(Clone, Debug)]
pub(crate) struct QueuedEvent {
    pub(crate) kind: EventKind,
    pub(crate) buffer: Option<BufferId>,
    pub(crate) args: Vec<Value>,
    /// Mark masked prompt edits when queued. Typeahead can kill the prompt before delivery.
    pub(crate) secret: bool,
}

impl QueuedEvent {
    pub(crate) fn new(kind: EventKind, buffer: Option<BufferId>, args: Vec<Value>) -> QueuedEvent {
        QueuedEvent {
            kind,
            buffer,
            args,
            secret: false,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct EventQueue {
    pub(crate) events: Vec<QueuedEvent>,
}

#[derive(Debug, Default)]
struct BusState {
    gone: FxHashMap<BufferId, (Site, Arc<str>)>,
    /// Count across batches until an empty round ends the cascade.
    rounds: u32,
}

/// Capture the buffer's kind and modes before removal so scopes still match at delivery.
pub fn buffer_killed(ed: &mut Editor, buffer: BufferId) {
    let Some(b) = ed.buffers.get(buffer) else {
        return;
    };
    let site = Site::for_buffer(ed, b);
    let name = b.name().clone();
    ed.ext
        .get_or_default::<BusState>()
        .gone
        .insert(buffer, (site, name));
    ed.queue_event(EventKind::BufferKilled, Some(buffer), Vec::new());
}

/// Available through the last deferred synchronous callback of the kill event's round.
pub fn killed_name(ed: &Editor, buffer: BufferId) -> Option<&str> {
    ed.ext
        .get::<BusState>()?
        .gone
        .get(&buffer)
        .map(|(_, name)| name.as_ref())
}

struct Target {
    id: SubId,
    owner: UnitId,
    callback: Callback,
    once: bool,
    health: Rc<Health>,
}

pub(crate) fn deliver(cx: &mut Cx<'_>, events: Vec<QueuedEvent>) {
    let ed = cx.editor();
    let killed: SmallVec<[BufferId; 2]> = events
        .iter()
        .filter(|e| e.kind == EventKind::BufferKilled)
        .filter_map(|e| e.buffer)
        .collect();
    sweep(ed, &killed);
    let mut cascade = cascading(ed, !events.is_empty()).then(Vec::new);
    let mut deferring = false;
    for event in coalesce(events) {
        if event.kind.runner() != Runner::Emit {
            let name = event.kind.name(&cx.editor().reg);
            tracing::warn!(target: "ned_core", "`{name}` is a query: it is asked, not delivered");
            continue;
        }
        // A masked prompt's edits carry its secret as typed: only the editor's own subscribers hear them.
        if !event.secret {
            mirror_event(cx.editor(), &event);
        }
        let mut targets = targets(cx.editor(), &event);
        if event.secret {
            targets.retain(|target| matches!(target.callback, Callback::Rust(_)));
        }
        spend(cx.editor(), &targets);
        if let Some(named) = cascade.as_mut().filter(|n| n.len() < NAMED_IN_WARNING) {
            named.push(cascade_entry(cx.editor(), &event, &targets));
        }
        if targets.is_empty() {
            continue;
        }
        let args = arguments(&event);
        for target in targets {
            deferring |= fire(cx, target, args.clone(), deferring);
        }
    }
    forget_killed(cx.editor(), &killed);
    if !killed.is_empty() {
        let forget = move |cx: &mut Cx<'_>, _: &[Value]| {
            if let Some(state) = cx.editor().ext.get_mut::<BusState>() {
                state.gone.retain(|b, _| !killed.contains(b));
            }
            Ok(Value::Nil)
        };
        if deferring {
            defer(
                cx,
                &Callback::Rust(Rc::new(forget)),
                Vec::new(),
                Box::new(|_, _| {}),
            );
        } else {
            let _ = forget(cx, &[]);
        }
    }
    if !deferring && !cx.editor().has_events() {
        cascading(cx.editor(), false);
    }
    if let Some(named) = cascade {
        tracing::warn!(
            target: "ned_core",
            "events still cascade after {EVENT_ROUNDS} rounds: {}",
            named.join("; ")
        );
    }
}

/// `command.pre` must run before its command. Deferred callbacks run when `update` ends.
pub(crate) fn deliver_now(cx: &mut Cx<'_>, kind: EventKind, buffer: Option<BufferId>, args: Vec<Value>) {
    let event = QueuedEvent::new(kind, buffer, args);
    mirror_event(cx.editor(), &event);
    let targets = targets(cx.editor(), &event);
    fire_all(cx, &event, targets);
}

/// Replay for the newly loaded package skips the mirror to avoid reporting the event twice.
pub fn deliver_owned(
    cx: &mut Cx<'_>,
    owner: UnitId,
    kind: EventKind,
    buffer: Option<BufferId>,
    args: Vec<Value>,
) {
    let event = QueuedEvent::new(kind, buffer, args);
    let mut targets = targets(cx.editor(), &event);
    targets.retain(|t| t.owner == owner);
    fire_all(cx, &event, targets);
}

pub fn mode_change_pending(ed: &Editor, buffer: BufferId) -> bool {
    ed.queued_events()
        .iter()
        .any(|e| e.buffer == Some(buffer) && e.kind == EventKind::BufferModeChanged)
}

fn fire_all(cx: &mut Cx<'_>, event: &QueuedEvent, targets: SmallVec<[Target; 4]>) {
    if targets.is_empty() {
        return;
    }
    spend(cx.editor(), &targets);
    let args = arguments(event);
    let mut deferring = false;
    for target in targets {
        deferring |= fire(cx, target, args.clone(), deferring);
    }
}

/// Warn only on the first round past `EVENT_ROUNDS`.
fn cascading(ed: &mut Editor, any: bool) -> bool {
    let state = ed.ext.get_or_default::<BusState>();
    if !any {
        state.rounds = 0;
        return false;
    }
    state.rounds += 1;
    state.rounds == EVENT_ROUNDS + 1
}

fn cascade_entry(ed: &Editor, event: &QueuedEvent, targets: &[Target]) -> String {
    let name = event.kind.name(&ed.reg);
    if targets.is_empty() {
        return format!("`{name}` (no subscriber)");
    }
    let labels: Vec<&str> = targets
        .iter()
        .take(NAMED_IN_WARNING)
        .map(|t| &*t.health.label)
        .collect();
    format!("`{name}` to {}", labels.join(", "))
}

/// Keep killed buffers' subscriptions until their kill event has been delivered.
fn sweep(ed: &mut Editor, killed: &[BufferId]) {
    let Editor { buffers, reg, .. } = ed;
    if reg.subscriptions.buffer_scoped == 0 {
        return;
    }
    reg.subscriptions.retain(|e| match e.sub.scope {
        Scope::Buffer(b) => buffers.get(b).is_some() || killed.contains(&b),
        _ => true,
    });
}

fn forget_killed(ed: &mut Editor, killed: &[BufferId]) {
    if killed.is_empty() {
        return;
    }
    let Editor { buffers, reg, .. } = ed;
    reg.subscriptions.retain(|e| match e.sub.scope {
        Scope::Buffer(b) => !killed.contains(&b) || buffers.get(b).is_some(),
        _ => true,
    });
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum MergeKey {
    Changes(Option<BufferId>),
    View(EventKind, ViewId),
    ViewOfBuffer(EventKind, Option<BufferId>),
}

impl MergeKey {
    fn of(event: &QueuedEvent) -> Option<MergeKey> {
        if event.kind == EventKind::BufferChanged {
            return Some(MergeKey::Changes(event.buffer));
        }
        if !event.kind.coalesces() {
            return None;
        }
        Some(match event.args.first() {
            Some(Value::Handle(Handle::View(view))) => MergeKey::View(event.kind.clone(), *view),
            _ => MergeKey::ViewOfBuffer(event.kind.clone(), event.buffer),
        })
    }
}

/// Keep each event's first position. Buffer changes retain every change set in order.
/// Other coalesced events take the latest arguments.
fn coalesce(events: Vec<QueuedEvent>) -> Vec<QueuedEvent> {
    if events.len() < 2 {
        return events;
    }
    let mut out: Vec<QueuedEvent> = Vec::with_capacity(events.len());
    let mut merged: FxHashMap<MergeKey, usize> = FxHashMap::default();
    for event in events {
        let Some(key) = MergeKey::of(&event) else {
            out.push(event);
            continue;
        };
        match merged.entry(key) {
            Slot::Occupied(at) => {
                let earlier = &mut out[*at.get()];
                if event.kind == EventKind::BufferChanged {
                    earlier.secret |= event.secret;
                    earlier.args.extend(event.args);
                } else {
                    *earlier = event;
                }
            }
            Slot::Vacant(slot) => {
                slot.insert(out.len());
                out.push(event);
            }
        }
    }
    out
}

fn mirror_event(ed: &Editor, event: &QueuedEvent) {
    if let (Some(mirror), Some(name)) = (&ed.reg.subscriptions.mirror, event.kind.mirrored()) {
        mirror.event(name, event.buffer, &event.args);
    }
}

/// Events nobody hears can wait until the next turn to avoid an extra turn per key.
pub(crate) fn awaited(ed: &Editor) -> bool {
    let mirrored = ed.reg.subscriptions.mirror.is_some();
    ed.has_pending_renames()
        || ed
            .queued_events()
            .iter()
            .any(|e| (mirrored && e.kind.mirrored().is_some()) || !targets(ed, e).is_empty())
}

fn arguments(event: &QueuedEvent) -> Vec<Value> {
    let buffer = event
        .buffer
        .map_or(Value::Nil, |b| Value::Handle(Handle::Buffer(b)));
    std::iter::once(buffer)
        .chain(event.args.iter().cloned())
        .collect()
}

#[derive(Clone, Debug, Default)]
struct Site {
    kind: Option<BufferKinds>,
    modes: SmallVec<[ModeId; 8]>,
    save_source: Option<BufferId>,
}

impl Site {
    fn for_buffer(ed: &Editor, b: &crate::Buffer) -> Site {
        Site {
            kind: Some(BufferKinds::of(b.kind)),
            modes: buffer_modes(ed, b.id),
            save_source: b.ext.get::<crate::files::context::SaveSource>().map(|s| s.0),
        }
    }

    fn of(ed: &Editor, event: &QueuedEvent) -> Site {
        let buffer = event.buffer.and_then(|b| match ed.buffers.get(b) {
            Some(live) => Some(Site::for_buffer(ed, live)),
            None => ed
                .ext
                .get::<BusState>()?
                .gone
                .get(&b)
                .map(|(site, _)| site.clone()),
        });
        let mut site = buffer.unwrap_or_default();
        if let Some(about) = subjects(ed, event) {
            site.modes = about;
        }
        site
    }

    fn in_mode(&self, modes: &Defs<ModeId, ModeDef>, m: ModeId) -> bool {
        self.modes.iter().any(|&own| mode::def::derived_p(modes, own, m))
    }
}

fn buffer_modes(ed: &Editor, buffer: BufferId) -> SmallVec<[ModeId; 8]> {
    let major = ed.buffers.get(buffer).map(|b| b.major);
    major
        .into_iter()
        .chain(mode::activate::active_minors(ed, buffer))
        .collect()
}

/// Match the modes named by the event even if the buffer has changed modes.
fn subjects(ed: &Editor, event: &QueuedEvent) -> Option<SmallVec<[ModeId; 8]>> {
    let named = |i: usize| match event.args.get(i) {
        Some(Value::Str(name)) => ed.reg.modes.id(name),
        _ => None,
    };
    match event.kind {
        EventKind::ModeEnabled(Some(m)) | EventKind::ModeDisabled(Some(m)) => {
            Some(SmallVec::from_slice(&[m]))
        }
        EventKind::ModeLeaving => Some(named(0).into_iter().collect()),
        EventKind::BufferModeChanged => Some([named(0), named(1)].into_iter().flatten().collect()),
        _ => None,
    }
}

/// Check the same scopes and filters as delivery without spending one-shot subscriptions.
pub fn has_subscribers(ed: &Editor, kind: EventKind, buffer: Option<BufferId>) -> bool {
    !targets(ed, &QueuedEvent::new(kind, buffer, Vec::new())).is_empty()
}

fn targets(ed: &Editor, event: &QueuedEvent) -> SmallVec<[Target; 4]> {
    let subs = &ed.reg.subscriptions;
    if !subs.list.iter().any(|e| event.kind.reaches(&e.sub.kind)) {
        return SmallVec::new();
    }
    let site = Site::of(ed, event);
    // Run the document's pre-save hooks on the copy. Its edits and
    // disposal must not fire document change or kill hooks.
    if site.save_source.is_some() && event.kind != EventKind::BufferPreSave {
        return SmallVec::new();
    }
    let modes = &ed.reg.modes;
    let about = event.kind.about(&ed.reg);
    // A rename is a registry change even for buffers whose output global handlers skip.
    let default_kinds = if event.kind == EventKind::BufferRenamed {
        BufferKinds::all()
    } else {
        BufferKinds::DEFAULT
    };
    let reaches = |e: &Entry| {
        !e.health.disabled.get()
            && event.kind.reaches(&e.sub.kind)
            && e.opts.about.as_deref().is_none_or(|want| about == Some(want))
            && match &e.sub.scope {
                Scope::Global => site
                    .kind
                    .is_none_or(|kind| e.opts.kinds.unwrap_or(default_kinds).intersects(kind)),
                Scope::Buffer(b) => event.buffer == Some(*b) || site.save_source == Some(*b),
                Scope::Mode(m) => site.in_mode(modes, *m),
                Scope::ModeNamed(name) => modes.id(name).is_some_and(|m| site.in_mode(modes, m)),
            }
    };
    let mut triggered = SmallVec::<[UnitId; 1]>::new();
    subs.list
        .iter()
        .filter(|e| reaches(e))
        .filter_map(|e| {
            let mut callback = e.sub.callback.clone();
            if let Some(trigger) = &e.trigger {
                if triggered.contains(&e.sub.owner) {
                    return None;
                }
                triggered.push(e.sub.owner);
                if e.sub.kind != event.kind {
                    callback = watched(&Callback::Script(trigger(event.kind.clone())), &e.health);
                }
            }
            Some(Target {
                id: e.sub.id,
                owner: e.sub.owner,
                callback,
                once: e.sub.once,
                health: Rc::clone(&e.health),
            })
        })
        .collect()
}

fn spend(ed: &mut Editor, targets: &[Target]) {
    for target in targets.iter().filter(|t| t.once) {
        // The call we just queued must still run.
        ed.reg.subscriptions.retain(|e| e.sub.id != target.id);
    }
}

fn fire(cx: &mut Cx<'_>, target: Target, args: Vec<Value>, deferring: bool) -> bool {
    let Target { callback, health, .. } = target;
    let then: Then = {
        let health = Rc::clone(&health);
        Box::new(move |cx, result| settle(cx, &health, result))
    };
    match (&callback, &health.runs) {
        (Callback::Script(script), Some(runs)) => {
            let script = Rc::clone(script);
            let core = cx.core();
            let cancel = runs.child();
            cx.core().spawn_cooperative(
                TaskScope::Detached,
                &health.timing.name,
                cancel.clone(),
                async move {
                    let result = script.start(&core, args, cancel).await;
                    core.update_unborrowed(|cx| then(cx, result));
                },
            );
            false
        }
        (Callback::Rust(_), _) if !deferring => {
            cx.fire(&callback, args, Some(then));
            false
        }
        (callback, _) => {
            defer(cx, callback, args, then);
            true
        }
    }
}

/// Interrupts and cancellations leave the failure count unchanged.
fn settle(cx: &mut Cx<'_>, health: &Health, result: Result<Value, ScriptError>) {
    if health.disabled.get() {
        return;
    }
    let label = &health.label;
    let ed = cx.editor();
    match result {
        Ok(_) => {
            health.settle(false);
        }
        Err(ScriptError::Cancelled) => {}
        Err(ScriptError::Interrupted(_)) => ed.report_error(label, &CmdError::Quit),
        Err(err) => {
            let disabled = health.settle(true);
            ed.report_error(label, &CmdError::from(err));
            if disabled {
                ed.message(format!(
                    "{label} disabled after {FAILURES_TO_DISABLE} failures in a row"
                ));
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Veto {
    #[error("refused by the {0}")]
    By(Arc<str>),
    #[error("quit")]
    Quit,
}

impl Kinded for Veto {
    fn kind(&self) -> ErrorKind {
        match self {
            Veto::By(_) => ErrorKind::UserRejected,
            Veto::Quit => ErrorKind::Quit,
        }
    }
}

/// A veto is silent because the subscriber already explained it.
impl From<Veto> for CmdError {
    fn from(veto: Veto) -> Self {
        match veto {
            Veto::By(_) => CmdError::Cancelled,
            Veto::Quit => CmdError::Quit,
        }
    }
}

/// A `false` or `nil` vetoes the query. Script subscribers run in the calling task so they
/// can prompt. Ignore ordinary failures so a broken hook cannot prevent exit.
pub async fn query(
    core: &AsyncCx,
    kind: EventKind,
    buffer: Option<BufferId>,
    args: Vec<Value>,
) -> Result<(), Veto> {
    let refused = ask(core, QueuedEvent::new(kind, buffer, args), |answer| {
        !truthy(answer)
    })
    .await?;
    match refused {
        Some((_, label)) => Err(Veto::By(label)),
        None => Ok(()),
    }
}

/// Stop at the first truthy answer.
pub async fn ask_any(
    core: &AsyncCx,
    kind: EventKind,
    buffer: Option<BufferId>,
    args: Vec<Value>,
) -> Result<Option<Value>, Veto> {
    let found = ask(core, QueuedEvent::new(kind, buffer, args), truthy).await?;
    Ok(found.map(|(answer, _)| answer))
}

/// Wait for every subscriber before proceeding, e.g. before taking a save snapshot.
pub async fn run_all(
    core: &AsyncCx,
    kind: EventKind,
    buffer: Option<BufferId>,
    args: Vec<Value>,
) -> Result<(), Veto> {
    ask(core, QueuedEvent::new(kind, buffer, args), |_| false)
        .await
        .map(drop)
}

async fn ask(
    core: &AsyncCx,
    event: QueuedEvent,
    stops: fn(&Value) -> bool,
) -> Result<Option<(Value, Arc<str>)>, Veto> {
    let targets = match core.read(|r| targets(r.editor(), &event)) {
        Ok(targets) => targets,
        Err(reentrant) => {
            tracing::error!(target: "ned_core", "an event query inside `update`: {reentrant}");
            return Ok(None);
        }
    };
    let args = arguments(&event);
    let cancel = core
        .invocation()
        .map_or_else(CancelToken::detached, |inv| inv.cancel);
    for target in targets {
        let result = answer(core, &target.callback, args.clone(), &cancel).await;
        if matches!(result, Err(ScriptError::Interrupted(_) | ScriptError::Cancelled)) {
            return Err(Veto::Quit);
        }
        let answered = result.as_ref().ok().cloned();
        core.update_unborrowed(|cx| {
            settle(cx, &target.health, result);
            if target.once {
                cx.editor().reg.subscriptions.remove(target.id);
            }
        });
        if let Some(value) = answered.filter(stops) {
            return Ok(Some((value, Arc::clone(&target.health.label))));
        }
    }
    Ok(None)
}

/// An interrupt can surface as `ScriptError::Interrupted` or `ScriptError::Cancelled`.
pub async fn ask_callback(
    core: &AsyncCx,
    callback: &Callback,
    args: Vec<Value>,
) -> Result<Value, ScriptError> {
    let cancel = core
        .invocation()
        .map_or_else(CancelToken::detached, |inv| inv.cancel);
    answer(core, callback, args, &cancel).await
}

async fn answer(
    core: &AsyncCx,
    callback: &Callback,
    args: Vec<Value>,
    cancel: &CancelToken,
) -> Result<Value, ScriptError> {
    match callback {
        Callback::Script(script) => script.start(core, args, cancel.clone()).await,
        rust @ Callback::Rust(_) => {
            let slot = Rc::new(RefCell::new(None));
            let filled = Rc::clone(&slot);
            core.update_unborrowed(|cx| {
                cx.fire(
                    rust,
                    args,
                    Some(Box::new(move |_, result| *filled.borrow_mut() = Some(result))),
                );
            });
            slot.take().unwrap_or(Ok(Value::Nil))
        }
    }
}

pub fn truthy(v: &Value) -> bool {
    !matches!(v, Value::Nil | Value::Bool(false))
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rust() -> Callback {
        Callback::Rust(Rc::new(|_: &mut Cx<'_>, _: &[Value]| Ok(Value::Nil)))
    }

    fn sub(kind: EventKind, priority: i16) -> Subscription {
        Subscription {
            id: SubId::default(),
            kind,
            priority,
            scope: Scope::Global,
            once: false,
            is_async: false,
            callback: rust(),
            owner: UnitId::default(),
        }
    }

    fn event(kind: EventKind, buffer: BufferId, args: Vec<Value>) -> QueuedEvent {
        QueuedEvent::new(kind, Some(buffer), args)
    }

    #[test]
    fn a_round_coalesces_changes_per_buffer_and_keeps_the_latest_view_event() {
        let b = BufferId::default();
        let ev = |kind: EventKind, arg: i64| event(kind, b, vec![Value::Int(arg)]);
        let out = coalesce(vec![
            ev(EventKind::BufferChanged, 1),
            ev(EventKind::ViewSelectionChanged, 2),
            ev(EventKind::BufferChanged, 3),
            ev(EventKind::ViewSelectionChanged, 4),
            ev(EventKind::CommandPost, 5),
            ev(EventKind::CommandPost, 6),
        ]);
        let shapes: Vec<(EventKind, Vec<Value>)> = out.into_iter().map(|e| (e.kind, e.args)).collect();
        assert_eq!(
            shapes,
            [
                (EventKind::BufferChanged, vec![Value::Int(1), Value::Int(3)]),
                (EventKind::ViewSelectionChanged, vec![Value::Int(4)]),
                (EventKind::CommandPost, vec![Value::Int(5)]),
                (EventKind::CommandPost, vec![Value::Int(6)]),
            ]
        );
    }

    #[test]
    fn view_events_coalesce_per_view() {
        let mut views: SlotMap<ViewId, ()> = SlotMap::with_key();
        let (left, right) = (views.insert(()), views.insert(()));
        let b = BufferId::default();
        let range = |view: ViewId, first: i64| {
            event(
                EventKind::ViewVisibleRange,
                b,
                vec![Value::Handle(Handle::View(view)), Value::Int(first)],
            )
        };
        let mut ids = SlotMap::<BufferId, ()>::with_key();
        let new = ids.insert(());
        let mut changed = range(left, 2);
        changed.buffer = Some(new);
        assert_eq!(coalesce(vec![range(left, 1), changed])[0].buffer, Some(new));
        let out = coalesce(vec![
            range(left, 1),
            range(right, 10),
            range(left, 2),
            range(right, 20),
        ]);
        let firsts: Vec<&Value> = out.iter().map(|e| &e.args[1]).collect();
        assert_eq!(
            firsts,
            [&Value::Int(2), &Value::Int(20)],
            "two windows on one buffer keep one event each"
        );
    }

    #[test]
    fn a_deferred_exit_handler_sees_the_last_buffer_name() {
        struct Script;
        impl ScriptFn for Script {
            fn call(&self, _: &AsyncCx, _: Vec<Value>) -> Result<Value, ScriptError> {
                Ok(Value::Nil)
            }
            fn start(&self, _: &AsyncCx, _: Vec<Value>, _: CancelToken) -> ScriptTask {
                Box::pin(async { Ok(Value::Nil) })
            }
            fn origin(&self) -> SourceLoc {
                SourceLoc {
                    file: Arc::from("kill.lua"),
                    line: 1,
                }
            }
        }
        let t = crate::server::tests::TestCore::new();
        let seen = Rc::new(std::cell::Cell::new(false));
        let b = t.update(|cx| {
            let ed = cx.editor();
            let b = ed.test_invocation(ned_base::CommandId(0)).buffer;
            ed.take_events();
            ed.buffers.rename(b, "renamed");
            let mut before = sub(EventKind::BufferKilled, 10);
            before.callback = Callback::Script(Rc::new(Script));
            ed.subscribe(before);
            let mut after = sub(EventKind::BufferKilled, 0);
            let seen = seen.clone();
            after.callback = Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
                seen.set(killed_name(cx.editor(), b) == Some("renamed"));
                Ok(Value::Nil)
            }));
            ed.subscribe(after);
            buffer_killed(ed, b);
            let events = ed.take_events();
            deliver(cx, events);
            b
        });
        crate::runtime::defer::drain(&t.core);
        assert!(seen.get());
        assert!(t.read(|ed| killed_name(ed, b).is_none()));
    }
}
