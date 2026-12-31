// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Key bindings select answer commands. Show the current bindings by expanding `\[command]` in the
//! fixed key template only. The label can contain paths or typed text.

use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::{BufferId, CancelToken, InvocationId, PromptId, ViewId};
use ned_display::{InputEvent, InputOrigin, Key};
use tokio::sync::mpsc::UnboundedReceiver;

use super::buffer::{self, Kind, Opening, Reply};
use super::keys::KEY_MAP;
use super::{Asker, wait, yes_no_question};
use crate::command::StaticPlace;
use crate::command::args::{ArgSpec, ArgValue, cancellable};
use crate::command::def::{CmdError, CommandDef, Handler};
use crate::cx::{AsyncCx, Cx, ReadCx};
use crate::decor::preedit::Compositions;
use crate::editor::Editor;
use crate::keymap::resolve::{self, LookupOpts, Outcome};
use crate::keymap::{Binding, prefix_arg, transient};
use crate::registry::{RegisterError, Registrar};
use crate::runtime::waits::EntryGuard;
use crate::value::{Callback, Value};

pub const QUESTION_MAP: &str = "question:yes-no-all";

/// Trust prompts can open while the user types, so ordinary text must never grant trust.
pub const TRUST_MAP: &str = "question:trust-project";

/// Automatic questions have no plain-letter answers, including for No and View.
pub const OFFER_MAP: &str = "question:offer";

/// An earlier key may belong to text the user was already typing.
pub const REST: Duration = Duration::from_millis(500);

type ReadyAt = dyn Fn(&Editor, Instant) -> Option<Instant>;

struct Offer {
    inv: InvocationId,
    name: &'static str,
    map: &'static str,
    ready_at: Option<Box<ReadyAt>>,
}

struct WaitingForRest;

fn between_commands(ed: &Editor) -> bool {
    ed.focused_frame()
        .and_then(|frame| buffer::innermost(ed, frame))
        .is_none()
        && prefix_arg::unfinished(ed).is_none()
        && !Compositions::active(ed)
        && !crate::command::lookup::has_keyboard(ed)
        && !crate::command::kbd_macro::recording(ed)
        && !crate::command::kbd_macro::replay_pending(ed)
        && crate::menu::top(ed).is_none()
}

/// A prompt in another frame leaves this one free. Automatic questions still take turns.
pub fn can_offer(ed: &Editor) -> bool {
    ed.ext.get::<Offer>().is_none() && between_commands(ed)
}

fn resting_until(ed: &Editor, now: Instant) -> Option<Instant> {
    transient::last_key(ed).map(|t| t + REST).filter(|t| *t > now)
}

/// Wake the background check once typing stops, even if nothing else needs a redraw.
pub fn ready_to_offer(cx: &mut Cx<'_>) -> bool {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    if !can_offer(ed) {
        return false;
    }
    let Some(due) = resting_until(ed, now) else {
        return true;
    };
    if ed.ext.get::<WaitingForRest>().is_none() {
        ed.ext.insert(WaitingForRest);
        ed.timers.add(
            due,
            None,
            Callback::Rust(std::rc::Rc::new(|cx, _| {
                cx.editor().ext.remove::<WaitingForRest>();
                Ok(Value::Nil)
            })),
        );
    }
    false
}

/// Reserve the keyboard after queued input has run. Return no offer if there is no
/// focused window. `ready_at` returns the earliest time the target will accept a
/// question, or None while waiting for a change such as clearing a draft.
pub async fn wait_to_offer(
    core: &AsyncCx,
    cancel: &CancelToken,
    name: &'static str,
    ready_at: impl Fn(&Editor, Instant) -> Option<Instant> + 'static,
) -> Result<Option<(Asker, EntryGuard)>, CmdError> {
    core.runtime().wake.wake();
    loop {
        cancellable(cancel, core.idle()).await?;
        cancel.check()?;
        if !core.runtime().gate.open() {
            continue;
        }
        // A read flushes edits without waking another turn while the target is busy.
        let now = core.services().clock.now();
        let Some(due) = core.read(|r| {
            let ed = r.editor();
            if !can_offer(ed) {
                return None;
            }
            Some(resting_until(ed, now).unwrap_or(now).max(ready_at(ed, now)?))
        })?
        else {
            continue;
        };
        if due <= now {
            let check = Box::new(ready_at);
            return Ok(core.update(|cx| reserve(cx, cancel.clone(), name, OFFER_MAP, Some(check)))?);
        }
        cancellable(cancel, core.sleep_until(due)).await?;
        core.runtime().wake.wake();
    }
}

