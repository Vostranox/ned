// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Typed-ahead keys wait for every holder to release the input lane. A command can reclaim
//! it while `prompt.submit` still holds it. Holds taken during replay never expire.
//! Redisplay holds leave the input lane open.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use ned_base::{BufferId, CancelToken, Clock, InvocationId, PromptId, RealClock};
use ned_display::{InputEvent, InputOrigin, InterruptKeys, Key, KeyOrText, KeySeq, UiMsg};
use smallvec::SmallVec;

use super::LoopWake;
use crate::keymap::printable::printable_text;
use crate::option::OptValue;
use crate::registry::{RegisterError, Registrar};
use crate::value::Value;
use crate::{CmdError, Cx};

crate::declare_options! {
    /// Single keys that interrupt busy work, a pending prefix or a keyboard macro. Put the key to show
    /// in messages first. Keep at least one key. A busy editor cannot read a sequence.
    ///
    /// A pending prefix that binds the key runs that binding instead. When ned is idle the key runs
    /// its own binding, so bind a new key to `keyboard.quit_dwim` and `prompt.abort` as well. When ned
    /// is still busy two seconds after an interrupt, the rescue overlay offers `w` to copy modified
    /// buffers under `rescue/` in the state directory, `k` to keep waiting and `q` to quit without
    /// saving. It reads these letters itself, because a busy ned cannot run the keymap.
    pub INTERRUPT_KEYS: Vec<Key> = "keys.interrupt_keys",
        default InterruptKeys::default().to_vec(), scopes GLOBAL, flags PERSIST,
        apply set_interrupt_keys;
}

