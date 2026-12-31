// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Candidate motions use the in-buffer popup when no prompt session is active.

mod actions;
mod point;
mod things;

pub use actions::is_target_state;
pub(crate) use actions::target_states;
pub(crate) use things::{Targets, targets_at};

use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::{self, Either, LocalBoxFuture};

use ned_base::{PickerId, ViewId};
use ned_core::command::dispatch::run_nested;
use ned_core::command::invocation::InvokeOrigin;
use ned_core::command::{
    ArgValue, Args, CmdError, CmdResult, CommandDef, Handler, Invocation, StaticPlace, cancellable,
};
use ned_core::kill::{KillEntry, kill_new};
use ned_core::prompt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, Cx, Editor};
use ned_text::SelectionSet;

use crate::history;
use crate::session::{self, ActionRevision, Choice, WaitFor, Waiting, of_invocation, with_session};
use crate::source::Candidate;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Step {
    Next(usize),
    Previous(usize),
    First,
    Last,
    GroupNext,
    GroupPrevious,
    PageNext,
    PagePrevious,
}

impl Step {
    /// In a bottom-up list, moving up selects the next candidate.
    pub(crate) fn mirrored(self) -> Step {
        match self {
            Step::Next(n) => Step::Previous(n),
            Step::Previous(n) => Step::Next(n),
            Step::First => Step::Last,
            Step::Last => Step::First,
            Step::GroupNext => Step::GroupPrevious,
            Step::GroupPrevious => Step::GroupNext,
            Step::PageNext => Step::PagePrevious,
            Step::PagePrevious => Step::PageNext,
        }
    }
}

pub trait Navigable {
    /// Returns false when no completion UI is open.
    fn navigate(&self, cx: &mut Cx<'_>, view: ViewId, step: Step) -> bool;
}

struct Navigator(Rc<dyn Navigable>);

/// The directory feature supplies the same overwrite checks used by its listings.
pub struct ArchiveExtractor(
    pub fn(AsyncCx, Invocation, std::path::PathBuf) -> Option<LocalBoxFuture<'static, CmdResult>>,
);

pub fn set_navigable(reg: &mut Registrar<'_>, ui: Rc<dyn Navigable>) {
    reg.extension(Navigator(ui));
}

/// `None` represents the input above the first row. `Session::rotate` handles group steps.
pub(crate) fn target(
    step: Step,
    selected: Option<usize>,
    len: usize,
    page: usize,
    input_ok: bool,
) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let last = len - 1;
    let above_first = |k: usize| if input_ok { None } else { Some(k) };
    match (step, selected) {
        (Step::Next(n), None) => Some(n.saturating_sub(1).min(last)),
        (Step::Next(n), Some(k)) => Some((k + n).min(last)),
        (Step::Previous(_), None) => above_first(0),
        (Step::Previous(n), Some(k)) if n > k => above_first(0),
        (Step::Previous(n), Some(k)) => Some(k - n),
        (Step::First, Some(0)) => above_first(0),
        (Step::First, _) => Some(0),
        (Step::Last, _) => Some(last),
        (Step::PageNext, k) => Some(k.map_or(0, |k| k + page).min(last)),
        (Step::PagePrevious, None) => above_first(0),
        (Step::PagePrevious, Some(k)) => Some(k.saturating_sub(page)),
        (Step::GroupNext | Step::GroupPrevious, k) => k,
    }
}

fn navigate(cx: &mut Cx<'_>, inv: &Invocation, step: Step) -> CmdResult {
    let Some(id) = of_invocation(cx.editor(), inv) else {
        let ui = cx.editor().ext.get::<Navigator>().map(|n| Rc::clone(&n.0));
        return match ui {
            Some(ui) if ui.navigate(cx, inv.view, step) => Ok(()),
            _ => Err(session::no_session()),
        };
    };
    let groups = group_count(inv);
    with_session(cx, id, |cx, s| {
        let step = if s.shows_bottom_up(cx.editor()) {
            step.mirrored()
        } else {
            step
        };
        match step {
            Step::GroupNext => s.rotate(cx, groups, false),
            Step::GroupPrevious => s.rotate(cx, groups, true),
            _ => {
                let page = s.page(cx);
                let next = target(step, s.selected(), s.rows().len(), page, s.input_ok());
                s.select(cx, next);
            }
        }
    })
    .ok_or_else(session::no_session)
}

