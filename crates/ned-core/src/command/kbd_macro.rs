// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Replay feeds each round once regardless of cursor count. The last command must finish before
//! the next round starts. Nested macros run ahead of the enclosing round's queued keys.
//! Replayed commands hold the input gate without a timeout so keys wait for file or clipboard reads.
//! Skip secrets when recording and stop replay at them. Hidden terminal input can only be
//! detected on local Unix terminals.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ned_base::{BufferId, CommandId, InvocationId, UnitId, ViewId};
use ned_display::{InputOrigin, Key, KeyInput, KeyOrText, KeyParseError, KeyboardOpts, chord_of};

use super::args::Args;
use super::def::{CmdError, CmdFlags, CmdResult, CommandDef, Handler};
use super::dispatch::{CommandEnd, MacroSink, PostInvocationHook};
use super::invocation::{Invocation, InvokeOrigin, Prefix};
use crate::command::StaticPlace;
use crate::cx::Cx;
use crate::editor::{Editor, RouteChange};
use crate::keymap::map::{self, Binding, Bound};
use crate::keymap::prefix_arg;
use crate::keymap::transient::{self, Keep, Transient, TransientId, pop_transient, push_transient};
use crate::modal::{self, state};
use crate::registry::{OwnerClass, RegisterError, Registrar};
use crate::runtime::feed::InputFeed;