fn set_interrupt_keys(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let keys = args
        .first()
        .and_then(Vec::<Key>::from_value)
        .ok_or_else(|| CmdError::user("Use single keys. A busy editor cannot read a key sequence."))?;
    let keys = InterruptKeys::new(keys).map_err(CmdError::user)?;
    cx.gate().interrupt_keys.store(Arc::new(keys));
    Ok(Value::Nil)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameHolder {
    Prompt(PromptId),
    Buffer(BufferId),
    Highlight(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use = "the hold ends when released, or at its time"]
pub struct HighlightHold(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GateState {
    Held,
    /// It releases its hold while it awaits `n` prompts or key reads.
    Prompting(u8),
    /// Later prompts from this invocation cannot reclaim the lane.
    Background,
}

#[derive(Clone, Debug)]
struct Entry {
    inv: InvocationId,
    state: GateState,
    name: Arc<str>,
    since: Instant,
    origin: InputOrigin,
    /// A worker supplies its own progress message. Its `InterruptOffer` controls cancellation.
    worker: bool,
    /// Whether it keeps the lane past `gate_ms` until it opens a prompt.
    until_prompt: bool,
    menu: Weak<PendingMenuInput>,
}

impl Entry {
    fn expires(&self) -> bool {
        self.state == GateState::Held
            && self.origin == InputOrigin::Interactive
            && !self.until_prompt
            && self.menu.strong_count() == 0
    }
}

#[derive(Debug)]
pub struct PendingMenuInput {
    keys: RefCell<Vec<InputEvent>>,
    route: Option<ned_display::RouteEpoch>,
    front: Rc<super::feed::FrontQueue>,
    replaying: bool,
    quit: KeySeq,
    cancel: ned_base::CancelToken,
}

impl PendingMenuInput {
    pub fn quit_binding(cx: &mut Cx<'_>) -> KeySeq {
        crate::keymap::describe::KeyNames::here(cx.editor())
            .bound_sequence("keyboard.quit_dwim")
            .unwrap_or_else(|| KeySeq::Keys(smallvec::smallvec![cx.gate().interrupt_key()]))
    }

    pub fn begin(cx: &mut crate::Cx<'_>, inv: &crate::Invocation) -> Rc<Self> {
        Self::reserve(cx, inv.id, inv.cancel.clone())
    }

    /// Keep input separate from any intervening prompt until its destination is ready.
    pub fn reserve(cx: &mut Cx<'_>, id: InvocationId, cancel: CancelToken) -> Rc<Self> {
        let quit = Self::quit_binding(cx);
        let route = (cx.gate().state(id) == Some(GateState::Held)).then(|| {
            cx.editor().routing_changed(crate::editor::RouteChange::Lookup);
            cx.editor().route().clone()
        });
        let input = Rc::new(Self {
            keys: RefCell::default(),
            route,
            front: Rc::clone(&cx.runtime().front),
            replaying: crate::command::kbd_macro::replay_pending(cx.editor()),
            quit,
            cancel,
        });
        if let Some(entry) = cx
            .gate()
            .entries
            .borrow_mut()
            .iter_mut()
            .find(|e| e.inv == id && e.state == GateState::Held)
        {
            entry.menu = Rc::downgrade(&input);
        }
        input
    }

    pub fn quit_key(&self) -> &KeySeq {
        &self.quit
    }

    pub(crate) fn push(&self, gate: &InputGate, event: InputEvent) {
        let mut keys = self.keys.borrow_mut();
        if matches!(event, InputEvent::KeyUp { .. }) {
            keys.push(event);
            return;
        }
        // A press queued with the launcher can predate the UI seeing the held gate.
        if matches!(event, InputEvent::Focus { .. })
            || matches!(&event, InputEvent::Key { chord, origin: InputOrigin::Interactive, .. } if gate.interrupts(chord))
        {
            self.cancel.cancel();
        }
        keys.push(event);
        if ends_with_keys(keys.iter(), self.quit.keys()) {
            self.cancel.cancel();
        }
    }

    /// Has the user pressed a key or committed text? Releasing the launcher doesn't count.
    pub fn has_key_input(&self) -> bool {
        self.keys.borrow().iter().any(|event| {
            matches!(
                event,
                InputEvent::Key { bypassed: false, .. } | InputEvent::Text { .. }
            )
        })
    }

    /// If the destination never opens, save typed text without replaying commands
    /// (in particular, an accept key) into whatever now owns the keyboard.
    pub fn typed_text(&self) -> String {
        let mut text = String::new();
        for event in self.keys.borrow().iter() {
            match event {
                InputEvent::Focus { .. } => break,
                InputEvent::Text { text: s, .. }
                | InputEvent::Key {
                    chord: KeyOrText::Text(s),
                    bypassed: false,
                    ..
                } => text.push_str(s),
                InputEvent::Key {
                    chord,
                    bypassed: false,
                    ..
                } => {
                    if let Some(s) = printable_text(chord) {
                        text.push_str(&s);
                    }
                }
                _ => {}
            }
        }
        text
    }

    /// The prompt is still open, but commands meant for a successful lookup no longer apply.
    pub fn resume_text(&self) {
        let mut moved = false;
        self.keys.borrow_mut().retain_mut(|event| {
            moved |= matches!(event, InputEvent::Focus { .. });
            if !moved
                && let InputEvent::Key {
                    chord: chord @ KeyOrText::Chord(_),
                    ..
                } = event
                && let Some(text) = printable_text(chord)
            {
                *chord = KeyOrText::Text(text);
            }
            moved
                || matches!(
                    event,
                    InputEvent::KeyUp { .. }
                        | InputEvent::Text { .. }
                        | InputEvent::Key {
                            chord: KeyOrText::Text(_),
                            ..
                        }
                )
        });
        self.opened();
    }

    /// Install the destination keymap before restoring the queued events.
    pub fn opened(&self) {
        self.front.prepend(self.keys.take().into_iter().map(UiMsg::Input));
    }
}

/// Key releases can fall between the presses of a quit sequence.
pub(crate) fn ends_with_keys<'a>(
    events: impl DoubleEndedIterator<Item = &'a InputEvent>,
    keys: &[Key],
) -> bool {
    let mut presses = events.rev().filter(|ev| !matches!(ev, InputEvent::KeyUp { .. }));
    !keys.is_empty() && keys.iter().rev().all(|key| {
        matches!(presses.next(), Some(InputEvent::Key { chord, origin: InputOrigin::Interactive, .. }) if chord.key() == Some(*key))
    })
}

impl Drop for PendingMenuInput {
    fn drop(&mut self) {
        if let Some(route) = &self.route {
            route.bump();
        }
        // The macro dispatcher must count even discarded keys. Preserve releases for presses
        // a terminal may have received, and leave everything from a focus change onward
        // to the normal dispatcher.
        let mut changed_frame = false;
        self.keys.get_mut().retain(|event| {
            changed_frame |= matches!(event, InputEvent::Focus { .. });
            changed_frame
                || matches!(event, InputEvent::KeyUp { .. })
                || (self.replaying
                    && matches!(
                        event,
                        InputEvent::Key {
                            origin: InputOrigin::Replay,
                            ..
                        }
                    ))
        });
        self.opened();
    }
}

#[derive(Clone, Copy, Debug)]
enum FrameHold {
    /// For at most this long from when the loop first asks ([`InputGate::quiet_until`]).
    For(Duration),
    Until(Instant),
}

impl FrameHold {
    fn until(&mut self, now: Instant) -> Instant {
        let until = match *self {
            Self::For(time) => now + time,
            Self::Until(until) => until,
        };
        *self = Self::Until(until);
        until
    }
}

/// While work offers the interrupt key, typing it at an open gate advances the quit generation.
/// The work's quit-scoped root hears it even after its invocation was backgrounded or ended.
/// Dropping the offer shields a backgrounded root again.
#[derive(Debug)]
pub(crate) struct InterruptOffer {
    root: Option<ned_base::QuitOffer>,
    offers: Rc<Cell<usize>>,
}

impl InterruptOffer {
    pub(crate) fn here(rt: &super::RuntimeCx) -> Self {
        Self::for_work(rt, None)
    }

    pub(crate) fn for_work(rt: &super::RuntimeCx, cancel: Option<&CancelToken>) -> Self {
        let offers = Rc::clone(&rt.gate.interrupt_offers);
        offers.set(offers.get() + 1);
        Self {
            root: rt
                .work_cancel()
                .and_then(|token| token.offer_quit())
                .or_else(|| cancel.and_then(CancelToken::offer_quit)),
            offers,
        }
    }

    pub(crate) fn reaches_work(&self) -> bool {
        self.root.is_some()
    }
}

impl Drop for InterruptOffer {
    fn drop(&mut self) {
        self.offers.set(self.offers.get() - 1);
    }
}

/// Changes that can open the lane must wake the loop outside a turn.
pub struct InputGate {
    entries: RefCell<SmallVec<[Entry; 4]>>,
    /// Keys ahead of the UI's acknowledgement cannot answer this exit question.
    pub(crate) unseen_exit: Cell<Option<PromptId>>,
    interrupt_offers: Rc<Cell<usize>>,
    frames: RefCell<SmallVec<[(FrameHolder, FrameHold); 1]>>,
    highlights: Cell<u64>,
    wake: Rc<LoopWake>,
    clock: Arc<dyn Clock>,
    /// Shared with the UI so a busy core can be interrupted independently of redisplay.
    interrupt_keys: Arc<ArcSwap<InterruptKeys>>,
    gate_ms: Cell<u32>,
    quiet_ms: Cell<u32>,
    closed: Cell<bool>,
}

impl std::fmt::Debug for InputGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InputGate")
            .field("entries", &self.entries.borrow())
            .field("frames", &self.frames.borrow())
            .field("gate_ms", &self.gate_ms.get())
            .field("quiet_ms", &self.quiet_ms.get())
            .finish_non_exhaustive()
    }
}