fn times(inv: &Invocation) -> usize {
    usize::try_from(inv.prefix.numeric().max(1)).unwrap_or(1)
}

/// A group motion rotates by the prefix argument, with 0 restoring the group order.
fn group_count(inv: &Invocation) -> isize {
    isize::try_from(inv.prefix.numeric()).unwrap_or(1)
}

/// Navigation and copy can use visible rows after a timeout. Actions recheck the returned revision.
async fn wait_for(
    core: &AsyncCx,
    inv: &Invocation,
    need: impl FnOnce(&session::Session) -> WaitFor,
) -> Result<Option<(PickerId, ActionRevision)>, CmdError> {
    let pending = core.update(|cx| {
        let id = of_invocation(cx.editor(), inv)?;
        with_session(cx, id, |cx, s| {
            s.follow_input(cx);
            ((id, s.action_revision()), s.when_answered(need(s)))
        })
    })?;
    let Some((expected, wait)) = pending else {
        return Ok(None);
    };
    if let Some(Waiting { answer, limit }) = wait {
        let answer = std::pin::pin!(cancellable(&inv.cancel, answer));
        if let Some(limit) = limit {
            let sleep = std::pin::pin!(core.sleep_until(core.services().clock.now() + limit));
            if let Either::Left((answered, _)) = future::select(answer, sleep).await {
                answered?.map_err(|_| CmdError::Cancelled)?;
            }
        } else {
            answer.await?.map_err(|_| CmdError::Cancelled)?;
        }
    }
    Ok(Some(expected))
}

fn after_answer(
    core: AsyncCx,
    inv: Invocation,
    f: fn(&mut Cx<'_>, &Invocation) -> CmdResult,
) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        wait_for(&core, &inv, |_| WaitFor::Rows).await?;
        core.update(|cx| f(cx, &inv))?
    })
}

fn next(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    after_answer(core, inv, |cx, inv| navigate(cx, inv, Step::Next(times(inv))))
}

fn previous(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    after_answer(core, inv, |cx, inv| navigate(cx, inv, Step::Previous(times(inv))))
}

fn first(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    after_answer(core, inv, |cx, inv| navigate(cx, inv, Step::First))
}

fn last(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    after_answer(core, inv, |cx, inv| navigate(cx, inv, Step::Last))
}

fn group_next(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    after_answer(core, inv, |cx, inv| navigate(cx, inv, Step::GroupNext))
}

fn group_previous(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    after_answer(core, inv, |cx, inv| navigate(cx, inv, Step::GroupPrevious))
}

fn page_next(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    after_answer(core, inv, |cx, inv| navigate(cx, inv, Step::PageNext))
}

fn page_previous(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    after_answer(core, inv, |cx, inv| navigate(cx, inv, Step::PagePrevious))
}

fn insert(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        // In a search, TAB rotates the visible groups without using a candidate.
        wait_for(&core, &inv, |s| {
            if s.is_async() {
                WaitFor::Rows
            } else {
                WaitFor::Selection
            }
        })
        .await?;
        core.update(|cx| insert_current(cx, &inv))?
    })
}

/// `completion.copy` remaps `edit.copy_region`, which still handles an active prompt region.
fn copy(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        wait_for(&core, &inv, |_| WaitFor::Rows).await?;
        let region = core.update(|cx| {
            cx.editor().flush(inv.buffer);
            cx.editor()
                .views
                .get(inv.view)
                .is_some_and(|v| v.sels.region.is_active())
        })?;
        if !region {
            return core.update(|cx| copy_current(cx, &inv))?;
        }
        let command = core
            .read(|r| r.editor().reg.commands.id("edit.copy_region"))?
            .ok_or_else(|| CmdError::user("No edit.copy_region"))?;
        run_nested(&core, &inv, command, inv.origin, None).await
    })
}

enum Accepted {
    /// The prompt can stay open, for example after expanding a group.
    Done,
    Input,
    Refused,
}

