// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! While a picker looks up its project, hold typed input for the prompt opened by its returned
//! [`Asker`]. Discard it if focus changes, another prompt takes over or the command ends first.
//! Settle ownership before dispatching queued input. Only gate holders can reserve the keyboard.

use std::cell::Cell;
use std::collections::VecDeque;
use std::future::Future;
use std::rc::{Rc, Weak};

use ned_base::{CancelToken, FrameId, InvocationId, PromptId, ViewId};
use ned_display::{InputEvent, InputOrigin, Key, KeyOrText, KeySeq, PointerKind, UiMsg};
use smallvec::SmallVec;

use super::args::cancellable;
use super::def::CmdError;
use super::invocation::Invocation;
use super::kbd_macro;
use crate::cx::{AsyncCx, Cx};
use crate::editor::{Editor, RouteChange};
use crate::keymap::resolve::{self, LookupOpts, Outcome};
use crate::prompt::{Asker, buffer as prompts};
use crate::runtime::GateState;

const MACRO_STOPPED: &str = "Keyboard macro stopped: another prompt or window took the keyboard";

type Before = SmallVec<[PromptId; 2]>;

/// Dropping the keyboard before handing it to a prompt abandons the lookup.
#[derive(Clone, Debug, Default)]
pub struct Keyboard(Rc<Cell<Option<PromptId>>>);

impl Keyboard {
    pub(crate) fn hand_to(&self, id: PromptId) {
        self.0.set(Some(id));
    }
}

struct Lookup {
    inv: InvocationId,
    keyboard: Weak<Cell<Option<PromptId>>>,
    frame: FrameId,
    view: ViewId,
    cancel: CancelToken,
    /// The full binding promised by the loading notice, if any.
    quit: Option<Box<[Key]>>,
    before: Before,
    /// Whether another prompt or frame has the keyboard. The gate counts it as a prompt of the command's.
    lent: bool,
}

#[derive(Default)]
struct Lookups(SmallVec<[Lookup; 1]>);

fn lookups(ed: &Editor) -> &[Lookup] {
    ed.ext.get::<Lookups>().map_or(&[], |lookups| &lookups.0)
}

impl Lookup {
    fn picker(&self) -> Option<PromptId> {
        self.keyboard.upgrade()?.get()
    }

    fn taken(&self, ed: &Editor) -> bool {
        ed.focused_frame() != Some(self.frame)
            || opened_since(ed, self.frame, &self.before).is_some_and(|id| Some(id) != self.picker())
    }

    fn completes_quit(&self, waiting: &VecDeque<UiMsg>, event: &InputEvent) -> bool {
        let Some(keys) = self.quit.as_deref() else {
            return false;
        };
        let queued = waiting.iter().filter_map(|msg| match msg {
            UiMsg::Input(event) => Some(event),
            _ => None,
        });
        crate::runtime::gate::ends_with_keys(queued.chain(std::iter::once(event)), keys)
    }

    fn settle(&mut self, cx: &mut Cx<'_>, waiting: &mut VecDeque<UiMsg>) -> bool {
        let (picker, taken) = (self.picker(), self.taken(cx.editor()));
        let goes_on = picker.is_none() && self.keyboard.strong_count() > 0;
        if self.lent {
            if !goes_on {
                cx.gate().prompt_closed(self.inv);
            }
            return goes_on;
        }
        if goes_on && taken {
            self.lend(cx, waiting);
        } else if goes_on {
            // A prompt of another frame ends every wait for a prompt (`unowned_prompt_opened`).
            cx.gate().keep_until_prompt(self.inv);
        } else {
            let open = picker.is_some_and(|id| cx.editor().prompts.contains_key(id));
            if taken || !open {
                throw_away(cx, waiting);
            }
            // Release the reservation even if the command continues without a picker.
            cx.gate().asks_nothing(self.inv);
            cx.editor().routing_changed(RouteChange::Lookup);
        }
        goes_on
    }