impl InputGate {
    pub const GATE_MS: u32 = 200;
    pub const QUIET_MS: u32 = 16;

    pub fn new(gate_ms: u32, quiet_ms: u32) -> Self {
        Self::with_clock(Arc::new(RealClock), gate_ms, quiet_ms, Arc::default())
    }

    pub fn with_clock(
        clock: Arc<dyn Clock>,
        gate_ms: u32,
        quiet_ms: u32,
        interrupt_keys: Arc<ArcSwap<InterruptKeys>>,
    ) -> Self {
        Self {
            entries: RefCell::new(SmallVec::new()),
            unseen_exit: Cell::new(None),
            interrupt_offers: Rc::default(),
            frames: RefCell::new(SmallVec::new()),
            highlights: Cell::new(0),
            wake: Rc::new(LoopWake::default()),
            clock,
            interrupt_keys,
            gate_ms: Cell::new(gate_ms),
            quiet_ms: Cell::new(quiet_ms),
            closed: Cell::new(false),
        }
    }

    pub fn interrupt_key(&self) -> Key {
        self.interrupt_keys.load()[0]
    }

    pub(crate) fn interrupts(&self, chord: &KeyOrText) -> bool {
        chord.interrupts(&self.interrupt_keys.load())
    }

    pub fn open(&self) -> bool {
        !self.closed() && !self.held()
    }