/// A provider's request stays pending when typing withdraws the question.
pub async fn ask_when_idle<T>(
    core: &AsyncCx,
    cancel: &CancelToken,
    name: &'static str,
    ask: impl AsyncFn(Asker) -> Result<T, CmdError>,
) -> Result<T, CmdError> {
    loop {
        let (asker, _input) = wait_to_offer(core, cancel, name, |_, now| Some(now))
            .await?
            .ok_or(CmdError::Cancelled)?;
        match ask(asker).await {
            Err(CmdError::Cancelled) => cancel.check()?,
            result => return result,
        }
    }
}

/// A detached question must reclaim the input lane when its prompt closes. Keep
/// the guard until the answer has been applied or the question withdrawn.
pub fn offer(
    cx: &mut Cx<'_>,
    cancel: CancelToken,
    name: &'static str,
    map: &'static str,
) -> Option<(Asker, EntryGuard)> {
    reserve(cx, cancel, name, map, None)
}

fn reserve(
    cx: &mut Cx<'_>,
    cancel: CancelToken,
    name: &'static str,
    map: &'static str,
    ready_at: Option<Box<ReadyAt>>,
) -> Option<(Asker, EntryGuard)> {
    let ed = cx.editor();
    if !can_offer(ed) {
        return None;
    }
    let mut asker = Asker::focused(ed, cancel)?;
    let inv = ed.cmdloop.new_invocation();
    asker.inv = Some(inv);
    ed.ext.insert(Offer {
        inv,
        name,
        map,
        ready_at,
    });
    cx.gate().hold(
        inv,
        name.into(),
        cx.services().clock.now(),
        InputOrigin::Interactive,
    );
    let guard = EntryGuard::new(cx, move |cx| {
        let ed = cx.editor();
        if ed.ext.get::<Offer>().is_some_and(|o| o.inv == inv) {
            ed.ext.remove::<Offer>();
            // Dropping the wait normally schedules prompt cleanup on a later turn.
            // Do not leave a live question without its input guard in the meantime.
            let open = ed
                .prompts
                .keys()
                .find(|&id| buffer::asker_inv(ed, id) == Some(inv));
            if let Some(id) = open {
                buffer::close(cx, id, None);
            }
        }
        cx.gate().finish(inv);
    });
    Some((asker, guard))
}