pub(crate) fn submit_input(
    core: AsyncCx,
    inv: Invocation,
    alternate: bool,
) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (expected, wait) = core.update(|cx| {
            let id = of_invocation(cx.editor(), &inv).ok_or_else(session::no_session)?;
            with_session(cx, id, |cx, s| {
                s.follow_input(cx);
                let revision = s
                    .clicked
                    .take()
                    .filter(|_| inv.origin == InvokeOrigin::Mouse)
                    .unwrap_or_else(|| s.action_revision());
                let wait = s.when_selectable(&revision);
                ((id, revision), wait)
            })
            .ok_or_else(session::no_session)
        })??;
        if let Some(wait) = wait {
            cancellable(&inv.cancel, wait)
                .await?
                .map_err(|_| CmdError::Cancelled)?;
        }
        match core.update(|cx| accept_current(cx, &inv, expected, alternate))?? {
            Accepted::Done => Ok(()),
            Accepted::Refused => {
                core.update(|cx| cx.editor().message("[Match required]"))?;
                Ok(())
            }
            Accepted::Input => {
                let submit = core
                    .read(|r| r.editor().reg.commands.id("prompt.submit"))?
                    .ok_or_else(|| CmdError::user("No prompt.submit"))?;
                run_nested(&core, &inv, submit, inv.origin, None).await
            }
        }
    })
}

enum Current {
    Answers(Box<Candidate>, ArgValue, String, ned_base::PromptId),
    ShowedMore,
    /// A remote method such as `/wsl:` needs a host before it can name a file.
    /// Also used when the input changed or the search is still pending.
    Completed,
    Input,
    Refused,
}

fn accept_current(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    (id, revision): (PickerId, ActionRevision),
    alternate: bool,
) -> Result<Accepted, CmdError> {
    if of_invocation(cx.editor(), inv) != Some(id) {
        return Ok(Accepted::Done);
    }
    let outcome = with_session(cx, id, |cx, s| {
        s.follow_input(cx);
        if !s.can_accept(&revision) || prompt::buffer::refuse_unread(cx, s.prompt()) || s.reveal_choices(cx) {
            return Ok(Current::Completed);
        }
        if let Some(action) = &s.spec().alternate_accept {
            action.set(alternate);
        } else if alternate {
            return Err(CmdError::user("This picker has no alternate accept action"));
        }
        let candidate = if s.stale_rows().is_some() {
            None
        } else {
            s.current().or_else(|| s.initial_default())
        };
        if s.submits_input(cx.editor(), candidate) {
            return Ok(Current::Input);
        }
        let Some(candidate) = candidate else {
            return Ok(if s.input_decides() {
                Current::Input
            } else {
                Current::Refused
            });
        };
        let Some(candidate) = s.resolved(cx.reader().editor(), candidate) else {
            // Let the user see what replaced the missing location before choosing again.
            if s.spec().refresh.is_none() {
                return Ok(Current::Refused);
            }
            s.refresh_rows(cx)?;
            return Ok(Current::Completed);
        };
        if s.show_more(cx, &candidate) {
            return Ok(Current::ShowedMore);
        }
        let answered = s.answer_for(cx.editor(), Some(&candidate));
        if let Some((_, text)) = &answered
            && matches!(s.category(), crate::source::Category::File)
            && crate::pickers::hosts::awaits_host(text)
        {
            return Ok(match prompt::buffer::set_input(cx, s.prompt(), text) {
                Ok(()) => Current::Completed,
                Err(_) => Current::Input,
            });
        }
        s.set_accepting();
        Ok(answered.map_or(Current::Input, |(value, text)| {
            Current::Answers(Box::new(s.file_choice(candidate)), value, text, s.prompt())
        }))
    })
    .ok_or_else(session::no_session)??;
    let (candidate, value, text, prompt) = match outcome {
        Current::Answers(candidate, value, text, prompt) => (*candidate, value, text, prompt),
        Current::ShowedMore | Current::Completed => return Ok(Accepted::Done),
        Current::Input => return Ok(Accepted::Input),
        Current::Refused => return Ok(Accepted::Refused),
    };
    finish(cx, id, prompt, Choice::Candidate(candidate), value, &text);
    Ok(Accepted::Done)
}