    fn lend(&mut self, cx: &mut Cx<'_>, waiting: &mut VecDeque<UiMsg>) {
        if throw_away(cx, waiting) {
            cx.editor().message(MACRO_STOPPED);
        }
        self.lent = true;
        cx.gate().prompt_opened(self.inv);
        cx.editor().routing_changed(RouteChange::Lookup);
    }
}

fn opened_since(ed: &Editor, frame: FrameId, before: &[PromptId]) -> Option<PromptId> {
    prompts::innermost(ed, frame)
        .or_else(|| prompts::of_view(ed, prompts::question_elsewhere(ed, frame)?.1))
        .filter(|id| !before.contains(id))
}

/// Use the returned [`Asker`] for the picker. Even another prompt in the same invocation
/// cannot take the queued keys.
pub fn look_up<T>(
    core: &AsyncCx,
    inv: &Invocation,
    work: impl Future<Output = Result<T, CmdError>>,
) -> impl Future<Output = Result<(T, Asker), CmdError>> {
    look_up_with_quit(core, inv, None, work)
}

pub async fn look_up_with_quit<T>(
    core: &AsyncCx,
    inv: &Invocation,
    quit: Option<&KeySeq>,
    work: impl Future<Output = Result<T, CmdError>>,
) -> Result<(T, Asker), CmdError> {
    let (before, keyboard) = core.update(|cx| begin(cx, inv, quit))?;
    let found = cancellable(&inv.cancel, async {
        let found = work.await;
        // Wait even on error. A caller can retry at once and take the rest of the answer.
        let next = |cx: &mut Cx<'_>| {
            let open = opened_since(cx.editor(), inv.frame, &before)?;
            prompts::closed(cx.editor(), open)
        };
        while let Some(closed) = core.update(next)? {
            // The sender goes with the prompt.
            let _ = closed.await;
        }
        found
    })
    .await??;
    inv.cancel.check()?;
    let asker = Asker {
        keyboard,
        ..Asker::of(inv)
    };
    Ok((found, asker))
}

fn begin(cx: &mut Cx<'_>, inv: &Invocation, quit: Option<&KeySeq>) -> (Before, Option<Keyboard>) {
    let before: Before = cx.editor().prompts.keys().collect();
    if cx.gate().state(inv.id) != Some(GateState::Held) {
        return (before, None);
    }
    cx.gate().keep_until_prompt(inv.id);
    let keyboard = Keyboard::default();
    let ed = cx.editor();
    ed.ext.get_or_default::<Lookups>().0.push(Lookup {
        inv: inv.id,
        keyboard: Rc::downgrade(&keyboard.0),
        frame: inv.frame,
        view: inv.view,
        cancel: inv.cancel.clone(),
        quit: quit.map(|seq| seq.keys().into()),
        before: before.clone(),
        lent: false,
    });
    ed.routing_changed(RouteChange::Lookup);
    (before, Some(keyboard))
}

/// Terminal keys go through the core while the lookup holds the keyboard.
pub fn has_keyboard(ed: &Editor) -> bool {
    lookups(ed).iter().any(|lookup| !lookup.lent)
}

pub(crate) fn waits(core: &AsyncCx) -> bool {
    core.read(|r| has_keyboard(r.editor())).unwrap_or(false)
}

pub(crate) fn any(core: &AsyncCx) -> bool {
    core.read(|r| !lookups(r.editor()).is_empty()).unwrap_or(false)
}

pub(crate) fn resume(core: &AsyncCx) {
    each(core, |lookup, cx| {
        let ed = cx.editor();
        if lookup.lent && !lookup.cancel.is_cancelled() && !lookup.taken(ed) {
            lookup.lent = false;
            ed.routing_changed(RouteChange::Lookup);
            cx.gate().prompt_closed(lookup.inv);
            cx.gate().keep_until_prompt(lookup.inv);
        }
        true
    });
}

