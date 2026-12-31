// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The prefix argument and the echo of unfinished key sequences.
//! The next completed sequence consumes the argument even if its command is refused.

use std::rc::Rc;
use std::time::{Duration, Instant};

use ned_base::{FrameId, TimerId, ViewId};
use ned_display::{Key, KeyCode, KeySeq};
use smallvec::SmallVec;

use super::Engine;
use super::map::{self, Predicate};
use super::resolve::KeyCtx;
use super::transient::{self, Keep, Transient, TransientId, pop_transient, push_transient};
use crate::command::StaticPlace;
use crate::command::args::Args;
use crate::command::def::{CmdError, CmdFlags, CmdResult, CommandDef, Handler};
use crate::command::dispatch::{CommandEnd, PendingKeysHook, PostInvocationHook, PrefixSource};
use crate::command::invocation::{Invocation, Prefix};
use crate::cx::Cx;
use crate::editor::Editor;
use crate::option::OptType;
use crate::registry::{RegisterError, Registrar};
use crate::value::{Callback, Value};

crate::declare_options! {
    /// How long an unfinished key sequence (a prefix key, a prefix argument) waits before the echo area shows
    /// it, in milliseconds; 0 never shows it.
    pub ECHO_KEYSTROKES_MS: u32 = "keys.echo_keystrokes_ms", default 1000, scopes GLOBAL,
        type OptType::Int { min: 0, max: 60_000 }, apply echo_changed;
}

pub const UNIVERSAL: &str = "prefix.universal";
pub const DIGIT: &str = "prefix.digit";
pub const NEGATIVE: &str = "prefix.negative";
pub const PREFIX_MAP: &str = "command-count";

/// `When` predicates see the argument before the binding scales it.
pub fn armed(ed: &Editor) -> Prefix {
    Engine::of(ed).map_or(Prefix::None, Engine::armed)
}

pub fn unfinished(ed: &Editor) -> Option<KeySeq> {
    Engine::of(ed)?.unfinished()
}

/// While input is pending, the UI must route keys through the core, even in a terminal.
pub fn input_pending(ed: &Editor) -> bool {
    Engine::of(ed).is_some_and(|e| e.unfinished().is_some() || !e.transients.active().is_empty())
}

impl Engine {
    pub(crate) fn armed(&self) -> Prefix {
        self.armed_now().map_or(Prefix::None, |a| a.value.prefix())
    }

    fn armed_now(&self) -> Option<&Armed> {
        let sequences = self.transients.sequences();
        self.prefix.armed.as_ref().filter(|a| a.at == sequences)
    }

    fn unfinished(&self) -> Option<KeySeq> {
        let mut keys: SmallVec<[Key; 4]> = self.armed_now().map(|a| a.typed.clone()).unwrap_or_default();
        if let Some(pending) = &self.prefix.pending {
            keys.extend_from_slice(pending.keys());
        }
        (!keys.is_empty()).then_some(KeySeq::Keys(keys))
    }
}