/// Set the prompt text before acceptance so search history gets the query and filter.
pub(crate) fn finish(
    cx: &mut Cx<'_>,
    id: ned_base::PickerId,
    prompt: ned_base::PromptId,
    choice: Choice,
    value: ArgValue,
    text: &str,
) {
    let file = matches!(value, ArgValue::Path(_));
    let store = cx.services().store.clone();
    let typed = prompt::buffer::input(cx.editor(), prompt).unwrap_or_default();
    let (key, own_history, recorded) = with_session(cx, id, |cx, s| {
        history::remember(&store, s.spec().source.as_ref(), text, file);
        let recorded = s.recorded_input(&typed, text);
        // Search history already has the input. Avoid recording it twice.
        let own = if s.record_search(cx, &recorded) {
            None
        } else {
            s.own_history().cloned()
        };
        (s.pick_key().cloned(), own, recorded)
    })
    .unwrap_or_else(|| (None, None, text.to_owned()));
    if let Err(err) = prompt::buffer::set_input(cx, prompt, &recorded) {
        tracing::warn!(target: "ned_complete", "a session cannot show its choice: {err}");
    }
    if let Some(name) = own_history {
        store.history_add(&name, ned_store::HistoryValue::now(&recorded));
    }
    if let Some(key) = key {
        session::sessions(cx.editor()).record_answer(key, choice.clone());
    }
    prompt::buffer::accept(cx, prompt, value);
}

/// Directory preselection lets repeated insertion descend through the selected directory.
fn insert_current(cx: &mut Cx<'_>, inv: &Invocation) -> CmdResult {
    let id = of_invocation(cx.editor(), inv).ok_or_else(session::no_session)?;
    let mut stale = None;
    let found = with_session(cx, id, |cx, s| {
        if s.is_async() {
            s.rotate(cx, 1, false);
            return None;
        }
        if let Some(why) = s.stale_rows() {
            stale = Some(Arc::clone(why));
            return None;
        }
        let candidate = s.insertion_candidate().cloned()?;
        let (_, text) = s.answer_for(cx.editor(), Some(&candidate))?;
        let file = matches!(s.category(), crate::source::Category::File);
        history::remember(&cx.services().store, s.spec().source.as_ref(), &text, file);
        Some((s.prompt(), text))
    })
    .flatten();
    if let Some(why) = stale {
        cx.editor().message(format!("error: {why}"));
        return Ok(());
    }
    let Some((prompt, text)) = found else {
        return Ok(());
    };
    prompt::buffer::set_input(cx, prompt, &text).map_err(|err| CmdError::user(err.to_string()))
}

fn copy_current(cx: &mut Cx<'_>, inv: &Invocation) -> CmdResult {
    let id = of_invocation(cx.editor(), inv).ok_or_else(session::no_session)?;
    let text = with_session(cx, id, |cx, s| {
        s.follow_input(cx);
        let candidate = s
            .current()
            .filter(|_| s.rows_current() && s.stale_rows().is_none());
        s.input_for(candidate)
    })
    .ok_or_else(session::no_session)?;
    if !text.is_empty() {
        kill_new(cx, KillEntry::text(Arc::from(text)));
    }
    Ok(())
}

fn layout_toggle(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    let id = of_invocation(cx.editor(), inv).ok_or_else(session::no_session)?;
    with_session(cx, id, |cx, s| s.toggle_layout(cx)).ok_or_else(session::no_session)
}

fn input_start(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    let ed = cx.editor();
    let prompt = session::prompt_of(ed, inv).ok_or_else(|| CmdError::user("Not in a prompt"))?;
    let view = ed
        .prompts
        .get(prompt)
        .map(|p| p.view)
        .ok_or_else(|| CmdError::user("Not in a prompt"))?;
    let start = prompt::buffer::input_start(ed, view).unwrap_or(0);
    if let Some(v) = ed.views.get_mut(view) {
        v.sels = SelectionSet::new(start);
    }
    Ok(())
}

fn line_or_history(core: AsyncCx, inv: Invocation, older: bool) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let edge = core.read(|r| at_edge_line(r.editor(), &inv, older))?;
        let name = match (edge, older) {
            (true, false) => "prompt.history_next",
            (true, true) => "prompt.history_previous",
            (false, false) => "move.down",
            (false, true) => "move.up",
        };
        let command = core
            .read(|r| r.editor().reg.commands.id(name))?
            .ok_or_else(|| CmdError::user(format!("No {name}")))?;
        run_nested(&core, &inv, command, inv.origin, None).await
    })
}