/// Check the reservation at the point where the prompt takes focus, including for pickers.
pub(super) fn opening_offer(cx: &mut Cx<'_>, asker: &Asker) -> Result<Option<&'static str>, CmdError> {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    if ed.ext.get::<Offer>().is_none_or(|o| Some(o.inv) != asker.inv) {
        return Ok(None);
    }
    // Opening a picker can run deferred work after the reservation.
    ed.flush_all();
    let offer = ed.ext.get::<Offer>().ok_or(CmdError::Cancelled)?;
    if ed.focused_frame() != Some(asker.frame)
        || ed.focused_view(asker.frame) != Some(asker.origin)
        || !between_commands(ed)
        || resting_until(ed, now).is_some()
        || offer
            .ready_at
            .as_ref()
            .is_some_and(|ready| ready(ed, now).is_none_or(|due| due > now))
    {
        return Err(CmdError::Cancelled);
    }
    Ok(Some(offer.map))
}

fn offered_prompt(ed: &Editor) -> Option<PromptId> {
    let inv = ed.ext.get::<Offer>()?.inv;
    let frame = ed.focused_frame()?;
    let id = buffer::innermost(ed, frame)?;
    (buffer::asker_inv(ed, id) == Some(inv) && ed.focused_view(frame) == Some(ed.prompts.get(id)?.view))
        .then_some(id)
}

enum OfferInput {
    Answer,
    Browse,
    Dismiss,
}

/// A picker inherits editing commands too. Only choosing or navigating its rows
/// moves subsequent typing into the filter.
fn picker_input(r: &ReadCx<'_>, core: &AsyncCx, view: ViewId, key: Key) -> OfferInput {
    let lookup = resolve::lookup(r, core, view, &[key], LookupOpts::default());
    let Outcome::Command(command) = lookup.outcome else {
        return OfferInput::Dismiss;
    };
    let Some(name) = r.editor().reg.commands.name_of(command) else {
        return OfferInput::Dismiss;
    };
    match &**name {
        "completion.next"
        | "completion.previous"
        | "completion.first"
        | "completion.last"
        | "completion.page_next"
        | "completion.page_previous"
        | "completion.group_next"
        | "completion.group_previous"
        | "completion.insert"
        | "prompt.submit_input"
        | "prompt.submit" => OfferInput::Browse,
        "prompt.abort" | "prompt.abort_all" => OfferInput::Answer,
        _ => OfferInput::Dismiss,
    }
}

fn offer_input(r: &ReadCx<'_>, core: &AsyncCx, id: PromptId, key: Key) -> OfferInput {
    let ed = r.editor();
    if buffer::awaiting_display(ed, id) {
        return OfferInput::Dismiss;
    }
    match buffer::asked_map(ed, id).as_deref() {
        // A requested rebuild keeps its original decline key after the pause.
        Some(TRUST_MAP) => match answer_bound_to(ed, TRUST_MAP, key).as_deref() {
            Some(YES | "prompt.abort") => OfferInput::Answer,
            Some(NO)
                if buffer::trust_ready_at(ed, id).is_some_and(|at| core.services().clock.now() >= at) =>
            {
                OfferInput::Answer
            }
            _ => OfferInput::Dismiss,
        },
        _ if key.is_printable() => OfferInput::Dismiss,
        Some(OFFER_MAP) => {
            let answer = answer_bound_to(ed, OFFER_MAP, key);
            // Leaving Insert withdraws an automatic grammar offer without recording a refusal.
            let grammar = ed
                .ext
                .get::<Offer>()
                .is_some_and(|o| o.name == "language.install");
            if grammar && answer.as_deref() == Some("prompt.abort") {
                let origin = ed.prompts[id].origin;
                let lookup = resolve::lookup(r, core, origin, &[key], LookupOpts::default());
                if let Outcome::Command(command) = lookup.outcome
                    && ed.reg.commands.id("modal.insert_exit") == Some(command)
                {
                    return OfferInput::Dismiss;
                }
            }
            if answer.is_some_and(|name| &*name == "prompt.abort" || buffer::trust_offers(ed, id, &name)) {
                OfferInput::Answer
            } else {
                OfferInput::Dismiss
            }
        }
        _ => picker_input(r, core, ed.prompts[id].view, key),
    }
}

/// Yield before key lookup and IME routing. Never hold a press to guess from the
/// next event or a timeout whether it was an answer.
pub(crate) fn yield_to_input(core: &AsyncCx, event: &InputEvent) {
    let key = match event {
        InputEvent::Key {
            chord,
            key,
            bypassed: false,
            interrupt: None,
            ..
        } if !key.repeat => chord.key(),
        InputEvent::Key {
            bypassed: false,
            interrupt: None,
            ..
        }
        | InputEvent::Text { .. } => None,
        InputEvent::Preedit { text, .. } if !text.is_empty() => None,
        _ => return,
    };
    let Ok(Some((id, input))) = core.read(|r| {
        let id = offered_prompt(r.editor())?;
        let input = key.map_or(OfferInput::Dismiss, |key| offer_input(r, core, id, key));
        Some((id, input))
    }) else {
        return;
    };
    match input {
        OfferInput::Answer => {}
        OfferInput::Browse => core.update_unborrowed(|cx| {
            cx.editor().ext.remove::<Offer>();
        }),
        OfferInput::Dismiss => core.update_unborrowed(|cx| buffer::dismiss(cx, id)),
    }
}

pub const YES: &str = "question.yes";
pub const NO: &str = "question.no";
pub const VIEW: &str = "project.trust_view";
pub const ALL: &str = "question.all";
/// Yes, for this one, then no more questions.
pub const LAST: &str = "question.last";
pub const STOP: &str = "question.stop";

/// A series of questions may wait for I/O between answers. Only its own answers
/// advance the input counters without withdrawing permission to ask again.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct QuestionOrigin {
    pub view: Option<ViewId>,
    pub buffer: Option<BufferId>,
    next: InvocationId,
    input: u64,
}

