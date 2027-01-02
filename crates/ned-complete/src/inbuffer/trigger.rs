// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Automatic popup and inline completion while typing.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::{BufferId, CancelToken, CommandId, FrameId, Pos, Version, ViewId};
use ned_core::buffer::{BufferFlags, BufferKind};
use ned_core::command::dispatch::{CommandEnd, PostInvocationHook};
use ned_core::command::kbd_macro;
use ned_core::option::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::{Cx, Editor};

use super::{popup, providers, requests_at, symbol_before};

ned_core::option_enum! {
    /// What in-buffer completion does by itself while you type (`completion.auto`).
    pub enum Typing {
        /// Nothing: completion waits for `complete.at_point`.
        Off = "off",
        /// The popup opens by itself.
        Popup = "popup",
        /// Show the missing part of the first candidate at the primary cursor.
        Inline = "inline",
        /// Show an inline suggestion only when one candidate remains.
        InlineUnique = "inline_unique",
    }
}

ned_core::declare_options! {
    /// Choose how ned suggests completions as you type.
    ///
    /// - `off` waits for you to request a completion with `\[complete.at_point]`.
    /// - `popup` opens a list after `completion.auto_delay_ms` without typing or deleting.
    ///   Type at least `completion.auto_min_chars` characters of a symbol or use a character
    ///   in `completion.auto_trigger`. Until you select a candidate, `\[edit.electric_newline]`
    ///   still inserts a newline.
    /// - `inline` shows the rest of the first match at the primary cursor after
    ///   `completion.inline_min_chars` characters. Use `\<completion-inline>\[completion.inline_accept]`
    ///   to insert it. Browse matches with `completion.inline_next` and `completion.inline_previous`.
    /// - `inline_unique` shows a suggestion only when exactly one match remains.
    ///
    /// The `completion-inline` and `completion-inline-unique` faces style inline suggestions
    /// for multiple matches and a single match respectively.
    pub AUTO: Typing = "completion.auto", default Typing::Off, scopes GLOBAL, flags PERSIST,
        example Typing::Inline;
    /// Wait this many milliseconds before opening the popup. Typing or deleting resets the timer.
    pub AUTO_DELAY_MS: u64 = "completion.auto_delay_ms", default 200, scopes GLOBAL, flags PERSIST,
        type ned_core::option::OptType::Int { min: 0, max: 5000 }, example 100;
    /// How many symbol characters must precede point before the automatic popup opens.
    pub AUTO_MIN_CHARS: usize = "completion.auto_min_chars", default 3, scopes GLOBAL, flags PERSIST,
        type ned_core::option::OptType::Int { min: 1, max: 32 }, example 2;
    /// The characters after which the automatic popup opens whatever precedes them: `.` completes a
    /// member.
    pub AUTO_TRIGGER: Arc<str> = "completion.auto_trigger", default Arc::from("."), scopes GLOBAL,
        flags PERSIST, example Arc::from(".:>");
    /// How many symbol characters must precede point before the inline suggestion shows.
    pub INLINE_MIN_CHARS: usize = "completion.inline_min_chars", default 3, scopes GLOBAL, flags PERSIST,
        type ned_core::option::OptType::Int { min: 1, max: 32 }, example 2;
}

/// Edits that automatic completion follows while the user types a word.
pub fn typing_commands(ed: &Editor) -> impl Iterator<Item = CommandId> + '_ {
    [
        "edit.self_insert",
        "snippet.self_insert",
        "edit.delete_backward_char",
        "edit.delete_backward_dwim",
    ]
    .into_iter()
    .filter_map(move |name| ed.reg.commands.id(name))
}

pub(crate) fn inline_rules(ed: &Editor, buffer: BufferId, view: ViewId) -> (usize, bool) {
    (
        opt(ed, INLINE_MIN_CHARS, buffer, view),
        opt(ed, AUTO, buffer, view) == Typing::InlineUnique,
    )
}

#[derive(Default)]
struct Waiting {
    at: Option<(Instant, Place, u64)>,
    /// Each trigger moves the deadline of the same sleeping task.
    sleeping: bool,
}

type Place = (FrameId, ViewId, BufferId, Version, Pos);

#[derive(Default)]
struct Trigger {
    commands: RefCell<Option<Vec<CommandId>>>,
}

impl Trigger {
    fn follows(&self, ed: &Editor, command: CommandId) -> bool {
        let mut commands = self.commands.borrow_mut();
        let ids = commands.get_or_insert_with(|| typing_commands(ed).collect());
        ids.contains(&command)
    }
}

/// Point, the number of symbol characters before it, and the preceding character, if any.
fn typed_before(ed: &Editor, view: ViewId, buffer: BufferId) -> Option<(Pos, usize, Option<char>)> {
    let b = ed.buffers.get(buffer)?;
    if matches!(b.kind, BufferKind::Prompt(_) | BufferKind::Terminal(_))
        || b.flags.contains(BufferFlags::READ_ONLY)
    {
        return None;
    }
    let point = ed
        .views
        .get(view)
        .filter(|v| v.buffer == buffer)?
        .sels
        .primary()
        .head;
    let symbol = symbol_before(ed, buffer, point)?;
    let text = b.text();
    let symbol_chars = text.slice(symbol).to_cow().chars().count();
    let from = text.floor_char_boundary(point.saturating_sub(4));
    let last = text.slice(from..point).to_cow().chars().next_back();
    Some((point, symbol_chars, last))
}