#[derive(Default)]
pub(crate) struct PrefixState {
    armed: Option<Armed>,
    /// The argument the running command took, for a prefix command that goes on typing it.
    handed: Option<Armed>,
    pending: Option<KeySeq>,
    echo_timer: Option<TimerId>,
    echo_due: Option<Instant>,
    /// Whether the echo shows: it then follows every key at once.
    echoing: bool,
    pub(super) transient: Option<TransientId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Raw {
    Arg(Prefix),
    /// After a lone minus and a universal argument, commands get the number,
    /// but a digit starts a new number and `-` restores the lone minus.
    NegativeTimes4(i64),
}

impl Raw {
    fn prefix(self) -> Prefix {
        match self {
            Raw::Arg(p) => p,
            Raw::NegativeTimes4(n) => Prefix::Number(n),
        }
    }
}

#[derive(Clone, Debug)]
struct Armed {
    value: Raw,
    view: ViewId,
    /// The completed key sequences when it was typed: the next sequence takes it.
    at: u64,
    typed: SmallVec<[Key; 4]>,
    echoing: bool,
}

pub(crate) struct PrefixHooks;

impl PrefixSource for PrefixHooks {
    fn take(&self, cx: &mut Cx<'_>) -> Prefix {
        transient::settle_completed(cx);
        let engine = Engine::of_mut(cx.editor());
        let sequences = engine.transients.sequences();
        let state = &mut engine.prefix;
        // Only the next completed sequence can take the argument. Timers and scripts may run first.
        let waiting = state.armed.as_ref().is_some_and(|a| a.at == sequences);
        let taken = if waiting {
            None
        } else {
            state.armed.take().filter(|a| a.at + 1 == sequences)
        };
        let echoing = state.echoing;
        state.handed = taken.map(|a| Armed { echoing, ..a });
        let prefix = state.handed.as_ref().map_or(Prefix::None, |a| a.value.prefix());
        refresh_echo(cx);
        prefix
    }
}

impl PendingKeysHook for PrefixHooks {
    fn changed(&self, cx: &mut Cx<'_>, pending: Option<&KeySeq>) {
        Engine::of_mut(cx.editor()).prefix.pending = pending.cloned();
        refresh_echo(cx);
    }
}

impl PostInvocationHook for PrefixHooks {
    fn after(&self, cx: &mut Cx<'_>, ended: &CommandEnd<'_>) {
        let inv = ended.inv;
        let ed = cx.editor();
        if Engine::of(ed).is_some_and(|e| e.armed_now().is_some())
            && let Some(history) = ended.last_in(ed)
        {
            // Keep consecutive kills appending across a prefix argument.
            history.last_command = inv.last;
        }
    }
}

/// A sequence can end without invoking a command, leaving no `PrefixSource::take` to clean up.
fn settle_unclaimed(cx: &mut Cx<'_>) {
    let Some(engine) = Engine::of(cx.editor()) else {
        return;
    };
    let sequences = engine.transients.sequences();
    let ended = engine.transients.has_ended();
    let unclaimed = engine.prefix.armed.as_ref().is_some_and(|a| a.at < sequences);
    if ended {
        transient::settle_unclaimed(cx);
    }
    if unclaimed {
        Engine::of_mut(cx.editor()).prefix.armed = None;
        refresh_echo(cx);
    }
}

fn taken(ed: &Editor, inv: &Invocation) -> Raw {
    Engine::of(ed)
        .and_then(|e| e.prefix.handed.as_ref())
        .map(|a| a.value)
        .filter(|raw| raw.prefix() == inv.prefix)
        .unwrap_or(Raw::Arg(inv.prefix))
}

fn arm(cx: &mut Cx<'_>, inv: &Invocation, value: Raw, more: bool) {
    let engine = Engine::of_mut(cx.editor());
    let sequences = engine.transients.sequences();
    let previous = engine.prefix.handed.take().filter(|a| a.at + 1 == sequences);
    let old = engine.prefix.transient.take();
    let (mut typed, echoing) = previous.map_or_else(|| (SmallVec::new(), false), |a| (a.typed, a.echoing));
    typed.extend_from_slice(inv.keys.keys());
    if let Some(old) = old {
        pop_transient(cx, old);
    }
    let keymap = cx.editor().reg.keymaps.id(PREFIX_MAP).filter(|_| more);
    let pushed = keymap.map(|keymap| {
        push_transient(
            cx,
            Transient {
                keymap,
                keep: Keep::OneShot,
                timeout: None,
                on_exit: None,
                echo: None,
            },
        )
    });
    let state = &mut Engine::of_mut(cx.editor()).prefix;
    state.transient = pushed;
    state.armed = Some(Armed {
        value,
        view: inv.view,
        at: sequences,
        typed,
        echoing: false,
    });
    state.echoing = echoing;
    refresh_echo(cx);
}

/// Keep the argument and its digit map together. Password prompts require the same view too.
pub(crate) fn entering_view(cx: &mut Cx<'_>, frame: FrameId, view: ViewId) {
    let ed = cx.editor();
    if let Some(a) = Engine::of(ed).and_then(Engine::armed_now)
        && a.view != view
        && (ed.frame_showing(a.view) != Some(frame) || crate::prompt::buffer::is_masked(ed, view))
    {
        let keys = drop_armed(cx);
        if let Some(sink) = &cx.editor().reg.hooks.dispatch.macros {
            sink.prefix_dropped(&keys);
        }
    }
}

pub(crate) fn drop_armed(cx: &mut Cx<'_>) -> SmallVec<[Key; 4]> {
    let state = &mut Engine::of_mut(cx.editor()).prefix;
    let typed = state.armed.take().map(|a| a.typed).unwrap_or_default();
    if let Some(typing) = state.transient.take() {
        pop_transient(cx, typing);
    }
    refresh_echo(cx);
    typed
}

pub(super) fn drop_with(cx: &mut Cx<'_>, id: TransientId) {
    let state = &mut Engine::of_mut(cx.editor()).prefix;
    if state.transient == Some(id) {
        state.transient = None;
        state.armed = None;
        refresh_echo(cx);
    }
}

fn echo_changed(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    refresh_echo(cx);
    Ok(Value::Nil)
}

fn refresh_echo(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let enabled = echo_delay(ed).is_some();
    let Some(engine) = ed.ext.get_mut::<Engine>() else {
        return;
    };
    let keys = engine.unfinished().filter(|_| enabled);
    let state = &mut engine.prefix;
    match keys {
        None => {
            let (timer, shown) = (state.echo_timer.take(), std::mem::take(&mut state.echoing));
            state.echo_due = None;
            if let Some(timer) = timer {
                ed.timers.cancel(timer);
            }
            if shown {
                set_echo(ed, None);
            }
        }
        Some(keys) if state.echoing => set_echo(ed, Some(keys)),
        Some(_) => wait_for_pause(cx),
    }
}

/// An existing timer checks the new deadline when it fires.
fn wait_for_pause(cx: &mut Cx<'_>) {
    let Some(due) = echo_delay(cx.editor()).and_then(|delay| cx.services().clock.now().checked_add(delay))
    else {
        return;
    };
    let ed = cx.editor();
    let state = &mut Engine::of_mut(ed).prefix;
    state.echo_due = Some(due);
    if state.echo_timer.is_none() {
        arm_echo_timer(ed, due);
    }
}

fn arm_echo_timer(ed: &mut Editor, due: Instant) {
    let timer = ed.timers.add(due, None, echo_callback());
    Engine::of_mut(ed).prefix.echo_timer = Some(timer);
}

fn echo_delay(ed: &Editor) -> Option<Duration> {
    let frame = ed.focused_frame()?;
    let view = ed.focused_view(frame)?;
    let buffer = ed.views.get(view)?.buffer;
    let ms = crate::option::opt(ed, ECHO_KEYSTROKES_MS, buffer, view);
    (ms > 0).then(|| Duration::from_millis(u64::from(ms)))
}

fn echo_callback() -> Callback {
    Callback::Rust(Rc::new(|cx: &mut Cx<'_>, _: &[Value]| {
        let now = cx.services().clock.now();
        let ed = cx.editor();
        if echo_delay(ed).is_none() {
            refresh_echo(cx);
            return Ok(Value::Nil);
        }
        let state = &mut Engine::of_mut(ed).prefix;
        state.echo_timer = None;
        if let Some(due) = state.echo_due.filter(|due| *due > now) {
            arm_echo_timer(ed, due);
            return Ok(Value::Nil);
        }
        state.echo_due = None;
        let keys = Engine::of(ed).and_then(Engine::unfinished);
        if keys.is_some() {
            Engine::of_mut(ed).prefix.echoing = true;
            set_echo(ed, keys);
        }
        Ok(Value::Nil)
    }))
}