    pub(crate) fn held(&self) -> bool {
        self.entries.borrow().iter().any(|e| e.state == GateState::Held)
    }

    /// Once exit is decided, stop both input and service calls.
    pub(crate) fn close(&self) {
        self.closed.set(true);
    }

    pub(crate) fn closed(&self) -> bool {
        self.closed.get()
    }

    pub(crate) fn release_question(&self, id: PromptId) {
        if self.unseen_exit.get() == Some(id) {
            self.unseen_exit.set(None);
        }
    }

    pub(crate) fn pending_menu(&self) -> Option<Rc<PendingMenuInput>> {
        self.entries
            .borrow()
            .iter()
            .rev()
            .filter(|e| e.state == GateState::Held)
            .find_map(|e| e.menu.upgrade())
    }

    /// Hold before the inline poll, which may itself open a prompt.
    /// Holding again never resets the state or deadline.
    pub fn hold(&self, inv: InvocationId, name: Arc<str>, now: Instant, origin: InputOrigin) {
        self.push(inv, name, now, origin, false);
    }

    /// Backgrounding a launcher before its first prompt would send the child's keys to the parent.
    pub fn hold_until_prompt(&self, inv: InvocationId, name: Arc<str>, now: Instant, origin: InputOrigin) {
        self.push(inv, name, now, origin, true);
    }

    /// Keep typed-ahead keys for the prompt even if loading it takes longer than `gate_ms`.
    /// Only a caller that gets `true` should undo this hold with [`Self::asks_nothing`].
    pub fn keep_until_prompt(&self, inv: InvocationId) -> bool {
        self.entries
            .borrow_mut()
            .iter_mut()
            .find(|e| e.inv == inv && e.state == GateState::Held)
            .is_some_and(|entry| !std::mem::replace(&mut entry.until_prompt, true))
    }

    /// Restart `gate_ms` from now if the command won't ask after all.
    pub fn asks_nothing(&self, inv: InvocationId) {
        let now = self.clock.now();
        let mut entries = self.entries.borrow_mut();
        let Some(entry) = entries
            .iter_mut()
            .find(|e| e.inv == inv && e.state == GateState::Held && e.until_prompt)
        else {
            return;
        };
        entry.until_prompt = false;
        entry.since = now;
        drop(entries);
        self.wake.wake();
    }