/// The dispatcher listens for macro input only during recording and replay.
fn in_macro(ed: &Editor) -> bool {
    ed.reg.hooks.dispatch.macros.is_some() && (kbd_macro::recording(ed) || kbd_macro::replay_pending(ed))
}

impl PostInvocationHook for Trigger {
    fn after(&self, cx: &mut Cx<'_>, ended: &CommandEnd<'_>) {
        let inv = ended.inv;
        let outcome = &ended.outcome;
        if outcome.is_err() {
            return;
        }
        let ed = cx.editor();
        // The timer may already have handed the request to the providers.
        if in_macro(ed) {
            if let Some(waiting) = ed.ext.get_mut::<Waiting>() {
                waiting.at = None;
            }
            popup::cancel_pending_auto(cx);
            return;
        }
        let typing = opt(ed, AUTO, inv.buffer, inv.view);
        if typing == Typing::Off || !self.follows(ed, inv.command) {
            return;
        }
        ed.flush(inv.buffer);
        let Some((point, symbol_chars, last)) = typed_before(ed, inv.view, inv.buffer) else {
            return;
        };
        let triggered = last.is_some_and(|c| opt(ed, AUTO_TRIGGER, inv.buffer, inv.view).contains(c));
        if typing == Typing::Popup && triggered {
            // The trigger may have ended the previous symbol before command.post runs.
            popup::catch_up(cx);
        }
        if popup::shows_popup(cx.editor()) {
            // The popup follows the typing itself.
            return;
        }
        if symbol_chars == 1 {
            // Start scanning on the first character so the cache can warm while the user types.
            providers::prewarm(cx, inv.buffer, point);
        }
        let ed = cx.editor();
        if matches!(typing, Typing::Inline | Typing::InlineUnique)
            && !popup::is_open(ed)
            && symbol_chars >= opt(ed, INLINE_MIN_CHARS, inv.buffer, inv.view)
        {
            open(cx, inv.frame, inv.view, inv.buffer, popup::Start::Ghost);
        }
        let ed = cx.editor();
        if typing == Typing::Popup
            && (symbol_chars >= opt(ed, AUTO_MIN_CHARS, inv.buffer, inv.view) || triggered)
        {
            let delay = Duration::from_millis(opt(ed, AUTO_DELAY_MS, inv.buffer, inv.view));
            let version = ed.buffers.get(inv.buffer).map(|b| b.version());
            if let Some(version) = version {
                wait(cx, delay, (inv.frame, inv.view, inv.buffer, version, point));
            }
        } else if let Some(waiting) = cx.editor().ext.get_mut::<Waiting>() {
            waiting.at = None;
        }
    }
}

/// Opens the automatic popup for a provider's own trigger, without falling back to unrelated providers.
pub fn suggest(cx: &mut Cx<'_>, frame: FrameId, view: ViewId, buffer: BufferId, provider: &str) {
    let cancel = CancelToken::detached();
    if let Ok(mut parts) = requests_at(cx, view, buffer, false, &cancel) {
        parts.retain(|(p, _)| p.name() == provider);
        if !parts.is_empty() {
            let _ = popup::open(cx, frame, view, parts, cancel, popup::Start::Auto);
        }
    }
}

fn open(cx: &mut Cx<'_>, frame: FrameId, view: ViewId, buffer: BufferId, start: popup::Start) {
    let cancel = CancelToken::detached();
    let Ok(parts) = requests_at(cx, view, buffer, false, &cancel) else {
        return;
    };
    if let Err(err) = popup::open(cx, frame, view, parts, cancel, start) {
        tracing::debug!(target: "ned_complete", "no automatic completion: {err}");
    }
}

fn wait(cx: &mut Cx<'_>, delay: Duration, place: Place) {
    let due = cx.services().clock.now() + delay;
    let quit = cx.services().interrupt.quit.get();
    let waiting = cx.editor().ext.get_or_default::<Waiting>();
    waiting.at = Some((due, place, quit));
    if std::mem::replace(&mut waiting.sleeping, true) {
        return;
    }
    cx.spawn(TaskScope::Detached, "complete.auto", move |core| {
        Box::pin(async move {
            let mut until = due;
            loop {
                core.sleep_until(until).await;
                let Ok(next) = core.update(fire) else {
                    return;
                };
                match next {
                    Some(later) => until = later,
                    None => return,
                }
            }
        })
    });
}

fn fire(cx: &mut Cx<'_>) -> Option<Instant> {
    let quit = cx.services().interrupt.quit.get();
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let waiting = ed.ext.get_mut::<Waiting>()?;
    if let Some((due, _, _)) = waiting.at
        && due > now
    {
        return Some(due);
    }
    waiting.sleeping = false;
    let (_, (frame, view, buffer, version, point), opened) = waiting.at.take()?;
    if in_macro(ed) {
        return None;
    }
    ed.flush(buffer);
    let unmoved = ed.buffers.get(buffer).map(|b| b.version()) == Some(version)
        && ed
            .views
            .get(view)
            .is_some_and(|v| v.buffer == buffer && v.sels.primary().head == point)
        && quit == opened
        && opt(ed, AUTO, buffer, view) == Typing::Popup
        && ed.focused_view(frame) == Some(view);
    if unmoved && !popup::shows_popup(ed) {
        open(cx, frame, view, buffer, popup::Start::Auto);
    }
    None
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.post_invocation(Rc::new(Trigger::default()));
    Ok(())
}