/// Called only after a successful replay.
pub type Finished = Box<dyn FnOnce(&mut Cx<'_>)>;

pub const DISCARD: &str = "macro.discard_key";

const DISCARD_MAP: &str = "macro-leftover-keys";

/// The keys are already queued. The timeout protects against lost keys.
const DISCARD_TIMEOUT: Duration = Duration::from_secs(1);

/// The older macros the ring keeps besides the last one.
pub const RING_MAX: usize = 8;

pub const NAMED_PREFIX: &str = "macro.";

/// Loaded after `init.lua`.
pub const MACROS_FILE: &str = "macros.lua";

const NO_MACRO: &str = "No keyboard macro defined.";

const ONE_MACRO: &str = "Only one keyboard macro defined.";

const STOPPED_AT_SECRET: &str = "Keyboard macro stopped: a password prompt takes typed keys only";

const INSERT_GUARD: &str = "<state:insert>";
const NEEDS_INSERT: &str = "Keyboard macro stopped. This input requires insert state.";

const DOC_KEYS: usize = 60;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Press {
    /// A key press and the chord the keymaps saw for it.
    Key(KeyInput, KeyOrText),
    Text(Box<str>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Input {
    press: Press,
    /// Keep the destination until the process has decided whether this is a password.
    watched: Option<ViewId>,
    /// The first press of a recording or appended section can depend on insert state.
    needs_insert: bool,
}

impl Input {
    fn new(press: Press) -> Self {
        Self {
            press,
            watched: None,
            needs_insert: false,
        }
    }

    fn key(&self) -> Option<Key> {
        match &self.press {
            Press::Key(_, chord) => chord.key(),
            Press::Text(text) => KeyOrText::Text(text.clone()).key(),
        }
    }

    /// A text commit must round-trip as one input even if it contains spaces or resembles a key.
    fn word(&self) -> String {
        let text = match &self.press {
            Press::Key(_, KeyOrText::Chord(key)) => return key.to_string(),
            Press::Key(_, KeyOrText::Text(text)) | Press::Text(text) => text,
        };
        if let Some(c) = text.chars().next()
            && c.len_utf8() == text.len()
            && !c.is_control()
            && (!c.is_whitespace() || c == ' ')
            && (!c.is_ascii() || matches!(self.press, Press::Key(..)))
        {
            return Key::char(c).to_string();
        }
        let mut word = String::from("<text:");
        for (i, c) in text.chars().enumerate() {
            if i != 0 {
                word.push(',');
            }
            let _ = write!(word, "{:x}", u32::from(c));
        }
        word.push('>');
        word
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KbdMacro {
    /// Clones must share this allocation. Replay uses pointer identity to detect recursive calls.
    inputs: Arc<[Input]>,
}

impl KbdMacro {
    /// Words use US-layout key presses. A character outside that layout becomes text.
    /// Hex Unicode code points in `<text:61,3000,62>` form a single commit.
    /// `<state:insert>` requires insert state before the next input, including after save and reload.
    pub fn parse(description: &str) -> Result<KbdMacro, KeyParseError> {
        let opts = KeyboardOpts::default();
        let mut inputs = Vec::new();
        let mut words = description.split_whitespace();
        while let Some(word) = words.next() {
            let needs_insert = word == INSERT_GUARD;
            let word = if needs_insert {
                words.next().ok_or(KeyParseError::Empty)?
            } else {
                word
            };
            let start = inputs.len();
            if let Some(codes) = word.strip_prefix("<text:").and_then(|s| s.strip_suffix('>')) {
                let mut text = String::new();
                for code in codes.split_terminator(',') {
                    let c = u32::from_str_radix(code, 16)
                        .ok()
                        .and_then(char::from_u32)
                        .ok_or_else(|| KeyParseError::UnknownName(format!("text:{codes}")))?;
                    text.push(c);
                }
                inputs.push(Input::new(Press::Text(text.into())));
            } else {
                match KeyInput::try_spec(word) {
                    Ok(presses) => inputs.extend(presses.into_iter().filter_map(|key| {
                        chord_of(&key, &opts).map(|chord| Input::new(Press::Key(key, chord)))
                    })),
                    Err(_) if word.chars().count() == 1 => {
                        inputs.push(Input::new(Press::Text(Box::from(word))))
                    }
                    Err(err) => return Err(err),
                }
            }
            if needs_insert {
                inputs.get_mut(start).ok_or(KeyParseError::Empty)?.needs_insert = true;
            }
        }
        Ok(KbdMacro {
            inputs: Arc::from(inputs),
        })
    }

    pub fn describe(&self) -> String {
        let mut words = Vec::new();
        for input in &*self.inputs {
            if input.needs_insert {
                words.push(INSERT_GUARD.to_owned());
            }
            words.push(input.word());
        }
        words.join(" ")
    }

    pub fn is_empty(&self) -> bool {
        self.inputs.is_empty()
    }
}

#[derive(Clone, Copy, Debug)]
pub enum MacroSource<'a> {
    Named,
    /// The full list in macros.lua, including shortcuts that may fail to bind.
    Saved(&'a [Shortcut]),
    /// User code owns this definition.
    Code,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Shortcut {
    pub map: Arc<str>,
    pub keys: Arc<str>,
}

impl Shortcut {
    pub fn global(keys: &str) -> Self {
        Self::new(crate::keymap::layer::GLOBAL_MAP, keys)
    }

    pub fn new(map: &str, keys: &str) -> Self {
        Self {
            map: Arc::from(map),
            keys: Arc::from(keys),
        }
    }

    fn bind(&self, reg: &mut Registrar<'_>, name: &str) -> Result<Bound, RegisterError> {
        // Reuse the map's predicates on each load. They can be Lua functions.
        fn replacement(row: Option<&Binding>, name: &str) -> Binding {
            match row {
                Some(Binding::When(inner, condition)) => {
                    Binding::When(Box::new(replacement(Some(inner), name)), condition.clone())
                }
                _ => Binding::command(name),
            }
        }

        let slot = map::SlotKey::parse(&self.keys)?;
        let ed: &Editor = reg.editor();
        let row = ed.reg.keymaps.id(&self.map).and_then(|map| {
            std::iter::once(map)
                .chain(map::ancestors(ed, map))
                .find_map(|id| map::slot_at(ed, id, &slot)?.effective())
                .map(|(binding, _)| binding)
        });
        let binding = replacement(row, name);
        map::bind_slot(reg, &self.map, &self.keys, slot, binding)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedMacro {
    /// Its name, without [`NAMED_PREFIX`].
    pub name: Arc<str>,
    pub command: CommandId,
    pub keys: KbdMacro,
    pub shortcuts: Vec<Shortcut>,
    pub from_code: bool,
    /// The last definition read or written here, independent of live registrations.
    pub baseline: Option<(KbdMacro, Vec<Shortcut>)>,
    /// Rolling back this unit also removes the binding.
    pub unit: UnitId,
}

impl NamedMacro {
    fn update(&mut self, keys: &KbdMacro, source: MacroSource<'_>) {
        self.keys = keys.clone();
        self.from_code = matches!(source, MacroSource::Code);
        if let MacroSource::Saved(disk) = source {
            self.baseline = Some((keys.clone(), disk.to_vec()));
            let inherited = std::mem::replace(&mut self.shortcuts, disk.to_vec());
            self.shortcuts
                .extend(inherited.into_iter().filter(|k| !disk.contains(k)));
        }
    }
}

#[derive(Debug)]
struct Recording {
    saved_counters: (i64, i64),
    inputs: Vec<Input>,
    /// Where the definition ends so far: after the last command that left no prefix argument pending.
    end: usize,
    /// Ignore commands that began before recording.
    first: InvocationId,
    /// Appending replaces the last macro without rotating the ring.
    append: bool,
    /// The automatic replay when appending can change state before the first typed key.
    base_len: usize,
    /// The masked inputs since the last recorded one.
    masked_tail: usize,
    /// A command that only installed a map for the following sequence belongs to that sequence.
    prefix_map: Option<(InvocationId, TransientId)>,
    /// Dropping a key that consumed some other map could change the meaning of the next key.
    consumed_map: bool,
}

impl Recording {
    fn new(base: Option<&KbdMacro>, first: InvocationId, saved_counters: (i64, i64)) -> Self {
        let inputs = base.map_or_else(Vec::new, |m| m.inputs.to_vec());
        Self {
            saved_counters,
            end: inputs.len(),
            base_len: inputs.len(),
            inputs,
            first,
            append: base.is_some(),
            masked_tail: 0,
            prefix_map: None,
            consumed_map: false,
        }
    }

    fn push(&mut self, input: Input) {
        self.inputs.push(input);
        self.masked_tail = 0;
    }

    /// An abandoned prefix must not combine with keys typed after a prompt.
    fn drop_prefix(&mut self, keys: &[Key]) {
        let Some(start) = self.inputs.len().checked_sub(keys.len()) else {
            return;
        };
        let tail = self.inputs[start..].iter().map(Input::key);
        if self.masked_tail == 0 && tail.eq(keys.iter().copied().map(Some)) {
            self.inputs.truncate(start);
            self.end = self.end.min(start);
        }
    }

    fn command_ended(&mut self, inv: &Invocation, prefix_pending: bool) {
        if inv.id >= self.first && !prefix_pending && self.prefix_map.is_none_or(|(id, _)| id != inv.id) {
            self.end = self.inputs.len();
            self.prefix_map = None;
            self.consumed_map = false;
        }
    }

    fn discard_terminator(&mut self, inv: &Invocation) {
        if inv.id < self.first || self.masked_tail != 0 || self.consumed_map {
            return;
        }
        // Fallbacks can change the chords but preserve the number of presses.
        let presses = inv.keys.keys().len();
        if presses == 0 || presses > self.inputs.len() - self.end {
            return;
        }
        let with_prefix = inv.prefix.is_given() || self.prefix_map.is_some();
        let end = if with_prefix {
            self.end
        } else {
            self.inputs.len() - presses
        };
        self.inputs.truncate(end);
    }

    /// The ending command's `own_keys` include masked keys already skipped by the recorder.
    fn finish(mut self, ed: &Editor, own_keys: usize) -> KbdMacro {
        let recorded = own_keys.saturating_sub(self.masked_tail);
        let end = self.end.min(self.inputs.len().saturating_sub(recorded));
        self.inputs.truncate(end);
        // A recording can end before the prompt does.
        self.inputs.retain_mut(|i| {
            i.watched
                .take()
                .is_none_or(|v| !crate::prompt::buffer::watching(ed, v))
        });
        KbdMacro {
            inputs: Arc::from(self.inputs),
        }
    }
}

struct Replay {
    inputs: Arc<[Input]>,
    /// The dispatcher counts inputs as it consumes them, even if the last command is still running.
    consumed: usize,
    /// Excludes the round already queued.
    /// `None` repeats until failure or quit.
    rounds_left: Option<u32>,
    stopped: bool,
    /// The quit generation the replay runs under. A change stops it unless [`replayed_quit`] updates it.
    quit: u64,
    finished: Option<Finished>,
    /// After a replay guard stops the macro, no remaining input may reach a window.
    withheld: bool,
}

impl std::fmt::Debug for Replay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Replay")
            .field("inputs", &self.inputs.len())
            .field("consumed", &self.consumed)
            .field("rounds_left", &self.rounds_left)
            .field("stopped", &self.stopped)
            .field("quit", &self.quit)
            .field("withheld", &self.withheld)
            .finish_non_exhaustive()
    }
}

enum Next {
    Wait,
    Discard,
    /// Nested rounds go to the front of the queue (`first`).
    Feed {
        inputs: Arc<[Input]>,
        first: bool,
    },
    Ended(Option<Finished>),
}

impl Replay {
    fn round_consumed(&self) -> bool {
        self.consumed >= self.inputs.len()
    }
}

#[derive(Debug, Default)]
struct State {
    recording: Option<Recording>,
    last: Option<KbdMacro>,
    /// The older macros, newest first.
    ring: VecDeque<KbdMacro>,
    named: HashMap<CommandId, NamedMacro>,
    /// Oldest first, undone in reverse on deletion.
    bound: HashMap<CommandId, Vec<(Shortcut, Bound)>>,
    last_name: Option<CommandId>,
    replay: Option<Replay>,
    /// Enclosing replays, innermost last.
    outer: Vec<Replay>,
    counter: i64,
    /// The counter's value before its last step, which `macro.start` inserts with a universal prefix.
    last_counter: i64,
    discarding: Option<TransientId>,
}

impl State {
    fn set_last(&mut self, m: KbdMacro, append: bool) {
        if let Some(previous) = self.last.take().filter(|_| !append) {
            self.ring.push_front(previous);
            self.ring.truncate(RING_MAX);
        }
        self.last = Some(m);
        self.last_name = None;
    }

    fn ring_empty(&self) -> Option<&'static str> {
        if self.last.is_none() {
            Some(NO_MACRO)
        } else if self.ring.is_empty() {
            Some(ONE_MACRO)
        } else {
            None
        }
    }

    /// Forward brings back the oldest macro, backward the newest.
    fn cycle(&mut self, next: bool) -> Result<KbdMacro, &'static str> {
        if let Some(why) = self.ring_empty() {
            return Err(why);
        }
        let popped = if next {
            self.ring.pop_back()
        } else {
            self.ring.pop_front()
        };
        let Some(new) = popped else {
            return Err(ONE_MACRO);
        };
        if let Some(last) = self.last.replace(new.clone()) {
            if next {
                self.ring.push_front(last);
            } else {
                self.ring.push_back(last);
            }
        }
        self.last_name = None;
        Ok(new)
    }

    fn take(&mut self, input: Input, origin: InputOrigin) -> bool {
        if origin == InputOrigin::Replay {
            if let Some(replay) = self.replay.as_mut().filter(|r| !r.round_consumed()) {
                replay.consumed += 1;
            }
            return false;
        }
        let ended = self.typed();
        if let Some(recording) = self.recording.as_mut() {
            recording.push(input);
        }
        ended
    }

    fn take_masked(&mut self) -> bool {
        let ended = self.typed();
        if let Some(recording) = self.recording.as_mut() {
            recording.masked_tail += 1;
        }
        ended
    }

    /// A final input that ran no command has no post-invocation hook to end replay.
    fn typed(&mut self) -> bool {
        let ended = self.replay.as_ref().is_some_and(Replay::round_consumed);
        if ended {
            self.replay = None;
            self.outer.clear();
        }
        ended
    }

    fn withholds(&self, masked: bool) -> bool {
        self.pending() && (masked || self.replay.iter().chain(&self.outer).any(|r| r.withheld))
    }

    /// Withhold queued inputs across the entire stack. Only the first reports the stop.
    fn withhold(&mut self) -> (bool, Next) {
        let stopping = !self.replay.iter().chain(&self.outer).any(|r| r.withheld);
        for replay in self.replay.iter_mut().chain(self.outer.iter_mut()) {
            replay.stopped = true;
            replay.withheld = true;
        }
        // An inner round may still await the command that opened the prompt.
        // Count the next key against the enclosing round.
        self.drop_consumed();
        if let Some(replay) = self.replay.as_mut() {
            replay.consumed += 1;
        }
        self.drop_consumed();
        let next = if self.replay.is_some() {
            Next::Wait
        } else {
            Next::Ended(None)
        };
        (stopping, next)
    }

    fn drop_consumed(&mut self) {
        while self.replay.as_ref().is_some_and(Replay::round_consumed) {
            self.replay = self.outer.pop();
        }
    }

    fn after_replayed(&mut self, failed: bool, quit: u64) -> Next {
        let Some(replay) = self.replay.as_mut() else {
            return Next::Wait;
        };
        let stopping = !replay.stopped && (failed || quit != replay.quit);
        replay.stopped |= stopping;
        if !replay.round_consumed() {
            return if stopping { Next::Discard } else { Next::Wait };
        }
        if !replay.stopped && replay.rounds_left.is_none_or(|left| left > 0) {
            replay.rounds_left = replay.rounds_left.map(|left| left - 1);
            replay.consumed = 0;
            return Next::Feed {
                inputs: Arc::clone(&replay.inputs),
                first: !self.outer.is_empty(),
            };
        }
        let Some(ended) = self.replay.take() else {
            return Next::Wait;
        };
        // Resume as if the command that called the inner macro had just finished.
        // A stopped inner replay counts as failure so the outer round discards its remaining keys.
        if let Some(outer) = self.outer.pop() {
            self.replay = Some(outer);
            return self.after_replayed(ended.stopped, quit);
        }
        Next::Ended(if ended.stopped { None } else { ended.finished })
    }

    fn stop(&mut self) -> Option<Next> {
        self.replay.as_ref()?;
        for replay in self.replay.iter_mut().chain(self.outer.iter_mut()) {
            replay.stopped = true;
        }
        self.drop_consumed();
        Some(match &self.replay {
            // The dispatcher withholds the rest already.
            Some(replay) if replay.withheld => Next::Wait,
            Some(_) => Next::Discard,
            None => Next::Ended(None),
        })
    }

    /// The dispatcher counts the current key only after resolution. Exclude it here but
    /// include all unconsumed inputs of stopped outer rounds.
    fn discarding(&self) -> bool {
        let left = |r: &Replay, now: usize| r.stopped && r.consumed + now < r.inputs.len();
        self.replay.as_ref().is_some_and(|r| left(r, 1)) || self.outer.iter().any(|r| left(r, 0))
    }

    fn pending(&self) -> bool {
        self.replay.iter().chain(&self.outer).any(|r| !r.round_consumed())
    }

    fn nest(&mut self, inputs: &Arc<[Input]>, rounds: Option<u32>, quit: u64) -> bool {
        let again = self
            .replay
            .iter()
            .chain(&self.outer)
            .any(|r| Arc::ptr_eq(&r.inputs, inputs));
        if again {
            return false;
        }
        let Some(running) = self.replay.take() else {
            return false;
        };
        self.outer.push(running);
        self.replay = Some(Replay {
            inputs: Arc::clone(inputs),
            consumed: 0,
            rounds_left: rounds.map(|n| n - 1),
            stopped: false,
            quit,
            finished: None,
            withheld: false,
        });
        true
    }
}

#[derive(Debug, Default)]
pub struct Macros {
    state: RefCell<State>,
}

#[derive(Debug)]
struct Recorder(Rc<Macros>);

impl MacroSink for Macros {
    fn recording(&self) -> bool {
        let state = self.state.borrow();
        state.recording.is_some() || state.replay.is_some()
    }

    fn key(&self, cx: &mut Cx<'_>, key: &KeyInput) {
        if let Some(chord) = chord_of(key, &KeyboardOpts::default()) {
            self.input(cx, Some(key), &chord, InputOrigin::Interactive);
        }
    }

    fn input(&self, cx: &mut Cx<'_>, key: Option<&KeyInput>, chord: &KeyOrText, origin: InputOrigin) {
        let mut input = Input::new(match (key.filter(|k| !k.is_text_only()), chord) {
            (Some(key), chord) => Press::Key(key.clone(), chord.clone()),
            (None, KeyOrText::Text(text)) => Press::Text(text.clone()),
            (None, KeyOrText::Chord(_)) => return,
        });
        let mut state = self.state.borrow_mut();
        if origin == InputOrigin::Interactive
            && let Some(recording) = &mut state.recording
        {
            let ed = cx.editor();
            let view = ed.focused_frame().and_then(|f| ed.focused_view(f));
            input.watched = view.filter(|v| crate::prompt::buffer::watching(ed, *v));
            let prefix = recording.prefix_map.map(|(_, id)| id);
            recording.consumed_map |= transient::ended_besides_prefixes(ed, prefix);
            if recording.inputs.len() == recording.base_len {
                input.needs_insert = view
                    .and_then(|v| ed.views.get(v))
                    .is_some_and(|v| in_insert(ed, v.buffer));
            }
        }
        let ended = state.take(input, origin);
        drop(state);
        if ended {
            relisten(cx.editor());
        }
    }

    fn masked_input(&self, cx: &mut Cx<'_>) {
        let ended = self.state.borrow_mut().take_masked();
        if ended {
            relisten(cx.editor());
        }
    }

    fn prefix_dropped(&self, keys: &[Key]) {
        if let Some(recording) = self.state.borrow_mut().recording.as_mut() {
            recording.drop_prefix(keys);
        }
    }
}

impl PostInvocationHook for Macros {
    fn after(&self, cx: &mut Cx<'_>, ended: &CommandEnd<'_>) {
        let inv = ended.inv;
        let outcome = &ended.outcome;
        if inv.origin != InvokeOrigin::Macro {
            self.after_typed(cx.editor(), inv);
            return;
        }
        let ed = cx.editor();
        if ed
            .reg
            .commands
            .get(inv.command)
            .is_some_and(|d| &*d.name == DISCARD)
        {
            // Discarded keys must leave the previous command last.
            if let Some(history) = ended.last_in(ed) {
                history.last_command = inv.last;
            }
        }
        let quit = cx.services().interrupt.quit.get();
        let next = self.state.borrow_mut().after_replayed(outcome.is_err(), quit);
        follow(cx, next);
    }
}

/// Replayed input consumed without reaching a command's post-invocation hook.
pub(super) fn replay_finished(cx: &mut Cx<'_>, failed: bool) {
    if let Some(m) = macros(cx.editor()) {
        let next = m
            .state
            .borrow_mut()
            .after_replayed(failed, cx.services().interrupt.quit.get());
        follow(cx, next);
    }
}

impl Macros {
    fn after_typed(&self, ed: &Editor, inv: &Invocation) {
        if let Some(recording) = self.state.borrow_mut().recording.as_mut() {
            recording.command_ended(inv, prefix_arg::armed(ed) != Prefix::None);
        }
    }
}

fn follow(cx: &mut Cx<'_>, next: Next) {
    match next {
        Next::Wait => {}
        Next::Discard => discard_rest(cx),
        Next::Feed { inputs, first } => {
            let fed = if first {
                feed_first(cx, &inputs);
                Ok(())
            } else {
                feed(cx.editor(), &inputs)
            };
            if let Err(err) = fed {
                let ed = cx.editor();
                if let Some(m) = macros(ed) {
                    let mut state = m.state.borrow_mut();
                    state.replay = None;
                    state.outer.clear();
                }
                relisten(ed);
                ed.report_error("macro", &err);
            }
        }
        Next::Ended(finished) => {
            let ed = cx.editor();
            relisten(ed);
            ed.routing_changed(RouteChange::Replay);
            if let Some(finished) = finished {
                finished(cx);
            }
        }
    }
}

/// Intercept queued keys above every other layer until the stopped round ends.
fn discard_rest(cx: &mut Cx<'_>) {
    let Some(keymap) = cx.editor().reg.keymaps.id(DISCARD_MAP) else {
        return;
    };
    let discarding = |ed: &Editor| macros(ed).is_some_and(|m| m.state.borrow().discarding());
    let id = push_transient(
        cx,
        Transient {
            keymap,
            keep: Keep::Pred(Rc::new(discarding)),
            timeout: Some(DISCARD_TIMEOUT),
            on_exit: None,
            echo: None,
        },
    );
    if let Some(m) = macros(cx.editor()) {
        m.state.borrow_mut().discarding = Some(id);
    }
}

fn in_insert(ed: &Editor, buffer: BufferId) -> bool {
    state::named(ed, state::INSERT).is_some_and(|id| modal::current(ed, buffer) == Some(id))
}

/// Check at dispatch, since an earlier round or the original part of an append may have left insert state.
pub(super) fn replay_blocked(ed: &Editor, view: Option<ViewId>, masked: bool) -> Option<&'static str> {
    let m = macros(ed)?;
    let state = m.state.borrow();
    if state.withholds(masked) {
        return Some(STOPPED_AT_SECRET);
    }
    let replay = state
        .replay
        .iter()
        .chain(state.outer.iter().rev())
        .find(|r| !r.round_consumed())?;
    let input = replay.inputs.get(replay.consumed)?;
    (input.needs_insert
        && view
            .and_then(|v| ed.views.get(v))
            .is_none_or(|v| !in_insert(ed, v.buffer)))
    .then_some(NEEDS_INSERT)
}

pub(super) fn drop_input(cx: &mut Cx<'_>) -> bool {
    let Some(m) = macros(cx.editor()) else {
        return false;
    };
    let (stopped, next, discarding) = {
        let state = &mut *m.state.borrow_mut();
        let (stopped, next) = state.withhold();
        // The discarding map hears no withheld key, so it ends here rather than taking the next typed one.
        let discarding = if state.pending() {
            None
        } else {
            state.discarding.take()
        };
        (stopped, next, discarding)
    };
    if let Some(id) = discarding {
        pop_transient(cx, id);
    }
    follow(cx, next);
    stopped
}

fn macros(ed: &Editor) -> Option<Rc<Macros>> {
    ed.ext.get::<Recorder>().map(|r| Rc::clone(&r.0))
}

pub(crate) fn forget_view(ed: &Editor, view: ViewId) {
    if let Some(m) = macros(ed)
        && let Some(r) = m.state.borrow_mut().recording.as_mut()
    {
        let keep = |i: &Input| i.watched != Some(view);
        r.end = r.inputs[..r.end].iter().filter(|i| keep(i)).count();
        r.inputs.retain(keep);
    }
}

/// Outside recording and replay, removing the sink saves an editor update per key.
fn listen(ed: &mut Editor, m: &Rc<Macros>) {
    let busy = {
        let state = m.state.borrow();
        state.recording.is_some() || state.replay.is_some()
    };
    ed.reg.hooks.dispatch.macros = busy.then(|| Rc::clone(m) as Rc<dyn MacroSink>);
}

fn relisten(ed: &mut Editor) {
    if let Some(m) = macros(ed) {
        listen(ed, &m);
    }
}

/// Route terminal keys through the core while recording or while replayed keys are queued.
pub fn recording(ed: &Editor) -> bool {
    macros(ed).is_some_and(|m| m.state.borrow().recording.is_some())
}

/// The last complete command before a picker starts recording its own edits.
pub(super) fn recording_end(ed: &Editor) -> Option<usize> {
    ed.reg.hooks.dispatch.macros.as_ref()?;
    macros(ed)?.state.borrow().recording.as_ref().map(|r| r.end)
}

pub fn replay_pending(ed: &Editor) -> bool {
    macros(ed).is_some_and(|m| m.state.borrow().pending())
}

pub fn defined(ed: &Editor) -> bool {
    macros(ed).is_some_and(|m| m.state.borrow().last.is_some())
}

pub fn executing(ed: &Editor) -> bool {
    macros(ed).is_some_and(|m| m.state.borrow().replay.is_some())
}

fn no_recorder() -> CmdError {
    CmdError::user("Keyboard macros are not available")
}

/// Appending preserves the counter and ignores `counter`.
pub fn start(ed: &mut Editor, append: bool, counter: Option<i64>) -> Result<(), CmdError> {
    let m = macros(ed).ok_or_else(no_recorder)?;
    {
        let state = &mut *m.state.borrow_mut();
        if state.recording.is_some() {
            return Err(CmdError::user("Already defining keyboard macro"));
        }
        if state.replay.is_some() {
            return Err(CmdError::user(
                "Can't define a keyboard macro while executing one",
            ));
        }
        let base = state.last.as_ref().filter(|_| append);
        let counters = (state.counter, state.last_counter);
        state.recording = Some(Recording::new(base, ed.cmdloop.next_invocation, counters));
        if !append {
            state.counter = counter.unwrap_or(0);
            state.last_counter = state.counter;
        }
    }
    listen(ed, &m);
    ed.routing_changed(RouteChange::MacroRecording);
    ed.message(if append {
        "Appending to kbd macro..."
    } else {
        "Defining kbd macro..."
    });
    Ok(())
}

/// Record a one-shot keymap prefix together with the command it modifies.
pub fn record_prefix_map(ed: &Editor, inv: &Invocation, map: TransientId) {
    if inv.origin == InvokeOrigin::Key
        && let Some(m) = macros(ed)
        && let Some(recording) = m.state.borrow_mut().recording.as_mut()
        && inv.id >= recording.first
        && recording.masked_tail == 0
    {
        recording.prefix_map = Some((inv.id, map));
    }
}

/// A refused stop leaves recording active. Only a direct binding has the stop's own keys.
pub fn check_end(ed: &Editor, inv: &Invocation) -> CmdResult {
    if !in_insert(ed, inv.buffer) {
        return Ok(());
    }
    if inv.origin == InvokeOrigin::Key
        && let Some(m) = macros(ed)
        && let Some(recording) = m.state.borrow_mut().recording.as_mut()
    {
        recording.discard_terminator(inv);
    }
    Err(CmdError::user(
        "Can only end or call kmacro in NORMAL or SPECIAL state.",
    ))
}

/// Exclude the pending prefix and the ending command's keys, including the whole picker
/// when chosen by name. Return whether the recording supplied a macro to repeat.
pub fn end(cx: &mut Cx<'_>, inv: Option<&Invocation>) -> Result<bool, CmdError> {
    let ed = cx.editor();
    let m = macros(ed).ok_or_else(no_recorder)?;
    let defined = {
        let state = &mut *m.state.borrow_mut();
        let mut recording = state
            .recording
            .take()
            .ok_or_else(|| CmdError::user("Not defining kbd macro"))?;
        if let Some(inv) = inv
            && inv.origin == InvokeOrigin::MetaX
            && inv.id >= recording.first
            && let Some(end) = cx
                .runtime()
                .running
                .borrow()
                .get(inv.id)
                .and_then(|r| r.recording_end)
        {
            recording.end = end;
        }
        let saved_counters = recording.saved_counters;
        let append = recording.append;
        let defined = recording.finish(cx.editor(), inv.map_or(0, |inv| inv.keys.keys().len()));
        let nonempty = !defined.is_empty();
        if nonempty {
            state.set_last(defined, append);
        } else {
            (state.counter, state.last_counter) = saved_counters;
        }
        nonempty
    };
    let ed = cx.editor();
    listen(ed, &m);
    ed.routing_changed(RouteChange::MacroRecording);
    ed.message(if defined {
        "Keyboard macro defined"
    } else {
        "Ignore empty macro"
    });
    Ok(defined)
}

pub fn cancel(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let Some(m) = macros(ed) else {
        return;
    };
    let mut state = m.state.borrow_mut();
    if let Some(recording) = state.recording.take() {
        (state.counter, state.last_counter) = recording.saved_counters;
        drop(state);
        listen(ed, &m);
        ed.routing_changed(RouteChange::MacroRecording);
    }
}

pub fn stop_replay(cx: &mut Cx<'_>) -> bool {
    let Some(m) = macros(cx.editor()) else {
        return false;
    };
    let Some(next) = m.state.borrow_mut().stop() else {
        return false;
    };
    follow(cx, next);
    true
}

/// A replayed quit must not interrupt its own replay or any enclosing replay.
pub fn replayed_quit(cx: &mut Cx<'_>) {
    let quit = cx.services().interrupt.quit.get();
    if let Some(m) = macros(cx.editor()) {
        let state = &mut *m.state.borrow_mut();
        for replay in state.replay.iter_mut().chain(state.outer.iter_mut()) {
            replay.quit = quit;
        }
    }
}

/// `previous` gives the last value without advancing.
pub fn insert_counter(ed: &Editor, step: i64, previous: bool) -> Result<i64, CmdError> {
    let m = macros(ed).ok_or_else(no_recorder)?;
    let state = &mut *m.state.borrow_mut();
    if previous {
        return Ok(state.last_counter);
    }
    let value = state.counter;
    state.last_counter = value;
    state.counter = value.saturating_add(step);
    Ok(value)
}

/// Invalidate the terminal's direct input route before queuing any replay keys.
fn feed(ed: &mut Editor, inputs: &[Input]) -> Result<(), CmdError> {
    let feed = ed
        .ext
        .get::<InputFeed>()
        .cloned()
        .ok_or_else(|| CmdError::user("This editor cannot replay keys"))?;
    ed.routing_changed(RouteChange::Replay);
    let failed = |e: crate::runtime::feed::FeedError| CmdError::user(e.to_string());
    let mut presses = Vec::new();
    for input in inputs {
        match &input.press {
            Press::Key(key, chord) => presses.push((key.clone(), chord.clone())),
            Press::Text(text) => {
                feed.presses(&std::mem::take(&mut presses)).map_err(failed)?;
                feed.text(text).map_err(failed)?;
            }
        }
    }
    feed.presses(&presses).map(drop).map_err(failed)
}

fn feed_first(cx: &mut Cx<'_>, inputs: &[Input]) {
    cx.editor().routing_changed(RouteChange::Replay);
    let presses = inputs.iter().map(|input| match &input.press {
        Press::Key(key, chord) => (key.clone(), chord.clone()),
        Press::Text(text) => (KeyInput::text_only(text), KeyOrText::Text(text.clone())),
    });
    let rt = cx.runtime();
    rt.front.push_first(presses);
    rt.changed();
}

/// `None` repeats until failure or quit. A typed call queued ahead of replay can add rounds
/// to the same macro. A replayed call cannot.
pub fn call(
    cx: &mut Cx<'_>,
    rounds: Option<u32>,
    replayed: bool,
    finished: Option<Finished>,
) -> Result<(), CmdError> {
    let m = macros(cx.editor()).ok_or_else(no_recorder)?;
    let last = m.state.borrow().last.clone();
    replay(cx, &m, last, rounds, replayed, finished)
}

pub fn call_macro(
    cx: &mut Cx<'_>,
    keys: &KbdMacro,
    rounds: Option<u32>,
    replayed: bool,
    finished: Option<Finished>,
) -> Result<(), CmdError> {
    let m = macros(cx.editor()).ok_or_else(no_recorder)?;
    replay(cx, &m, Some(keys.clone()), rounds, replayed, finished)
}

fn replay(
    cx: &mut Cx<'_>,
    m: &Rc<Macros>,
    keys: Option<KbdMacro>,
    rounds: Option<u32>,
    replayed: bool,
    finished: Option<Finished>,
) -> Result<(), CmdError> {
    let quit = cx.services().interrupt.quit.get();
    let ed = cx.editor();
    if let Some(running) = m.state.borrow_mut().replay.as_mut() {
        let same = keys
            .as_ref()
            .is_some_and(|k| Arc::ptr_eq(&k.inputs, &running.inputs));
        if replayed || !same {
            return Err(CmdError::user("Keyboard macro is already executing"));
        }
        running.rounds_left = match (running.rounds_left, rounds) {
            (Some(left), Some(more)) => Some(left.saturating_add(more)),
            _ => None,
        };
        return Ok(());
    }
    let inputs = keys
        .map(|k| k.inputs)
        .ok_or_else(|| CmdError::user("No kbd macro has been defined"))?;
    if rounds == Some(0) || inputs.is_empty() {
        return Ok(());
    }
    m.state.borrow_mut().replay = Some(Replay {
        inputs: Arc::clone(&inputs),
        consumed: 0,
        rounds_left: rounds.map(|n| n - 1),
        stopped: false,
        quit,
        finished,
        withheld: false,
    });
    listen(ed, m);
    let fed = feed(ed, &inputs);
    if fed.is_err() {
        m.state.borrow_mut().replay = None;
        listen(ed, m);
    }
    fed
}

pub fn last(ed: &Editor) -> Option<KbdMacro> {
    macros(ed).and_then(|m| m.state.borrow().last.clone())
}

/// Editing the last macro preserves the ring position.
pub fn set_last(ed: &Editor, keys: KbdMacro) -> Result<(), CmdError> {
    let m = macros(ed).ok_or_else(no_recorder)?;
    let state = &mut *m.state.borrow_mut();
    if state.recording.is_some() {
        return Err(CmdError::user("Already defining keyboard macro"));
    }
    state.set_last(keys, true);
    Ok(())
}

pub fn ring_second(ed: &Editor) -> Option<KbdMacro> {
    macros(ed).and_then(|m| m.state.borrow().ring.front().cloned())
}

pub fn ring_empty(ed: &Editor) -> Option<&'static str> {
    macros(ed).map_or(Some(NO_MACRO), |m| m.state.borrow().ring_empty())
}

pub fn cycle_ring(ed: &Editor, next: bool) -> Result<KbdMacro, CmdError> {
    let m = macros(ed).ok_or_else(no_recorder)?;
    let state = &mut *m.state.borrow_mut();
    if state.recording.is_some() {
        return Err(CmdError::user("Already defining keyboard macro"));
    }
    state.cycle(next).map_err(CmdError::user)
}

pub fn command_name(name: &str) -> Result<String, CmdError> {
    let fits = |c: char| c.is_alphanumeric() || c == '_' || c == '-';
    if name.is_empty() || !name.chars().all(fits) {
        return Err(CmdError::user(format!(
            "A keyboard macro's name is letters, digits, `_` and `-`, not `{name}`"
        )));
    }
    Ok(format!("{NAMED_PREFIX}{name}"))
}

/// Check for a command collision before reading a binding. A reserved ID is still available.
pub fn binding_name(ed: &Editor, name: &str) -> Result<String, CmdError> {
    let full = command_name(name)?;
    if let Some(id) = ed.reg.commands.id(&full)
        && named_of(ed, id).is_none()
        && let Some(def) = ed.reg.commands.get(id)
        && (!def.flags.contains(CmdFlags::PLACEHOLDER) || matches!(def.handler, Handler::Alias(_)))
    {
        return Err(CmdError::user(
            RegisterError::Duplicate {
                what: "command",
                name: Arc::from(full),
            }
            .to_string(),
        ));
    }
    Ok(full)
}

fn named_doc(keys: &KbdMacro) -> String {
    let description = keys.describe();
    match description.char_indices().nth(DOC_KEYS) {
        Some((cut, _)) => format!("Keyboard macro: {}…", &description[..cut]),
        None => format!("Keyboard macro: {description}"),
    }
}

/// Redefinition in the same unit updates in place. Replacing another unit's macro keeps its
/// shortcuts for `macro.save` and rollback restores it if its unit is still loaded.
pub fn define(
    reg: &mut Registrar<'_>,
    name: &str,
    keys: &KbdMacro,
    source: MacroSource<'_>,
) -> Result<CommandId, RegisterError> {
    let invalid = |message: String| RegisterError::Invalid(Arc::from(message));
    let full = command_name(name).map_err(|err| invalid(err.to_string()))?;
    if keys.is_empty() {
        return Err(invalid(format!("keyboard macro `{name}` has no keys")));
    }
    let m = macros(reg.editor()).ok_or_else(|| invalid(no_recorder().to_string()))?;
    let existing = reg.editor().reg.commands.id(&full);
    let unit = reg.unit();
    let owner = existing.and_then(|id| m.state.borrow().named.get(&id).map(|n| n.unit));
    if let (Some(id), Some(owner)) = (existing, owner)
        && owner == unit
    {
        if let Some(def) = reg.editor().reg.commands.get_mut(id) {
            def.doc = Arc::from(named_doc(keys));
        }
        if let Some(entry) = m.state.borrow_mut().named.get_mut(&id) {
            entry.update(keys, source);
        }
        return Ok(id);
    }
    let replaceable = owner.is_some();
    let def = CommandDef::anywhere(&full, &named_doc(keys), Handler::Sync(run_named));
    let id = reg.command_replacing(def, |_| replaceable)?;
    let previous = {
        let named = &mut m.state.borrow_mut().named;
        let mut entry = named.get(&id).cloned().unwrap_or_else(|| NamedMacro {
            name: Arc::from(name),
            command: id,
            keys: keys.clone(),
            shortcuts: Vec::new(),
            from_code: false,
            baseline: None,
            unit,
        });
        entry.unit = unit;
        entry.update(keys, source);
        named.insert(id, entry)
    };
    reg.record(move |cx| {
        let ed = cx.editor();
        let previous = previous.filter(|p| ed.units.is_open(p.unit));
        if let Some(m) = macros(ed) {
            let named = &mut m.state.borrow_mut().named;
            if named.get(&id).is_some_and(|n| n.unit == unit) {
                match previous {
                    Some(previous) => named.insert(id, previous),
                    None => named.remove(&id),
                };
            }
        }
    });
    Ok(id)
}

fn own_unit(ed: &Editor, name: &str, unit_name: &str) -> Option<UnitId> {
    let id = ed.reg.commands.id(&format!("{NAMED_PREFIX}{name}"))?;
    let named = named_of(ed, id)?;
    (ed.units.get(named.unit)?.name.as_ref() == unit_name).then_some(named.unit)
}

/// Reuse the unit for the same name so the binding survives and units do not accumulate.
pub fn name_macro(ed: &mut Editor, name: &str, keys: &KbdMacro) -> Result<CommandId, CmdError> {
    name_and_bind(ed, name, keys, None)
}

fn name_and_bind(
    ed: &mut Editor,
    name: &str,
    keys: &KbdMacro,
    shortcut: Option<Shortcut>,
) -> Result<CommandId, CmdError> {
    let command = command_name(name)?;
    let unit_name = format!("macro {name}");
    let existing = own_unit(ed, name, &unit_name);
    let unit = existing.unwrap_or_else(|| ed.units.open(&unit_name));
    let mut reg = Registrar::new(ed, unit, OwnerClass::User);
    // Binding can fail on a prefix. Do it before replacing an existing recording.
    let result = (|| {
        let bound = shortcut
            .map(|key| key.bind(&mut reg, &command).map(|bound| (key, bound)))
            .transpose()?;
        let result = define(&mut reg, name, keys, MacroSource::Named);
        if let Some((key, bound)) = bound {
            match &result {
                Ok(id) => remember(reg.editor(), *id, key, bound),
                Err(_) => map::unbind(reg.editor(), &bound),
            }
        }
        result
    })();
    if result.is_err() && existing.is_none() {
        ed.units.take_inverses(unit);
    }
    result.map_err(|err| CmdError::user(err.to_string()))
}

pub fn name_last(ed: &mut Editor, name: &str, shortcut: Option<Shortcut>) -> Result<CommandId, CmdError> {
    let keys = last(ed).ok_or_else(|| CmdError::user("No keyboard macro defined"))?;
    let id = name_and_bind(ed, name, &keys, shortcut)?;
    if let Some(m) = macros(ed) {
        m.state.borrow_mut().last_name = Some(id);
    }
    Ok(id)
}

pub fn named(ed: &Editor) -> Vec<NamedMacro> {
    let mut all: Vec<NamedMacro> = macros(ed)
        .map(|m| m.state.borrow().named.values().cloned().collect())
        .unwrap_or_default();
    all.sort_by(|a, b| a.name.cmp(&b.name));
    all
}

/// Resolve collisions among the bindings that macros.lua can recreate. A temporary
/// command on the same key can hide these bindings but cannot displace one on disk.
pub fn for_save(ed: &Editor) -> Vec<NamedMacro> {
    let Some(m) = macros(ed) else { return Vec::new() };
    let mut entries = named(ed);
    entries.retain(|n| !n.from_code);
    let state = m.state.borrow();
    let mut bindings = Vec::new();
    for entry in &entries {
        for (key, bound) in state.bound.get(&entry.command).into_iter().flatten() {
            if ed.units.is_open(bound.unit()) {
                bindings.push((bound, key, entry.command));
            }
        }
    }
    bindings.sort_unstable_by_key(|(b, ..)| std::cmp::Reverse(b.precedence()));
    let mut claimed = HashSet::new();
    let mut winners = HashMap::new();
    for (bound, key, command) in bindings {
        let wins = claimed.insert((bound.map(), bound.slot()));
        winners.entry((command, key)).or_insert(wins);
    }
    for entry in &mut entries {
        // A saved shortcut with a prefix conflict has no registration. Keep it on disk.
        entry
            .shortcuts
            .retain(|key| match winners.get(&(entry.command, key)) {
                Some(wins) => *wins,
                None => entry
                    .baseline
                    .as_ref()
                    .is_some_and(|(_, disk)| disk.contains(key)),
            });
    }
    entries
}

pub fn named_of(ed: &Editor, command: CommandId) -> Option<NamedMacro> {
    macros(ed).and_then(|m| m.state.borrow().named.get(&command).cloned())
}

pub fn last_name(ed: &Editor) -> Option<NamedMacro> {
    let m = macros(ed)?;
    let state = m.state.borrow();
    state.last_name.and_then(|id| state.named.get(&id).cloned())
}

/// The binding belongs to the macro's load unit so both roll back together.
pub fn bind(ed: &mut Editor, command: CommandId, key: Shortcut, class: OwnerClass) -> Result<(), CmdError> {
    let named = named_of(ed, command).ok_or_else(|| CmdError::user("That is no named keyboard macro"))?;
    let name = format!("{NAMED_PREFIX}{}", named.name);
    let bound = key
        .bind(&mut Registrar::new(ed, named.unit, class), &name)
        .map_err(|err| CmdError::user(err.to_string()))?;
    remember(ed, command, key, bound);
    Ok(())
}

fn remember(ed: &Editor, command: CommandId, key: Shortcut, bound: Bound) {
    if let Some(m) = macros(ed) {
        let state = &mut *m.state.borrow_mut();
        if let Some(entry) = state.named.get_mut(&command)
            && !entry.shortcuts.contains(&key)
        {
            entry.shortcuts.push(key.clone());
        }
        let bindings = state.bound.entry(command).or_default();
        bindings.retain(|(_, b)| ed.units.is_open(b.unit()));
        bindings.push((key, bound));
    }
}

pub fn bind_named(ed: &mut Editor, command: CommandId, key: Shortcut) -> Result<(), CmdError> {
    bind(ed, command, key, OwnerClass::User)
}

/// Preserve newer bindings on the same keys. Undoing them later must skip this deleted macro.
pub fn delete(ed: &mut Editor, name: &str) -> Option<NamedMacro> {
    let m = macros(ed)?;
    let id = ed.reg.commands.id(&format!("{NAMED_PREFIX}{name}"))?;
    let (deleted, bindings) = {
        let state = &mut *m.state.borrow_mut();
        let deleted = state.named.remove(&id)?;
        if state.last_name == Some(id) {
            state.last_name = None;
        }
        let bindings = state.bound.remove(&id).unwrap_or_default();
        (deleted, bindings)
    };
    for (_, bound) in bindings.iter().rev() {
        map::unbind(ed, bound);
    }
    ed.reg.commands.remove_command(id);
    Some(deleted)
}

/// Acknowledges only the written snapshot. Later edits stay local and are
/// based on the definition that just reached disk.
pub fn mark_saved(ed: &Editor, written: &[NamedMacro]) {
    let Some(m) = macros(ed) else { return };
    let mut state = m.state.borrow_mut();
    for saved in written {
        if let Some(entry) = state.named.get_mut(&saved.command)
            && entry.name == saved.name
            && !entry.from_code
            && entry.baseline == saved.baseline
        {
            entry.baseline = Some((saved.keys.clone(), saved.shortcuts.clone()));
        }
    }
}

/// A zero prefix means repeat until failure or quit. `Some(0)` would run no rounds.
pub fn rounds(prefix: Prefix) -> Option<u32> {
    match prefix.numeric() {
        0 => None,
        n => Some(u32::try_from(n.max(1)).unwrap_or(u32::MAX)),
    }
}

fn run_named(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let named =
        named_of(cx.editor(), inv.command).ok_or_else(|| CmdError::user("This keyboard macro is gone"))?;
    let m = macros(cx.editor()).ok_or_else(no_recorder)?;
    // Only a typed call of the running macro adds rounds. Other calls nest.
    let inside =
        m.state.borrow().replay.as_ref().is_some_and(|r| {
            inv.origin == InvokeOrigin::Macro || !Arc::ptr_eq(&r.inputs, &named.keys.inputs)
        });
    if !inside {
        return call_macro(cx, &named.keys, rounds(inv.prefix), false, None);
    }
    let rounds = rounds(inv.prefix);
    if rounds == Some(0) || named.keys.is_empty() {
        return Ok(());
    }
    let quit = cx.services().interrupt.quit.get();
    if !m.state.borrow_mut().nest(&named.keys.inputs, rounds, quit) {
        return Err(CmdError::user(format!(
            "Keyboard macro {NAMED_PREFIX}{} cannot run inside itself",
            named.name
        )));
    }
    feed_first(cx, &named.keys.inputs);
    Ok(())
}

fn discard_key(_cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(
        CommandDef::at(
            StaticPlace::States(&["macro-leftover-keys"]),
            DISCARD,
            "When a keyboard macro's replay stops at a failure or `\\[keyboard.quit_dwim]`: discard a key of the macro.",
            Handler::Sync(discard_key),
        )
        .with_flags(CmdFlags::NO_REPEAT | CmdFlags::NO_HISTORY),
    )?;
    // Every key of the map discards: `[t]` and `[printable]` in `runtime/lua/ned/keys/editing-helpers.lua`.
    reg.keymap(DISCARD_MAP);
    let m = Rc::new(Macros::default());
    reg.post_invocation(Rc::clone(&m) as Rc<dyn PostInvocationHook>);
    reg.extension(Recorder(m));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs(spec: &str) -> Vec<Input> {
        let opts = KeyboardOpts::default();
        KeyInput::spec(spec)
            .into_iter()
            .filter_map(|k| chord_of(&k, &opts).map(|c| Input::new(Press::Key(k, c))))
            .collect()
    }

    fn replaying(spec: &str, rounds: Option<u32>) -> State {
        State {
            replay: Some(Replay {
                inputs: Arc::from(inputs(spec)),
                consumed: 0,
                rounds_left: rounds.map(|n| n - 1),
                stopped: false,
                quit: 0,
                finished: Some(Box::new(|_| {})),
                withheld: false,
            }),
            ..State::default()
        }
    }

    fn take_all(state: &mut State, inputs: Vec<Input>, origin: InputOrigin) {
        for input in inputs {
            state.take(input, origin);
        }
    }

    #[test]
    fn pending_hints_can_consume_the_last_replayed_key() {
        use crate::command::dispatch::{Dispatcher, PendingKeysHook};
        struct Page;
        impl PendingKeysHook for Page {
            fn consume(&self, _: &mut Cx<'_>, _: ned_display::Key) -> bool {
                true
            }
        }
        let t = crate::server::tests::TestCore::new();
        t.update(|cx| {
            let ed = cx.editor();
            let m = macros(ed).unwrap();
            *m.state.borrow_mut() = replaying("x", Some(1));
            listen(ed, &m);
            ed.reg.hooks.dispatch.pending.push(Rc::new(Page));
        });
        let Press::Key(key, chord) = inputs("x").pop().unwrap().press else {
            unreachable!()
        };
        Dispatcher::new().input(
            &t.core,
            ned_display::InputEvent::Key {
                seq: ned_base::InputSeq(1),
                key,
                chord,
                origin: InputOrigin::Replay,
                interrupt: None,
                bypassed: false,
            },
        );
        assert!(!t.read(executing));
    }

    #[test]
    fn a_refused_edit_stops_the_round_and_a_named_outer_round() {
        use crate::command::dispatch::{ResolvedCall, run_outermost};
        let t = crate::server::tests::TestCore::new();
        for inside in [false, true] {
            let call = t.update(|cx| {
                let ed = cx.editor();
                let m = macros(ed).unwrap();
                let mut state = replaying("x y", Some(1));
                if inside {
                    take_all(&mut state, inputs("x"), InputOrigin::Replay);
                    assert!(state.nest(&inputs("a b").into(), Some(1), 0));
                }
                take_all(
                    &mut state,
                    inputs(if inside { "a" } else { "x" }),
                    InputOrigin::Replay,
                );
                *m.state.borrow_mut() = state;
                listen(ed, &m);
                let inv = ed.test_invocation(CommandId(0));
                ed.buffers
                    .get_mut(inv.buffer)
                    .unwrap()
                    .flags
                    .insert(crate::buffer::BufferFlags::READ_ONLY);
                let mut call =
                    ResolvedCall::mouse(ed, "prefix.universal", None, inv.frame, inv.view).unwrap();
                let unit = ed.units.open("test macro");
                call.command = Registrar::new(ed, unit, OwnerClass::User)
                    .command(
                        CommandDef::anywhere(
                            if inside { "test.inner" } else { "test.edit" },
                            "Edit.",
                            Handler::Sync(discard_key),
                        )
                        .with_flags(CmdFlags::REQUIRES_WRITABLE),
                    )
                    .unwrap();
                call.input = InputOrigin::Replay;
                call.origin = InvokeOrigin::Macro;
                call
            });
            let local = tokio::task::LocalSet::new();
            assert!(local.block_on(&t.rt, run_outermost(&t.core, call)).is_err());
            t.update(|cx| {
                let m = macros(cx.editor()).unwrap();
                let mut state = m.state.borrow_mut();
                assert!(state.replay.as_ref().unwrap().stopped);
                assert!(crate::keymap::transient::transients_active(cx.editor()));
                if inside {
                    take_all(&mut state, inputs("b"), InputOrigin::Replay);
                    assert!(matches!(state.after_replayed(false, 0), Next::Discard));
                    assert!(state.replay.as_ref().unwrap().stopped);
                }
                take_all(&mut state, inputs("y"), InputOrigin::Replay);
                assert!(matches!(state.after_replayed(false, 0), Next::Ended(None)));
            });
        }
    }

    fn summary(next: Next) -> (Option<usize>, bool, Option<bool>) {
        match next {
            Next::Wait => (None, false, None),
            Next::Discard => (None, true, None),
            Next::Feed { inputs, .. } => (Some(inputs.len()), false, None),
            Next::Ended(finished) => (None, false, Some(finished.is_some())),
        }
    }

    #[test]
    fn a_nested_replay_refuses_itself_and_stops_the_outer_one_with_it() {
        let mut state = replaying("x y z", Some(1));
        take_all(&mut state, inputs("x"), InputOrigin::Replay);
        let outer = Arc::clone(&state.replay.as_ref().expect("a replay").inputs);
        assert!(!state.nest(&outer, None, 0), "not inside itself");
        assert!(state.outer.is_empty());
        let inner: Arc<[Input]> = Arc::from(inputs("a b"));
        assert!(state.nest(&inner, None, 0));
        take_all(&mut state, inputs("a"), InputOrigin::Replay);
        assert_eq!(
            summary(state.after_replayed(true, 0)),
            (None, true, None),
            "a fails: b is discarded"
        );
        assert!(!state.discarding(), "b is the named macro's last key");
        take_all(&mut state, inputs("b"), InputOrigin::Replay);
        assert_eq!(
            summary(state.after_replayed(false, 0)),
            (None, true, None),
            "the named macro ended stopped: the outer round's rest is discarded"
        );
        assert!(state.discarding(), "y, then z");
        take_all(&mut state, inputs("y z"), InputOrigin::Replay);
        assert_eq!(
            summary(state.after_replayed(false, 0)),
            (None, false, Some(false))
        );
        assert!(state.replay.is_none() && state.outer.is_empty());
    }

    #[test]
    fn a_failure_on_a_nested_rounds_last_key_discards_the_outer_rounds_rest() {
        let mut state = replaying("x y z", Some(1));
        take_all(&mut state, inputs("x"), InputOrigin::Replay);
        let inner: Arc<[Input]> = Arc::from(inputs("a"));
        assert!(state.nest(&inner, Some(2), 0));
        assert!(
            matches!(state.after_replayed(false, 0), Next::Wait),
            "x's command ended"
        );
        take_all(&mut state, inputs("a"), InputOrigin::Replay);
        assert_eq!(
            summary(state.after_replayed(true, 0)),
            (None, true, None),
            "a fails: no second round, and the outer round's y and z are discarded"
        );
        assert!(state.discarding(), "y, then z");
        take_all(&mut state, inputs("y"), InputOrigin::Replay);
        assert!(!state.discarding(), "z is the outer round's last key");
        assert_eq!(summary(state.after_replayed(false, 0)), (None, false, None));
        take_all(&mut state, inputs("z"), InputOrigin::Replay);
        assert_eq!(
            summary(state.after_replayed(false, 0)),
            (None, false, Some(false)),
            "the outer replay ended stopped, no callback"
        );
    }

    #[test]
    fn a_moved_quit_generation_stops_the_replay() {
        let mut state = replaying("a", None);
        take_all(&mut state, inputs("a"), InputOrigin::Replay);
        assert_eq!(
            summary(state.after_replayed(false, 1)),
            (None, false, Some(false)),
            "a C-g between rounds ends it"
        );
        let mut typed = replaying("a b", None);
        assert!(
            matches!(typed.stop(), Some(Next::Discard)),
            "a typed C-g before the round discards it"
        );
        assert!(typed.discarding());
    }

    #[test]
    fn a_text_commit_stays_one_input_in_a_key_description() {
        let mut typed = inputs("C-x");
        for text in ["a\u{3000}b", " ", "\t\n", "x", "🦀", "<text:61>"] {
            typed.push(Input::new(Press::Text(Box::from(text))));
        }
        let keys = KbdMacro {
            inputs: Arc::from(typed),
        };
        let description = keys.describe();
        assert!(description.starts_with("C-x <text:61,3000,62> "));
        assert_eq!(KbdMacro::parse(&description), Ok(keys));
        assert!(KbdMacro::parse("<text:d800>").is_err());
    }

    std::thread_local! {
        static ANSWERS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    fn answered(
        _core: crate::AsyncCx,
        _inv: Invocation,
        args: Args,
    ) -> futures_util::future::LocalBoxFuture<'static, CmdResult> {
        Box::pin(async move {
            if let Some(crate::command::ArgValue::Text(text)) = args.get(0) {
                ANSWERS.with(|a| a.borrow_mut().push(text.to_string()));
            }
            Ok(())
        })
    }

    fn end_definition(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
        end(cx, Some(inv)).map(drop)
    }

    fn core_with_prompts() -> crate::server::tests::TestCore {
        use crate::command::{ArgSpec, Initial};
        ANSWERS.with(|a| a.borrow_mut().clear());
        let t = crate::server::tests::TestCore::new();
        t.update(|cx| {
            let ed = cx.editor();
            let unit = ed.units.open("prompts");
            let mut reg = Registrar::new(ed, unit, OwnerClass::User);
            for (name, key, initial) in [
                ("test.secret", "<f5>", Initial::Masked),
                ("test.plain", "<f6>", Initial::Empty),
            ] {
                let spec = ArgSpec::Text {
                    prompt: Arc::from("Text: "),
                    history: None,
                    initial,
                };
                reg.command(
                    CommandDef::anywhere(name, "Read a text.", Handler::Async(answered)).with_args([spec]),
                )
                .unwrap();
                reg.bind("global", key, Binding::command(name)).unwrap();
            }
            reg.command(CommandDef::anywhere(
                "test.char",
                "Type a character.",
                Handler::Sync(type_char),
            ))
            .unwrap();
            for c in ["h", "u", "n", "q", "z", "DEL"] {
                reg.bind("prompt", c, Binding::command("test.char")).unwrap();
            }
            reg.bind("prompt", "RET", Binding::command("prompt.submit"))
                .unwrap();
            reg.command(CommandDef::anywhere(
                "test.end",
                "End the definition.",
                Handler::Sync(end_definition),
            ))
            .unwrap();
            reg.bind("global", "C-x )", Binding::command("test.end")).unwrap();
        });
        t
    }

    /// Like askpass, open the prompt outside a command invocation.
    fn ask_secret(t: &crate::server::tests::TestCore, keys: &mut Keys) {
        use crate::command::{ArgSpec, ArgValue, Initial};
        let core = t.core.clone();
        keys.tasks.spawn_local(async move {
            let asker = core
                .read(|r| crate::prompt::Asker::focused(r.editor(), ned_base::CancelToken::detached()))
                .unwrap()
                .unwrap();
            let spec = ArgSpec::Text {
                prompt: Arc::from("Password: "),
                history: None,
                initial: Initial::Masked,
            };
            if let Ok(ArgValue::Text(text)) = crate::prompt::ask_in_echo_area(&core, asker, &spec).await {
                ANSWERS.with(|a| a.borrow_mut().push(text.to_string()));
            }
        });
        keys.tasks.block_on(&t.rt, async {
            for _ in 0..100 {
                tokio::task::yield_now().await;
            }
        });
        assert_eq!(prompt_input(t).as_deref(), Some(""), "the masked prompt is open");
    }

    fn type_char(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
        let buffer = cx.editor().views[inv.view].buffer;
        let end = cx.editor().buffers.get(buffer).map_or(0, |b| b.text().len());
        let failed = |err: crate::edit::EditError| CmdError::user(err.to_string());
        let mut tx = cx.edit(buffer).map_err(failed)?;
        match inv.keys.to_string().as_str() {
            "DEL" => tx.delete(end - 1..end).map(drop),
            typed => tx.insert(end, typed),
        }
        .map_err(failed)
    }

    fn events(spec: &str, origin: InputOrigin) -> Vec<ned_display::InputEvent> {
        inputs(spec)
            .into_iter()
            .map(|input| {
                let Press::Key(key, chord) = input.press else {
                    unreachable!()
                };
                ned_display::InputEvent::Key {
                    seq: ned_base::InputSeq(1),
                    key,
                    chord,
                    origin,
                    interrupt: None,
                    bypassed: false,
                }
            })
            .collect()
    }

    struct Keys {
        dispatcher: crate::command::dispatch::Dispatcher,
        tasks: tokio::task::LocalSet,
    }

    impl Keys {
        fn new() -> Self {
            Self {
                dispatcher: crate::command::dispatch::Dispatcher::new(),
                tasks: tokio::task::LocalSet::new(),
            }
        }
    }

    /// Give async commands a chance to open or close a prompt before the next key.
    fn send(t: &crate::server::tests::TestCore, keys: &mut Keys, spec: &str, origin: InputOrigin) {
        let Keys { dispatcher, tasks } = keys;
        tasks.block_on(&t.rt, async {
            for ev in events(spec, origin) {
                dispatcher.input(&t.core, ev);
                for _ in 0..100 {
                    tokio::task::yield_now().await;
                }
            }
        });
    }

    fn prompt_input(t: &crate::server::tests::TestCore) -> Option<String> {
        t.read(|ed| {
            let id = crate::prompt::buffer::innermost(ed, ed.focused_frame()?)?;
            crate::prompt::buffer::input(ed, id)
        })
    }

    #[test]
    fn a_password_typed_while_recording_stays_out_of_the_macro() {
        let t = core_with_prompts();
        let mut keys = Keys::new();
        t.update(|cx| start(cx.editor(), false, None)).unwrap();
        send(&t, &mut keys, "<f5> h u n DEL n RET", InputOrigin::Interactive);
        send(&t, &mut keys, "<f6> q z RET", InputOrigin::Interactive);
        t.update(|cx| end(cx, None)).unwrap();
        assert_eq!(ANSWERS.with(|a| a.borrow().clone()), ["hun", "qz"]);
        let keys = t.read(last).map(|m| m.describe());
        assert_eq!(
            keys.as_deref(),
            Some("<f5> <f6> q z RET"),
            "the masked prompt's keys, RET and DEL too, are not recorded; the plain prompt's are"
        );
        assert!(!t.read(recording));
    }

    #[test]
    fn ending_a_recording_in_a_masked_prompt_keeps_the_keys_before_it() {
        for (by_key, expected) in [(false, "<f6> q z RET"), (true, "<f6> q z RET <f5>")] {
            let t = core_with_prompts();
            let mut keys = Keys::new();
            t.update(|cx| start(cx.editor(), false, None)).unwrap();
            send(&t, &mut keys, "<f6> q z RET", InputOrigin::Interactive);
            let finish = if by_key {
                "<f5> h C-x )"
            } else {
                ask_secret(&t, &mut keys);
                "h C-x )"
            };
            send(&t, &mut keys, finish, InputOrigin::Interactive);
            assert!(!t.read(recording));
            assert_eq!(t.read(last).map(|m| m.describe()).as_deref(), Some(expected));
        }
    }

    #[test]
    fn a_prefix_a_masked_prompt_abandons_leaves_the_recording() {
        let t = core_with_prompts();
        let mut keys = Keys::new();
        t.update(|cx| start(cx.editor(), false, None)).unwrap();
        send(&t, &mut keys, "<f6> q z RET C-x", InputOrigin::Interactive);
        ask_secret(&t, &mut keys);
        send(&t, &mut keys, "h u RET <f6> q RET", InputOrigin::Interactive);
        t.update(|cx| end(cx, None)).unwrap();
        assert_eq!(ANSWERS.with(|a| a.borrow().clone()), ["qz", "hu", "q"]);
        assert_eq!(
            t.read(last).map(|m| m.describe()).as_deref(),
            Some("<f6> q z RET <f6> q RET"),
            "no C-x joins the keys after the prompt"
        );
    }

    #[test]
    fn a_replayed_key_never_answers_a_masked_prompt() {
        let t = core_with_prompts();
        let mut keys = Keys::new();
        send(&t, &mut keys, "<f5>", InputOrigin::Interactive);
        t.update(|cx| {
            let ed = cx.editor();
            let m = macros(ed).unwrap();
            *m.state.borrow_mut() = replaying("h u RET", Some(3));
            listen(ed, &m);
        });
        send(&t, &mut keys, "h", InputOrigin::Replay);
        assert_eq!(
            prompt_input(&t).as_deref(),
            Some(""),
            "the replayed key typed nothing"
        );
        assert_eq!(
            t.read(|ed| ed.messages.last().map(|m| m.to_string())).as_deref(),
            Some(STOPPED_AT_SECRET)
        );
        assert!(t.read(executing), "the round's other keys are still queued");
        send(&t, &mut keys, "u RET", InputOrigin::Replay);
        assert!(
            !t.read(executing),
            "the replay ended with its round, no round after it"
        );
        assert_eq!(prompt_input(&t).as_deref(), Some(""));
        assert!(ANSWERS.with(|a| a.borrow().is_empty()), "the prompt still waits");
        send(&t, &mut keys, "h u RET", InputOrigin::Interactive);
        assert_eq!(
            ANSWERS.with(|a| a.borrow().clone()),
            ["hu"],
            "the user's typing answers it"
        );
        let stops = t.read(|ed| ed.messages.lines().filter(|m| &***m == STOPPED_AT_SECRET).count());
        assert_eq!(stops, 1, "one message");
    }

    #[test]
    fn a_masked_prompt_a_nested_macro_opened_stops_the_outer_round_too() {
        let mut state = replaying("x n y z", Some(1));
        take_all(&mut state, inputs("x n"), InputOrigin::Replay);
        assert!(state.nest(&inputs("a <f5>").into(), Some(1), 0));
        take_all(&mut state, inputs("a <f5>"), InputOrigin::Replay);
        assert!(state.withholds(true), "the outer round's y");
        assert!(matches!(state.withhold(), (true, Next::Wait)));
        assert!(matches!(state.withhold(), (false, Next::Ended(None))));
        assert!(
            matches!(state.after_replayed(false, 0), Next::Wait),
            "the prompt's command ends with nothing after it"
        );
    }

    #[test]
    fn failed_macro_names_leave_no_load_units() {
        let t = crate::server::tests::TestCore::new();
        t.update(|cx| {
            let ed = cx.editor();
            let n = ed.units.len();
            for name in ["?", "?", "discard_key"] {
                assert!(name_macro(ed, name, &KbdMacro::parse("a").unwrap()).is_err());
                assert_eq!(ed.units.len(), n);
            }
        });
    }
}