    fn push(&self, inv: InvocationId, name: Arc<str>, now: Instant, origin: InputOrigin, until_prompt: bool) {
        let mut entries = self.entries.borrow_mut();
        if entries.iter().any(|e| e.inv == inv) {
            return;
        }
        entries.push(Entry {
            inv,
            state: GateState::Held,
            name,
            since: now,
            origin,
            worker: false,
            until_prompt,
            menu: Weak::new(),
        });
    }

    /// An unowned prompt may be the one a launcher was waiting for, so let launchers expire again.
    pub fn unowned_prompt_opened(&self) {
        let mut changed = false;
        for entry in self.entries.borrow_mut().iter_mut().filter(|e| e.until_prompt) {
            entry.until_prompt = false;
            changed = true;
        }
        if changed {
            self.wake.wake();
        }
    }

    pub fn prompt_opened(&self, inv: InvocationId) {
        if let Some(entry) = self.entries.borrow_mut().iter_mut().find(|e| e.inv == inv) {
            entry.until_prompt = false;
        }
        let changed = self.update(inv, |state| match state {
            GateState::Held => Some(GateState::Prompting(1)),
            GateState::Prompting(n) => Some(GateState::Prompting(n.saturating_add(1))),
            GateState::Background => None,
        });
        if changed {
            self.wake.wake();
        }
    }

    /// Reclaim the lane before returning the result of the last prompt or key read.
    pub fn prompt_closed(&self, inv: InvocationId) {
        let now = self.clock.now();
        let mut entries = self.entries.borrow_mut();
        if let Some(entry) = entries.iter_mut().find(|e| e.inv == inv) {
            match entry.state {
                GateState::Prompting(n) if n > 1 => entry.state = GateState::Prompting(n - 1),
                GateState::Prompting(_) => {
                    entry.state = GateState::Held;
                    entry.since = now;
                }
                GateState::Held | GateState::Background => {}
            }
        }
    }

    /// The caller must also detach the invocation's token from quit.
    pub fn background(&self, inv: InvocationId) {
        if self.update(inv, |_| Some(GateState::Background)) {
            self.wake.wake();
        }
    }

    pub fn finish(&self, inv: InvocationId) {
        let mut entries = self.entries.borrow_mut();
        let before = entries.len();
        entries.retain(|e| e.inv != inv);
        if entries.len() != before {
            drop(entries);
            self.wake.wake();
        }
    }

    pub fn state(&self, inv: InvocationId) -> Option<GateState> {
        self.entries
            .borrow()
            .iter()
            .find(|e| e.inv == inv)
            .map(|e| e.state)
    }

    pub fn deadline(&self) -> Option<Instant> {
        let gate = Duration::from_millis(u64::from(self.gate_ms.get()));
        self.entries
            .borrow()
            .iter()
            .filter(|e| e.expires())
            .map(|e| e.since + gate)
            .min()
    }

    /// Lets the next frame show a worker while the invocation still owns typed-ahead input.
    pub(crate) fn show_worker(&self, inv: InvocationId) {
        if let Some(entry) = self.entries.borrow_mut().iter_mut().find(|e| e.inv == inv) {
            entry.worker = true;
            self.wake.wake();
        }
    }

    pub(crate) fn shows_worker(&self, inv: InvocationId) -> bool {
        self.entries.borrow().iter().any(|e| e.inv == inv && e.worker)
    }

    pub(crate) fn can_interrupt_worker(&self) -> bool {
        self.interrupt_offers.get() > 0
    }

    /// Delay redisplay so a fast await shows a single frame. A visible worker needs no delay.
    pub fn quiet_until(&self) -> Option<Instant> {
        let quiet = Duration::from_millis(u64::from(self.quiet_ms.get()));
        let held = self
            .entries
            .borrow()
            .iter()
            .filter(|e| e.state == GateState::Held && !e.worker)
            .map(|e| e.since + quiet)
            .max();
        let now = self.clock.now();
        let mut frames = self.frames.borrow_mut();
        // Expired holds may never be released if the buffer is gone or its highlight never arrives.
        frames.retain(|(holder, hold)| matches!(holder, FrameHolder::Prompt(_)) || now < hold.until(now));
        let framed = frames.iter_mut().map(|(_, hold)| hold.until(now)).max();
        held.max(framed)
    }