fn set_echo(ed: &mut Editor, keys: Option<KeySeq>) {
    match keys {
        Some(keys) => {
            if let Some(frame) = ed.focused_frame().and_then(|f| ed.frames.get_mut(f)) {
                frame.echo.prefix_echo = Some(keys);
            }
        }
        None => {
            for (_, frame) in ed.frames.iter_mut() {
                frame.echo.prefix_echo = None;
            }
        }
    }
}

fn universal(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let (value, more) = universal_after(taken(cx.editor(), inv));
    arm(cx, inv, value, more);
    Ok(())
}

fn digit(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let Some(d) = inv.keys.keys().last().and_then(|k| digit_of(*k)) else {
        return Err(CmdError::user(format!("{} is not a digit", inv.keys)));
    };
    let value = with_digit(taken(cx.editor(), inv), d);
    arm(cx, inv, value, true);
    Ok(())
}

fn negative(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let value = negated(taken(cx.editor(), inv));
    arm(cx, inv, value, true);
    Ok(())
}

/// The flag allows further input. After digits, universal ends entry and keeps the number.
fn universal_after(raw: Raw) -> (Raw, bool) {
    match raw {
        Raw::Arg(Prefix::None) => (Raw::Arg(Prefix::Universal(1)), true),
        Raw::Arg(Prefix::Universal(n)) => (Raw::Arg(Prefix::Universal(n.saturating_add(1))), true),
        Raw::Arg(Prefix::Minus) => (Raw::NegativeTimes4(-4), true),
        Raw::Arg(Prefix::Number(n)) => (Raw::Arg(Prefix::Number(n)), false),
        Raw::NegativeTimes4(n) => (Raw::NegativeTimes4(n.saturating_mul(4)), true),
    }
}

fn with_digit(raw: Raw, d: i64) -> Raw {
    Raw::Arg(match raw {
        Raw::Arg(Prefix::Number(n)) => {
            let d = if n < 0 { -d } else { d };
            Prefix::Number(n.saturating_mul(10).saturating_add(d))
        }
        // `-0` is still a lone minus, so `- 0 1` types −1.
        Raw::Arg(Prefix::Minus) if d == 0 => Prefix::Minus,
        Raw::Arg(Prefix::Minus) => Prefix::Number(-d),
        Raw::Arg(Prefix::None | Prefix::Universal(_)) | Raw::NegativeTimes4(_) => Prefix::Number(d),
    })
}