fn at_edge_line(ed: &Editor, inv: &Invocation, older: bool) -> bool {
    let Some(view) = ed.views.get(inv.view) else {
        return true;
    };
    let Some(b) = ed.buffers.get(view.buffer) else {
        return true;
    };
    let text = b.text();
    let line = text.line_of(view.sels.primary().head.min(text.len()));
    if older {
        line == 0
    } else {
        line + 1 >= text.line_count()
    }
}

fn next_line_or_history(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    line_or_history(core, inv, false)
}

fn previous_line_or_history(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    line_or_history(core, inv, true)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    point::install(reg)?;
    actions::install(reg)?;
    let commands: [(&str, StaticPlace, &str, Handler); 15] = [
        (
            "completion.next",
            StaticPlace::States(&["completion-popup", "picker"]),
            "In a picker or the completion popup (`complete.at_point`): select the next candidate.",
            Handler::Async(next),
        ),
        (
            "completion.previous",
            StaticPlace::States(&["completion-popup", "picker"]),
            "In a picker or the completion popup (`complete.at_point`): select the previous candidate; above \
             the first, the input.",
            Handler::Async(previous),
        ),
        (
            "completion.first",
            StaticPlace::States(&["completion-popup", "picker"]),
            "In a picker or the completion popup (`complete.at_point`): select the first candidate; on it, \
             the input.",
            Handler::Async(first),
        ),
        (
            "completion.last",
            StaticPlace::States(&["completion-popup", "picker"]),
            "In a picker or the completion popup (`complete.at_point`): select the last candidate.",
            Handler::Async(last),
        ),
        (
            "completion.group_next",
            StaticPlace::States(&["picker"]),
            "In a picker (such as `\\[command.execute]`): bring the next group to the top, its first candidate selected; a \
             prefix 0 restores the order.",
            Handler::Async(group_next),
        ),
        (
            "completion.group_previous",
            StaticPlace::States(&["picker"]),
            "In a picker (such as `\\[command.execute]`): bring the previous group to the top, its first candidate selected; \
             a prefix 0 restores the order.",
            Handler::Async(group_previous),
        ),
        (
            "completion.page_next",
            StaticPlace::States(&["completion-popup", "picker"]),
            "In a picker or the completion popup (`complete.at_point`): select the candidate a page down.",
            Handler::Async(page_next),
        ),
        (
            "completion.page_previous",
            StaticPlace::States(&["completion-popup", "picker"]),
            "In a picker or the completion popup (`complete.at_point`): select the candidate a page up.",
            Handler::Async(page_previous),
        ),
        (
            "completion.insert",
            StaticPlace::States(&["picker"]),
            "In a picker (such as `\\[command.execute]`): replace the input with the current candidate, or the first while \
             the input is selected.",
            Handler::Async(insert),
        ),
        (
            "completion.copy",
            StaticPlace::States(&["picker"]),
            "In a picker (such as `\\[command.execute]`): copy the region, else the current candidate or the input, to the \
             kill ring.",
            Handler::Async(copy),
        ),
        (
            "prompt.submit_input",
            StaticPlace::States(&["picker"]),
            "In a picker (such as `\\[command.execute]`): answer with the current candidate; without one, with the input.",
            Handler::Async(|core, inv, _| submit_input(core, inv, false)),
        ),
        (
            "prompt.layout_toggle",
            StaticPlace::States(&["picker"]),
            "In a picker (such as `\\[command.execute]`): show this prompt's candidates in the `list` layout, or back.",
            Handler::Sync(layout_toggle),
        ),
        (
            "prompt.input_start",
            StaticPlace::States(&["prompt"]),
            "In a prompt (such as `\\[command.execute]`): move to the start of the prompt's input.",
            Handler::Sync(input_start),
        ),
        (
            "prompt.next_line_or_history",
            StaticPlace::States(&["prompt"]),
            "In a prompt (such as `\\[command.execute]`): move a line down in the prompt; on its last line, to the next \
             history entry.",
            Handler::Async(next_line_or_history),
        ),
        (
            "prompt.previous_line_or_history",
            StaticPlace::States(&["prompt"]),
            "In a prompt (such as `\\[command.execute]`): move a line up in the prompt; on its first line, to the previous \
             history entry.",
            Handler::Async(previous_line_or_history),
        ),
    ];
    for (name, place, doc, handler) in commands {
        reg.command(CommandDef::at(place, name, doc, handler))?;
    }
    Ok(())
}