    /// Start the timeout on the first check because the turn itself can outlast the hold.
    /// This lets the prompt show its rows immediately or close with the asker's next action.
    pub fn hold_frame(&self, prompt: PromptId, at_most: Duration) {
        self.hold_by(FrameHolder::Prompt(prompt), at_most);
    }

    pub fn release_frame(&self, prompt: PromptId) {
        self.release_by(FrameHolder::Prompt(prompt));
    }

    /// Avoid flashing a partial buffer. Repeated holds keep the original deadline.
    pub fn hold_frame_for(&self, buf: BufferId, at_most: Duration) {
        if !self.holds_frame_for(buf) {
            self.hold_by(FrameHolder::Buffer(buf), at_most);
        }
    }

    pub fn release_frame_for(&self, buf: BufferId) {
        self.release_by(FrameHolder::Buffer(buf));
    }

    pub fn holds_frame_for(&self, buf: BufferId) -> bool {
        let now = self.clock.now();
        self.frames
            .borrow_mut()
            .iter_mut()
            .any(|(h, hold)| *h == FrameHolder::Buffer(buf) && now < hold.until(now))
    }

    /// Start the deadline immediately so a long turn cannot extend the wait for highlighting.
    pub fn hold_for_highlight(&self, at_most: Duration) -> HighlightHold {
        let n = self.highlights.get() + 1;
        self.highlights.set(n);
        let until = self.clock.now() + at_most;
        self.frames
            .borrow_mut()
            .push((FrameHolder::Highlight(n), FrameHold::Until(until)));
        HighlightHold(n)
    }

    pub fn release_highlight(&self, hold: HighlightHold) {
        self.release_by(FrameHolder::Highlight(hold.0));
    }

    fn hold_by(&self, holder: FrameHolder, at_most: Duration) {
        let mut frames = self.frames.borrow_mut();
        frames.retain(|(h, _)| *h != holder);
        frames.push((holder, FrameHold::For(at_most)));
    }

    fn release_by(&self, holder: FrameHolder) {
        let mut frames = self.frames.borrow_mut();
        let before = frames.len();
        frames.retain(|(h, _)| *h != holder);
        if frames.len() != before {
            drop(frames);
            self.wake.wake();
        }
    }

    pub fn expired(&self, now: Instant) -> SmallVec<[(InvocationId, Arc<str>); 1]> {
        let gate = Duration::from_millis(u64::from(self.gate_ms.get()));
        self.entries
            .borrow()
            .iter()
            .filter(|e| e.expires() && e.since + gate <= now)
            .map(|e| (e.inv, Arc::clone(&e.name)))
            .collect()
    }

    pub fn holder(&self) -> Option<Arc<str>> {
        self.entries
            .borrow()
            .iter()
            .find(|e| e.state == GateState::Held)
            .map(|e| Arc::clone(&e.name))
    }

    pub fn is_idle(&self) -> bool {
        self.entries.borrow().is_empty()
    }

    pub(crate) fn waker(&self) -> &Rc<LoopWake> {
        &self.wake
    }

    pub fn set_gate_ms(&self, ms: u32) {
        self.gate_ms.set(ms);
    }

    fn update(&self, inv: InvocationId, next: impl FnOnce(GateState) -> Option<GateState>) -> bool {
        let mut entries = self.entries.borrow_mut();
        let Some(entry) = entries.iter_mut().find(|e| e.inv == inv) else {
            return false;
        };
        match next(entry.state) {
            Some(state) if state != entry.state => {
                entry.state = state;
                true
            }
            _ => false,
        }
    }
}