fn negated(raw: Raw) -> Raw {
    Raw::Arg(match raw {
        Raw::Arg(Prefix::Number(n)) => Prefix::Number(n.saturating_neg()),
        Raw::Arg(Prefix::Minus) => Prefix::None,
        Raw::Arg(Prefix::None | Prefix::Universal(_)) | Raw::NegativeTimes4(_) => Prefix::Minus,
    })
}

fn digit_of(key: Key) -> Option<i64> {
    match key.code() {
        KeyCode::Char(c) => c.to_digit(10).map(i64::from),
        KeyCode::Fn(_) => None,
    }
}

/// A negative universal argument looks numeric to commands but still accepts a minus.
fn no_digits_yet(ctx: &KeyCtx<'_>) -> bool {
    let raw = Engine::of(ctx.editor())
        .and_then(Engine::armed_now)
        .map(|a| a.value);
    !matches!(raw, Some(Raw::Arg(Prefix::Number(_))))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let flags = CmdFlags::NO_REPEAT | CmdFlags::NO_HISTORY | CmdFlags::KEEP_GOAL | CmdFlags::KEEP_SELECTION;
    let commands: [(&str, StaticPlace, &str, Handler); 3] = [
        (
            UNIVERSAL,
            StaticPlace::Anywhere,
            "Begin a prefix argument for the next command: 4, or 4 times the argument so far.",
            Handler::Sync(universal),
        ),
        (
            DIGIT,
            StaticPlace::Internal,
            "Add the digit of the key that runs this to the prefix argument.",
            Handler::Sync(digit),
        ),
        (
            NEGATIVE,
            StaticPlace::Anywhere,
            "Begin a negative prefix argument, or negate the one typed so far.",
            Handler::Sync(negative),
        ),
    ];
    for (name, place, doc, handler) in commands {
        reg.command(CommandDef::at(place, name, doc, handler).with_flags(flags))?;
    }
    // `runtime/lua/ned/keys/editing-helpers.lua` binds the transient minus sign with `prefix.no_digits`.
    reg.keymap(PREFIX_MAP);
    map::define_predicate(reg, "prefix.no_digits", Predicate::Key(no_digits_yet))?;
    let hooks = Rc::new(PrefixHooks);
    reg.prefix_source(Rc::clone(&hooks) as Rc<dyn PrefixSource>);
    reg.pending_keys(Rc::clone(&hooks) as Rc<dyn PendingKeysHook>);
    reg.post_invocation(hooks as Rc<dyn PostInvocationHook>);
    reg.background("keymap.settle", settle_unclaimed);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn arg(p: Prefix) -> Raw {
        Raw::Arg(p)
    }

    #[test]
    fn digits_and_minus_type_numbers_as_emacs_does() {
        let typed = |start: Raw, digits: &[i64]| digits.iter().fold(start, |p, &d| with_digit(p, d));
        assert_eq!(typed(arg(Prefix::Universal(1)), &[1, 2]), arg(Prefix::Number(12)));
        assert_eq!(
            typed(arg(Prefix::Minus), &[0, 1]),
            arg(Prefix::Number(-1)),
            "-01 is -1"
        );
        assert_eq!(typed(arg(Prefix::Minus), &[3, 4]), arg(Prefix::Number(-34)));
        assert_eq!(negated(arg(Prefix::Number(5))), arg(Prefix::Number(-5)));
        assert_eq!(negated(arg(Prefix::Universal(2))), arg(Prefix::Minus));
        assert_eq!(negated(arg(Prefix::Minus)), arg(Prefix::None));
        assert_eq!(negated(arg(Prefix::None)), arg(Prefix::Minus));
    }

    #[test]
    fn minus_then_c_u_is_a_list_that_digits_replace() {
        let (list, more) = universal_after(arg(Prefix::Minus));
        assert_eq!((list, more), (Raw::NegativeTimes4(-4), true), "M-- C-u is (-4)");
        assert_eq!(list.prefix(), Prefix::Number(-4), "a command gets -4");
        assert_eq!(with_digit(list, 5), arg(Prefix::Number(5)), "M-- C-u 5 is 5");
        assert_eq!(negated(list), arg(Prefix::Minus), "M-- C-u - is -");
        assert_eq!(universal_after(list), (Raw::NegativeTimes4(-16), true));
    }
}