pub(crate) fn settle(core: &AsyncCx, waiting: &mut VecDeque<UiMsg>) {
    each(core, |lookup, cx| lookup.settle(cx, waiting));
    // What one command lent to another frame can belong to a command there.
    resume(core);
}

pub(crate) fn focus_moved(core: &AsyncCx, waiting: &mut VecDeque<UiMsg>) {
    each(core, |lookup, cx| {
        if !lookup.lent && cx.editor().focused_frame() != Some(lookup.frame) {
            lookup.lend(cx, waiting);
        }
        true
    });
}

fn each(core: &AsyncCx, mut f: impl FnMut(&mut Lookup, &mut Cx<'_>) -> bool) {
    core.update_unborrowed(|cx| {
        let mut list = std::mem::take(&mut cx.editor().ext.get_or_default::<Lookups>().0);
        list.retain(|lookup| f(lookup, cx));
        cx.editor().ext.get_or_default::<Lookups>().0 = list;
    });
}

/// A typed quit stops the command and discards earlier input. Its binding must not run again.
pub(crate) fn quit(core: &AsyncCx, event: &InputEvent, waiting: &mut VecDeque<UiMsg>) -> bool {
    // A replayed quit waits in order: it is for what the macro or the script opens by then.
    let InputEvent::Key {
        chord,
        interrupt,
        origin: InputOrigin::Interactive,
        ..
    } = event
    else {
        return false;
    };
    let quit = |cx: &mut Cx<'_>| {
        let interrupts = interrupt.is_some() || cx.gate().interrupts(chord);
        let ed = cx.editor();
        let stops = |lookup: &Lookup| {
            !lookup.lent
                && (interrupts || runs_quit(ed, lookup.view, chord) || lookup.completes_quit(waiting, event))
        };
        let Some(at) = lookups(ed).iter().rposition(stops) else {
            return false;
        };
        let lookup = &lookups(ed)[at];
        lookup.cancel.cancel();
        let (inv, picker, taken) = (lookup.inv, lookup.picker(), lookup.taken(ed));
        throw_away(cx, waiting);
        // Close the picker now so it cannot receive input typed after quit.
        if let Some(picker) = picker {
            prompts::close(cx, picker, None);
        }
        // For a prompt that opened meanwhile, `settle` throws away the input after the quit as well.
        if !taken {
            let ed = cx.editor();
            ed.ext.get_or_default::<Lookups>().0.remove(at);
            ed.routing_changed(RouteChange::Lookup);
            cx.gate().asks_nothing(inv);
        }
        true
    };
    core.update(quit).unwrap_or(false)
}

fn runs_quit(ed: &Editor, view: ViewId, chord: &KeyOrText) -> bool {
    let KeyOrText::Chord(key) = chord else {
        return false;
    };
    let quit = ed.reg.commands.id("keyboard.quit_dwim").map(Outcome::Command);
    quit == Some(resolve::lookup_in(ed, view, &[*key], LookupOpts::default()).outcome)
}

fn throw_away(cx: &mut Cx<'_>, waiting: &mut VecDeque<UiMsg>) -> bool {
    let mut stopped = false;
    waiting.retain(|msg| match msg {
        // A key, click or drag can have started before the lookup.
        UiMsg::Input(InputEvent::KeyUp { .. }) => true,
        UiMsg::Input(InputEvent::Pointer {
            kind: PointerKind::Release { .. } | PointerKind::Leave,
            ..
        }) => true,
        UiMsg::Input(event) => {
            let replayed = matches!(
                event,
                InputEvent::Key {
                    origin: InputOrigin::Replay,
                    ..
                }
            );
            if replayed && kbd_macro::replay_pending(cx.editor()) {
                stopped |= kbd_macro::drop_input(cx);
            }
            false
        }
        _ => true,
    });
    stopped
}