impl Default for InputGate {
    fn default() -> Self {
        Self::new(Self::GATE_MS, Self::QUIET_MS)
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}

#[cfg(test)]
mod tests {
    use ned_base::ManualClock;

    use super::*;

    fn inv(n: u64) -> InvocationId {
        InvocationId(n)
    }

    fn gate(clock: &ManualClock) -> InputGate {
        InputGate::with_clock(Arc::new(clock.clone()), 200, 16, Arc::default())
    }

    #[test]
    fn prompts_open_the_lane_and_their_completion_re_holds_behind_the_current_holder() {
        let clock = ManualClock::new();
        let gate = gate(&clock);
        gate.hold(inv(1), "find".into(), clock.now(), InputOrigin::Interactive);
        gate.prompt_opened(inv(1));
        assert!(gate.open());
        gate.hold(inv(1), "find".into(), clock.now(), InputOrigin::Interactive);
        assert_eq!(gate.state(inv(1)), Some(GateState::Prompting(1)));
        gate.hold(inv(2), "submit".into(), clock.now(), InputOrigin::Interactive);
        clock.advance(Duration::from_secs(5));
        gate.prompt_closed(inv(1));
        assert_eq!(gate.state(inv(1)), Some(GateState::Held));
        gate.finish(inv(2));
        assert!(
            !gate.open(),
            "the re-held invocation keeps typed-ahead keys waiting"
        );
        assert_eq!(
            gate.deadline(),
            Some(clock.now() + Duration::from_millis(200)),
            "the re-hold restarts the backgrounding delay"
        );
        gate.finish(inv(1));
        assert!(gate.open());
    }

    fn pending_menu() -> PendingMenuInput {
        PendingMenuInput {
            keys: RefCell::default(),
            route: None,
            front: Rc::default(),
            replaying: false,
            quit: ned_display::parse_keys("C-x q").expect("keys"),
            cancel: CancelToken::detached(),
        }
    }

    fn press(mut key: ned_display::KeyInput, seq: ned_base::InputSeq) -> InputEvent {
        key.press = seq;
        InputEvent::Key {
            seq,
            chord: ned_display::chord_of(&key, &Default::default()).expect("a chord"),
            key,
            interrupt: None,
            bypassed: false,
            origin: InputOrigin::Interactive,
        }
    }

    #[test]
    fn a_failed_lookup_recovers_shift_space_as_text_and_discards_commands() {
        let gate = gate(&ManualClock::new());
        let input = pending_menu();
        let mut seq = ned_base::InputSeq::ZERO;
        for key in ned_display::KeyInput::spec("A S-SPC B C-x TAB RET") {
            seq = seq.next();
            input.push(&gate, press(key, seq));
        }
        assert_eq!(input.typed_text(), "A B");
        input.resume_text();
        for expected in ["A", " ", "B"] {
            assert!(matches!(
                input.front.pop(),
                Some(UiMsg::Input(InputEvent::Key { chord: KeyOrText::Text(s), .. })) if &*s == expected
            ));
        }
        assert!(input.front.pop().is_none());
    }

    #[test]
    fn a_pending_menu_hears_its_quit_sequence_between_releases_and_hands_them_on() {
        let gate = gate(&ManualClock::new());
        let input = pending_menu();
        let front = Rc::clone(&input.front);
        let mut seq = ned_base::InputSeq::ZERO.next();
        input.push(&gate, InputEvent::KeyUp { press: seq });
        assert!(!input.has_key_input(), "the launcher's release is not type-ahead");
        for key in ned_display::KeyInput::spec("C-x q") {
            assert!(!input.cancel.is_cancelled());
            seq = seq.next();
            input.push(&gate, press(key, seq));
            assert!(input.has_key_input());
            input.push(&gate, InputEvent::KeyUp { press: seq });
        }
        assert!(input.cancel.is_cancelled());
        drop(input);
        for n in [1, 2, 3] {
            assert!(matches!(
                front.pop(),
                Some(UiMsg::Input(InputEvent::KeyUp { press })) if press == ned_base::InputSeq(n)
            ));
        }
        assert!(front.pop().is_none());
    }