impl QuestionOrigin {
    pub fn now(ed: &Editor) -> Self {
        let view = ed.focused_frame().and_then(|f| ed.focused_view(f));
        let buffer = view.and_then(|v| ed.views.get(v)).map(|v| v.buffer);
        Self {
            view,
            buffer,
            next: ed.cmdloop.next_invocation,
            input: ed.input_generation(),
        }
    }

    pub async fn ask<T>(
        &mut self,
        core: &AsyncCx,
        question: impl Future<Output = Result<T, CmdError>>,
    ) -> Result<T, CmdError> {
        if !core.read(|r| {
            let ed = r.editor();
            *self == Self::now(ed) && crate::keymap::prefix_arg::unfinished(ed).is_none()
        })? {
            return Err(CmdError::Cancelled);
        }
        let answer = question.await?;
        let here = core.read(|r| Self::now(r.editor()))?;
        if self.view == here.view && self.buffer == here.buffer {
            *self = here;
        }
        Ok(answer)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyAnswer {
    /// The answer command the key ran, by name.
    Answer(Arc<str>),
    /// A key with no answer binding. The asker can ask again or replay it, as `replace.query` does.
    Other(Key),
}

pub async fn read_choice(
    core: &AsyncCx,
    asker: Asker,
    map: &str,
    label: &str,
    keys: &str,
) -> Result<KeyAnswer, CmdError> {
    choose(core, asker, map, label, keys, None).await
}

/// Read a choice about a buffer, following its name while waiting for input.
pub async fn read_buffer_choice(
    core: &AsyncCx,
    asker: Asker,
    map: &str,
    buffer: ned_base::BufferId,
    question: impl Fn(&str) -> String + 'static,
    keys: &str,
) -> Result<KeyAnswer, CmdError> {
    let subject = buffer::BufferQuestion {
        buffer,
        question: Box::new(question),
    };
    let label = core
        .read(|r| subject.label(r.editor()))?
        .ok_or_else(|| CmdError::user("The buffer is gone"))?;
    choose(core, asker, map, &label, keys, Some(subject)).await
}

/// Ignore answers until the question has been visible without a key for `REST`. Quit always works.
pub async fn read_trust(
    core: &AsyncCx,
    asker: Asker,
    label: &str,
    keys: &str,
    answers: &[&str],
) -> Result<Arc<str>, CmdError> {
    asker.cancel.check()?;
    let (id, replies) = open(core, &asker, TRUST_MAP, label, keys, |ed, id| {
        buffer::guard_trust(ed, id, answers);
    })?;
    match wait(core, &asker, id, replies).await? {
        ArgValue::Text(name) => Ok(name),
        _ => Err(CmdError::Quit),
    }
}

pub async fn trusts(core: &AsyncCx, asker: Asker, question: &str) -> Result<bool, CmdError> {
    let label = yes_no_question(question);
    let keys = "(\\[question.yes] or \\[question.no]) ";
    let answer = read_trust(core, asker, &label, keys, &[YES, NO]).await?;
    Ok(&*answer == YES)
}

/// View asks the caller to show the details without approving anything.
pub async fn read_with_view(core: &AsyncCx, asker: Asker, label: &str) -> Result<Arc<str>, CmdError> {
    let keys = "(\\[question.yes], \\[question.no], \\[project.trust_view] view) ";
    read_trust(core, asker, label, keys, &[YES, NO, VIEW]).await
}

/// Keep ordinary yes/no bindings, but discard answers queued before a delayed confirmation appeared.
pub async fn confirm_when_shown(core: &AsyncCx, asker: Asker, prompt: String) -> Result<bool, CmdError> {
    let spec = ArgSpec::YesNo {
        prompt: prompt.into(),
    };
    let (id, replies) = super::open_in(core, &asker, &spec, None, None, None, None)?;
    core.update(|cx| buffer::require_display(cx.editor(), id))?;
    Ok(wait(core, &asker, id, replies).await? == ArgValue::Bool(true))
}

async fn choose(
    core: &AsyncCx,
    asker: Asker,
    map: &str,
    label: &str,
    keys: &str,
    subject: Option<buffer::BufferQuestion>,
) -> Result<KeyAnswer, CmdError> {
    let (id, replies) = open(core, &asker, map, label, keys, |ed, id| {
        if let Some(subject) = subject {
            buffer::track_question(ed, id, subject);
        }
    })?;
    answer_of(core, &asker, map, id, replies).await
}

fn open(
    core: &AsyncCx,
    asker: &Asker,
    map: &str,
    label: &str,
    keys: &str,
    setup: impl FnOnce(&mut Editor, PromptId),
) -> Result<(PromptId, UnboundedReceiver<Reply>), CmdError> {
    core.update(|cx| {
        let dir = crate::view::buffer_dir(cx.editor(), asker.origin);
        let opening = Opening {
            keymap: Some(Arc::from(map)),
            keys: keys.to_owned(),
            ..Opening::new(Kind::Key { sequence: false }, label, dir)
        };
        let (id, replies) = buffer::open(cx, asker, opening, None)?;
        setup(cx.editor(), id);
        Ok((id, replies))
    })?
}

async fn answer_of(
    core: &AsyncCx,
    asker: &Asker,
    map: &str,
    id: PromptId,
    replies: UnboundedReceiver<Reply>,
) -> Result<KeyAnswer, CmdError> {
    match wait(core, asker, id, replies).await? {
        ArgValue::Text(name) => Ok(KeyAnswer::Answer(name)),
        ArgValue::Keys(keys) => {
            let key = keys
                .keys()
                .first()
                .copied()
                .ok_or_else(|| CmdError::user("No key was read"))?;
            let bound = core.read(|r| answer_bound_to(r.editor(), map, key))?;
            Ok(bound.map_or(KeyAnswer::Other(key), KeyAnswer::Answer))
        }
        other => Err(CmdError::user(format!("A question answered {other:?}"))),
    }
}

/// Agents, scripts and [`super::keys::ascii_of`] can supply a raw key.
pub(super) fn answer_bound_to(ed: &Editor, map: &str, key: Key) -> Option<Arc<str>> {
    let id = ed.reg.keymaps.id(map)?;
    for id in std::iter::once(id).chain(crate::keymap::map::ancestors(ed, id)) {
        let km = ed.reg.keymaps.get(id)?;
        match km.lookup(key) {
            Some(Binding::Command(call)) => return Some(Arc::clone(&call.name)),
            Some(_) => return None,
            None => {}
        }
    }
    None
}

pub fn answer(place: StaticPlace, name: &str, doc: &str) -> CommandDef {
    CommandDef::at(place, name, doc, Handler::Sync(buffer::answer_choice))
}

pub fn install_map(reg: &mut Registrar<'_>, map: &str) {
    super::inherit(reg, map, KEY_MAP);
}

pub fn install_map_over_shared(reg: &mut Registrar<'_>, map: &str) {
    super::inherit(reg, map, QUESTION_MAP);
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_map(reg, QUESTION_MAP);
    install_map_over_shared(reg, TRUST_MAP);
    install_map(reg, OFFER_MAP);
    let answers = [
        (
            YES,
            "In a question a key answers (such as `replace.query`'s): yes, for this one.",
        ),
        (
            NO,
            "In a question a key answers (such as `replace.query`'s): no, for this one; go on to the next.",
        ),
        (
            ALL,
            "In a question a key answers (such as `replace.query`'s): yes, for this one and all the rest.",
        ),
        (
            LAST,
            "In a question a key answers (such as `replace.query`'s): yes, for this one, then stop.",
        ),
        (
            STOP,
            "In a question a key answers (such as `replace.query`'s): stop, with no for the rest.",
        ),
    ];
    for (name, doc) in answers {
        let place = match name {
            YES | NO => StaticPlace::States(&[QUESTION_MAP, OFFER_MAP]),
            _ => StaticPlace::States(&[QUESTION_MAP]),
        };
        reg.command(answer(place, name, doc))?;
    }
    Ok(())
}