    #[test]
    fn interactive_holders_expire_and_replaying_ones_never_do() {
        let clock = ManualClock::new();
        let gate = gate(&clock);
        gate.hold(inv(1), "macro".into(), clock.now(), InputOrigin::Replay);
        assert_eq!(gate.deadline(), None);
        clock.advance(Duration::from_secs(10));
        assert!(gate.expired(clock.now()).is_empty());
        gate.finish(inv(1));

        gate.hold(inv(2), "slow".into(), clock.now(), InputOrigin::Interactive);
        clock.advance(Duration::from_millis(199));
        assert!(gate.expired(clock.now()).is_empty());
        clock.advance(Duration::from_millis(1));
        let expired = gate.expired(clock.now());
        assert_eq!(expired.len(), 1);
        gate.background(inv(2));
        assert!(gate.open());
        assert_eq!(gate.state(inv(2)), Some(GateState::Background));
        gate.prompt_opened(inv(2));
        gate.prompt_closed(inv(2));
        assert!(gate.open());
    }

    #[test]
    fn a_command_about_to_ask_keeps_the_lane_until_its_prompt_opens() {
        for (command, launcher) in [("dir.zoxide", true), ("git.commit_absorb", false)] {
            let clock = ManualClock::new();
            let gate = gate(&clock);
            if launcher {
                gate.hold_until_prompt(inv(1), command.into(), clock.now(), InputOrigin::Interactive);
            } else {
                gate.hold(inv(1), command.into(), clock.now(), InputOrigin::Interactive);
                gate.keep_until_prompt(inv(1));
            }
            assert_eq!(gate.deadline(), None, "{command}");
            clock.advance(Duration::from_secs(10));
            assert!(gate.expired(clock.now()).is_empty(), "{command}");
            assert!(!gate.open(), "keys wait for {command} to ask");
            gate.prompt_opened(inv(1));
            assert!(gate.open(), "{command}");
            gate.prompt_closed(inv(1));
            clock.advance(Duration::from_millis(200));
            assert_eq!(gate.expired(clock.now()).len(), 1, "{command}");
            gate.background(inv(1));
            gate.keep_until_prompt(inv(1));
            assert_eq!(gate.state(inv(1)), Some(GateState::Background), "{command}");
            assert!(gate.open(), "{command}");
        }
    }

    #[test]
    fn prompt_buffer_and_highlight_holds_share_the_list_each_released_by_its_owner() {
        let clock = ManualClock::new();
        let gate = gate(&clock);
        let buf = BufferId::default();
        let prompt = PromptId::default();
        let start = clock.now();
        gate.hold_frame_for(buf, Duration::from_millis(250));
        gate.hold_frame(prompt, Duration::from_millis(100));
        let hold = gate.hold_for_highlight(Duration::from_millis(400));
        assert_eq!(
            gate.quiet_until(),
            Some(start + Duration::from_millis(400)),
            "it waits for every holder, each within its own time"
        );
        gate.release_highlight(hold);
        assert_eq!(gate.quiet_until(), Some(start + Duration::from_millis(250)));
        assert!(
            gate.holds_frame_for(buf),
            "a highlight's release leaves the buffer's"
        );
        gate.release_frame_for(buf);
        assert_eq!(gate.quiet_until(), Some(start + Duration::from_millis(100)));
        let hold = gate.hold_for_highlight(Duration::from_millis(50));
        gate.release_frame(prompt);
        assert_eq!(
            gate.quiet_until(),
            Some(start + Duration::from_millis(50)),
            "a prompt's release leaves the highlight's"
        );
        gate.release_highlight(hold);
        assert_eq!(gate.quiet_until(), None);
    }
}
