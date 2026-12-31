// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Input held while an agent starts.
//! Closing a startup dialog restarts the timeout. A deadline never authorizes input.
//! After startup, a prompt still owns the queue from paste through submission, even if its
//! caller stops waiting.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::{CancelToken, Prio, SessionId, TimerId};
use ned_core::command::args::cancellable;
use ned_core::command::dispatch::invoked_by;
use ned_core::command::{Invocation, InvokeOrigin};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::runtime::waits::{self, Ended, EntryGuard, Wait, WaitId};
use ned_core::value::{Callback, Value};
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_display::{CellFlags, KeySeq, TermRows, TermSource};
use ned_term::{manager, record::TerminalShared};
use ned_vt::TerminalBackend;
use rustc_hash::FxHashMap;
use tokio::sync::oneshot;

use crate::api::{self, AgentError, READY_TIMEOUT, SUBMIT_DELAY, Source};
use crate::context::Paste;
use crate::session::{AgentState, StateSource};
use crate::{detect, hub, list};

pub const QUIET: Duration = Duration::from_millis(400);

pub const ECHO_TIMEOUT: Duration = Duration::from_secs(2);

const ECHO_POLL: Duration = Duration::from_millis(50);

pub const SUBMIT_TIMEOUT: Duration = Duration::from_secs(3);

const PROBE_CHARS: usize = 16;

/// Claude and Codex replace long pastes with placeholders starting with `[Pasted`.
const PASTED: &str = "[pasted";

pub(crate) enum Input {
    Context(Paste),
    /// The first write commits the prompt. A discard before then cancels only this input.
    Prompt(Arc<str>, CancelToken),
    /// Waits for readiness and for earlier inputs to finish, without sending text.
    Ready,
}

pub(crate) enum Delivery {
    /// The state and turn immediately before Enter.
    Submitted { state: AgentState, turn: u64 },
    /// A startup submission already saw the turn, or the input needed no Enter.
    Observed(AgentState),
}

pub(crate) type Delivered = Result<Delivery, AgentError>;

struct Held {
    input: Input,
    done: oneshot::Sender<Delivered>,
    /// The ticket of a send's context, whose waiter hears the outcome instead.
    ticket: Option<TicketId>,
}

/// Ticket ids increase and are never reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TicketId(u64);

struct Ticket {
    agent: SessionId,
    notice: Arc<str>,
    /// Once the first write begins, cancellation can only end the wait.
    delivering: bool,
    waiter: Option<Waiter>,
}

struct Waiter {
    entry: WaitId,
    reply: oneshot::Sender<Result<(), CmdError>>,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Launching,
    Starting,
    #[default]
    Running,
}

#[derive(Default)]
struct Gate {
    phase: Phase,
    /// Ordinary typing follows startup context and waits between a prompt's paste and Enter.
    typing: Option<manager::Writes>,
    /// The startup paste commits independently of its automatic Enter.
    enter: Option<CancelToken>,
    queue: VecDeque<Held>,
    delivering: bool,
    /// The readiness deadline, or `None` while the agent shows a blocker.
    until: Option<Instant>,
    /// Resumes terminal scans at the deadline even if the agent stays silent.
    timer: Option<TimerId>,
    resume_scans: Option<oneshot::Sender<()>>,
}

#[derive(Default)]
struct Gates {
    open: FxHashMap<SessionId, Gate>,
    /// Keys typed before a dialog must wait for the input to return.
    drafts: FxHashMap<SessionId, (manager::Writes, u64)>,
    last_ticket: u64,
    tickets: BTreeMap<TicketId, Ticket>,
}

fn gate(ed: &Editor, id: SessionId) -> Option<&Gate> {
    ed.ext.get::<Gates>()?.open.get(&id)
}

fn gate_mut(ed: &mut Editor, id: SessionId) -> Option<&mut Gate> {
    ed.ext.get_mut::<Gates>()?.open.get_mut(&id)
}

fn ticket_mut(ed: &mut Editor, id: TicketId) -> Option<&mut Ticket> {
    ed.ext.get_mut::<Gates>()?.tickets.get_mut(&id)
}

fn with_typing<T: Default>(
    ed: &mut Editor,
    id: SessionId,
    f: impl FnOnce(&manager::Writes, &mut Editor) -> T,
) -> T {
    let Some(typing) = gate_mut(ed, id).and_then(|g| g.typing.take()) else {
        return T::default();
    };
    let result = f(&typing, ed);
    if let Some(gate) = gate_mut(ed, id) {
        gate.typing = Some(typing);
    }
    result
}

pub(crate) fn open(cx: &mut Cx<'_>, id: SessionId) {
    let ed = cx.editor();
    let Some(b) = hub::surface_of(ed, id).and_then(|s| s.buffer()) else {
        return;
    };
    ed.ext.get_or_default::<Gates>().open.insert(
        id,
        Gate {
            phase: Phase::Launching,
            ..Gate::default()
        },
    );
    if manager::terminal(ed, b).is_some() {
        started(cx, id, b);
    } else {
        cx.spawn(TaskScope::Detached, "agents.launch", move |core| {
            Box::pin(async move {
                if manager::started(&core, b).await.is_ok() {
                    let _ = core.update(|cx| started(cx, id, b));
                }
            })
        });
    }
}

/// Project trust can postpone creation of the terminal until after the
/// command has queued its selection. Cancellation kills the reserved buffer.
fn started(cx: &mut Cx<'_>, id: SessionId, b: ned_base::BufferId) {
    let ed = cx.editor();
    if gate(ed, id).is_none_or(|g| g.phase != Phase::Launching) || manager::terminal(ed, b).is_none() {
        return;
    }
    let scans = ned_term::links::defer_scans(ed, b);
    if let Some(gate) = gate_mut(ed, id) {
        gate.phase = Phase::Starting;
        gate.resume_scans = scans;
    }
    arm(cx, id);
    pump(cx, id);
    detect::watch(cx, b, Some(id));
}

fn arm(cx: &mut Cx<'_>, id: SessionId) {
    let until = cx.services().clock.now() + READY_TIMEOUT;
    let fire = Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
        expired(cx.editor(), id);
        Ok(Value::Nil)
    }));
    let ed = cx.editor();
    let Some(previous) = gate_mut(ed, id).map(|g| g.timer.take()) else {
        return;
    };
    if let Some(timer) = previous {
        ed.timers.cancel(timer);
    }
    let timer = ed.timers.add(until, None, fire);
    if let Some(gate) = gate_mut(ed, id) {
        gate.until = Some(until);
        gate.timer = Some(timer);
    }
}

/// A silent agent still needs its gate. Only the wait for terminal scans ends here.
fn expired(ed: &mut Editor, id: SessionId) {
    let Some(gate) = gate_mut(ed, id) else {
        return;
    };
    gate.timer = None;
    gate.resume_scans = None;
}

fn remove(ed: &mut Editor, id: SessionId) -> Option<Gate> {
    let mut gate = ed.ext.get_mut::<Gates>()?.open.remove(&id)?;
    if let Some(timer) = gate.timer {
        ed.timers.cancel(timer);
    }
    if let Some(typing) = gate.typing.take() {
        typing.end(ed);
    }
    Some(gate)
}

pub(crate) fn ended(cx: &mut Cx<'_>, id: SessionId, label: &str) {
    if let Some(gates) = cx.editor().ext.get_mut::<Gates>() {
        gates.drafts.remove(&id);
    }
    with_typing(cx.editor(), id, manager::Writes::leave_draft);
    let Some(gate) = remove(cx.editor(), id) else {
        return;
    };
    for held in gate.queue {
        finish(cx, label, held, Err(AgentError::NotRunning));
    }
    // The delivery task still holds this one's input. It finds the ticket gone.
    for ticket in tickets_of(cx.editor(), id) {
        if let Some(err) = conclude(cx, label, ticket, Err(AgentError::NotRunning)) {
            cx.editor().message_literal(context_failed(label, &err));
        }
    }
}

fn tickets_of(ed: &Editor, id: SessionId) -> Vec<TicketId> {
    let tickets = ed.ext.get::<Gates>().into_iter().flat_map(|g| &g.tickets);
    tickets
        .filter(|(_, t)| t.agent == id)
        .map(|(id, _)| *id)
        .collect()
}

pub(crate) fn settled(cx: &mut Cx<'_>, id: SessionId) {
    let ed = cx.editor();
    let Some(g) = gate(ed, id) else { return };
    let (phase, delivering, until) = (g.phase, g.delivering, g.until);
    let blocked = hub::state_of(ed, id) == Some(AgentState::Blocked);
    with_typing(ed, id, |typing, ed| typing.answering(ed, blocked));
    if phase != Phase::Starting {
        return;
    }
    if blocked {
        if let Some(timer) = gate_mut(ed, id).and_then(|g| {
            g.until = None;
            g.timer.take()
        }) {
            ed.timers.cancel(timer);
        }
        return;
    }
    if !delivering && takes_input(ed, id) {
        remove(ed, id);
    } else if until.is_none() {
        arm(cx, id);
    }
}

/// A turn already in progress proves the agent accepted input.
/// An idle screen alone can be misleading. Look for the prompt or another source.
fn takes_input(ed: &Editor, id: SessionId) -> bool {
    let Some((state, source)) = hub::state_and_source(ed, id) else {
        return false;
    };
    match state {
        AgentState::Working => true,
        AgentState::Idle | AgentState::Done | AgentState::Error => {
            source.is_some_and(|s| s != StateSource::Screen)
                || hub::surface_of(ed, id)
                    .and_then(|s| s.buffer())
                    .is_some_and(|b| detect::idle_in_sight(ed, b))
        }
        AgentState::Blocked | AgentState::Unknown => false,
    }
}

enum Stand {
    Takes(AgentState),
    /// The project trust question still owns the terminal.
    Launching(ned_base::BufferId),
    Blocked,
    /// Check for stable input. The deadline applies only to queued input.
    Fallback(Option<Instant>),
}

fn stand(ed: &Editor, id: SessionId) -> Option<Stand> {
    let (state, source) = hub::state_and_source(ed, id)?;
    if source == Some(StateSource::Process) {
        return None;
    }
    let Some(gate) = gate(ed, id) else {
        return Some(Stand::Takes(state));
    };
    Some(match state {
        _ if gate.phase == Phase::Running => Stand::Takes(state),
        _ if gate.phase == Phase::Launching => Stand::Launching(hub::surface_of(ed, id)?.buffer()?),
        AgentState::Blocked => Stand::Blocked,
        _ if takes_input(ed, id) => Stand::Takes(state),
        _ => Stand::Fallback(gate.until),
    })
}

pub fn starting(ed: &Editor, id: SessionId) -> bool {
    gate(ed, id).is_some_and(|g| g.phase != Phase::Running)
}

fn user_input(ed: &Editor, id: SessionId) -> Option<Arc<TerminalShared>> {
    let b = hub::surface_of(ed, id)?.buffer()?;
    manager::terminal(ed, b).filter(|terminal| terminal.user_text())
}

pub(crate) fn deferred(ed: &Editor, id: SessionId) -> bool {
    ed.ext.get::<Gates>().is_some_and(|g| g.drafts.contains_key(&id))
}

fn defer_draft(cx: &mut Cx<'_>, id: SessionId) {
    let ed = cx.editor();
    if let Some(b) = hub::surface_of(ed, id).and_then(|s| s.buffer())
        && let Some(term) = manager::terminal(ed, b)
        && let Some(typing) = gate_mut(ed, id).and_then(|g| g.typing.take())
    {
        typing.leave_draft(ed);
        typing.answering(ed, true);
        let drafts = &mut ed.ext.get_or_default::<Gates>().drafts;
        drafts.insert(id, (typing, term.content_seq()));
        detect::recheck(cx, b);
    }
}

pub(crate) fn resume_draft(ed: &mut Editor, id: SessionId, term: &TerminalShared) {
    if hub::state_of(ed, id) != Some(AgentState::Blocked)
        && let Some((typing, before)) = ed.ext.get_mut::<Gates>().and_then(|g| g.drafts.remove(&id))
    {
        // Enter may have answered the dialog. The pasted prompt still belongs to the terminal.
        term.note_user_text(before);
        typing.end(ed);
    }
}

/// Checking the foreground or a possibly erased draft needs a worker even after startup.
pub(crate) fn queues_context(ed: &Editor, id: SessionId) -> bool {
    gate(ed, id).is_some() || detect::detected_terminal(ed, id).is_some() || user_input(ed, id).is_some()
}

/// If the receiver is dropped, prompt and context failures go to the echo area.
pub(crate) fn hold(cx: &mut Cx<'_>, id: SessionId, input: Input) -> Option<oneshot::Receiver<Delivered>> {
    let ed = cx.editor();
    if matches!(input, Input::Prompt(..)) || (matches!(input, Input::Context(_)) && queues_context(ed, id)) {
        ed.ext.get_or_default::<Gates>().open.entry(id).or_default();
    }
    queue(cx, id, input, None)
}

/// Cancel by token too. The delivery task may already have dequeued the prompt.
pub(crate) fn discard(ed: &mut Editor, id: SessionId, cancel: &CancelToken) -> bool {
    cancel.cancel();
    if !cancel.is_cancelled() {
        return false;
    }
    if let Some(gate) = gate_mut(ed, id) {
        gate.queue
            .retain(|held| !matches!(&held.input, Input::Prompt(_, token) if token.same(cancel)));
    }
    true
}

pub(crate) fn hold_context(
    cx: &mut Cx<'_>,
    id: SessionId,
    paste: Paste,
    notice: Arc<str>,
) -> Option<TicketId> {
    gate(cx.editor(), id)?;
    cx.editor().message_literal(Arc::clone(&notice));
    let gates = cx.editor().ext.get_or_default::<Gates>();
    gates.last_ticket += 1;
    let ticket = TicketId(gates.last_ticket);
    gates.tickets.insert(
        ticket,
        Ticket {
            agent: id,
            notice,
            delivering: false,
            waiter: None,
        },
    );
    queue(cx, id, Input::Context(paste), Some(ticket))?;
    Some(ticket)
}

fn queue(
    cx: &mut Cx<'_>,
    id: SessionId,
    input: Input,
    ticket: Option<TicketId>,
) -> Option<oneshot::Receiver<Delivered>> {
    let gate = gate_mut(cx.editor(), id)?;
    let (done, outcome) = oneshot::channel();
    gate.queue.push_back(Held { input, done, ticket });
    pump(cx, id);
    Some(outcome)
}

pub(crate) type Outcome = oneshot::Receiver<Result<(), CmdError>>;

/// Call last in the turn that queued the context. The ticket owns the notice and key even
/// after the caller stops waiting. Only a script holds a guard that withdraws on cancellation.
pub(crate) fn watch(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    ticket: TicketId,
    key: Option<KeySeq>,
) -> Option<(Outcome, Option<EntryGuard>)> {
    let text = ticket_mut(cx.editor(), ticket)?.notice.to_string();
    let entry = waits::push(
        cx,
        Wait {
            frame: Some(inv.frame),
            source: "agents",
            text: Some(text),
            key,
            ended: Rc::new(move |cx, why| wait_ended(cx, ticket, why)),
        },
    );
    let (reply, outcome) = oneshot::channel();
    ticket_mut(cx.editor(), ticket)?.waiter = Some(Waiter { entry, reply });
    // The keys typed meanwhile go on, and a quit of theirs does not count as this command's.
    cx.gate().background(inv.id);
    let guard =
        invoked_by(cx, inv, InvokeOrigin::Lua).then(|| EntryGuard::new(cx, move |cx| withdraw(cx, ticket)));
    Some((outcome, guard))
}

/// A context wait already owns the terminal's cancel key for this startup.
pub(crate) fn watch_prompt(cx: &mut Cx<'_>, inv: &Invocation, id: SessionId) -> Option<WaitId> {
    let ed = cx.editor();
    let tickets = &ed.ext.get::<Gates>()?.tickets;
    if !starting(ed, id) || tickets.values().any(|t| t.agent == id && t.waiter.is_some()) {
        return None;
    }
    let wait = Wait {
        frame: Some(inv.frame),
        source: "composer.send",
        text: None,
        key: None,
        ended: Rc::new(move |cx, _| take_back(cx, id)),
    };
    Some(waits::push(cx, wait))
}

/// A startup dialog can need Escape even when there is no pending send.
pub(crate) fn take_back(cx: &mut Cx<'_>, id: SessionId) -> bool {
    let ed = cx.editor();
    let mut stopped = crate::composer::withdraw(ed, id);
    if let Some(enter) = gate_mut(ed, id).and_then(|g| g.enter.take()) {
        enter.cancel();
        stopped |= enter.is_cancelled();
    }
    stopped |= with_typing(ed, id, manager::Writes::leave_draft);
    for ticket in tickets_of(ed, id) {
        stopped |= ticket_mut(cx.editor(), ticket).is_some_and(|t| !t.delivering);
        withdraw(cx, ticket);
    }
    stopped
}

fn wait_ended(cx: &mut Cx<'_>, ticket: TicketId, why: Ended) -> bool {
    let Some(waited) = ticket_mut(cx.editor(), ticket) else {
        return false;
    };
    let agent = waited.agent;
    let pending = !waited.delivering;
    let Some(waiter) = waited.waiter.take() else {
        return false;
    };
    let stopped = if why == Ended::TakenBack {
        take_back(cx, agent)
    } else {
        if pending {
            withdraw(cx, ticket);
        }
        true
    };
    let _ = waiter.reply.send(match why {
        Ended::TakenBack if pending => Err(CmdError::Cancelled),
        // The paste began and still needs to finish.
        Ended::TakenBack => Ok(()),
        Ended::Restarting if pending => Err(CmdError::Reported(
            "The editor restarted before the agent started; the context was not sent".into(),
        )),
        Ended::Restarting | Ended::Exiting => Err(CmdError::Reported("The editor is exiting".into())),
    });
    stopped
}

/// Drop queued Enters to leave the question as a draft. Hold typing until the gate is gone
/// so a later prompt cannot submit that draft.
pub(crate) fn withdraw(cx: &mut Cx<'_>, ticket: TicketId) {
    let ed = cx.editor();
    let Some(gates) = ed.ext.get_mut::<Gates>() else {
        return;
    };
    let Entry::Occupied(entry) = gates.tickets.entry(ticket) else {
        return;
    };
    let agent = entry.get().agent;
    let taken = (!entry.get().delivering).then(|| entry.remove());
    with_typing(ed, agent, manager::Writes::leave_draft);
    let Some(Ticket { waiter, notice, .. }) = taken else {
        return;
    };
    ed.clear_echo_if(&notice);
    if let Some(gate) = gate_mut(ed, agent) {
        // The delivery task may hold it already. It finds the ticket gone.
        gate.queue.retain(|held| held.ticket != Some(ticket));
    }
    if let Some(waiter) = waiter {
        waits::leave(cx, waiter.entry);
        let _ = waiter.reply.send(Err(CmdError::Cancelled));
    }
}

fn conclude(
    cx: &mut Cx<'_>,
    label: &str,
    ticket: TicketId,
    outcome: Result<(), AgentError>,
) -> Option<AgentError> {
    let gates = cx.editor().ext.get_mut::<Gates>()?;
    let Ticket { waiter, notice, .. } = gates.tickets.remove(&ticket)?;
    cx.editor().clear_echo_if(&notice);
    let Some(waiter) = waiter else {
        return outcome.err();
    };
    waits::leave(cx, waiter.entry);
    let reply = outcome
        .clone()
        .map_err(|err| CmdError::UserLiteral(context_failed(label, &err).into()));
    waiter.reply.send(reply).err().and(outcome.err())
}

fn pump(cx: &mut Cx<'_>, id: SessionId) {
    let ed = cx.editor();
    let Some(gate) = gate_mut(ed, id) else { return };
    if gate.phase == Phase::Launching || gate.queue.is_empty() {
        return;
    }
    // Keys typed during the screen read belong after the context.
    let reserve = gate.queue.iter().any(|h| matches!(h.input, Input::Context(_)));
    let spawn = !std::mem::replace(&mut gate.delivering, true);
    // A fresh request after a silent startup gets its own wait.
    let retry = spawn && gate.timer.is_none() && gate.until.is_some();
    if reserve {
        hold_typing(ed, id);
    }
    if retry {
        arm(cx, id);
    }
    if spawn {
        cx.spawn(TaskScope::Detached, "agents.first_prompt", move |core| {
            Box::pin(async move { deliver(core, id).await })
        });
    }
}

fn hold_typing(ed: &mut Editor, id: SessionId) {
    if gate(ed, id).is_some_and(|g| g.typing.is_none())
        && !deferred(ed, id)
        && let Some(b) = hub::surface_of(ed, id).and_then(|s| s.buffer())
    {
        let typing = manager::Writes::hold_typing(ed, b);
        if let Some(typing) = &typing
            && hub::state_of(ed, id) == Some(AgentState::Blocked)
        {
            typing.answering(ed, true);
        }
        if let Some(gate) = gate_mut(ed, id) {
            gate.typing = typing;
        }
    }
}

pub async fn ready(core: &AsyncCx, id: SessionId) -> Result<(), AgentError> {
    match core.update(|cx| hold(cx, id, Input::Ready))? {
        Some(outcome) => outcome.await.unwrap_or(Err(AgentError::NotRunning)).map(drop),
        None => core
            .read(|r| stand(r.editor(), id))?
            .map(drop)
            .ok_or(AgentError::NotRunning),
    }
}

pub async fn shows_input(core: &AsyncCx, id: SessionId) -> Result<bool, AgentError> {
    // Wait for earlier input, but a startup timeout belongs to that input.
    if core.read(|r| gate(r.editor(), id).is_some_and(|g| g.typing.is_some()))? {
        return match ready(core, id).await {
            Ok(()) => Ok(true),
            Err(AgentError::Timeout) => Ok(false),
            Err(err) => Err(err),
        };
    }
    match core
        .read(|r| stand(r.editor(), id))?
        .ok_or(AgentError::NotRunning)?
    {
        Stand::Takes(_) => Ok(true),
        Stand::Launching(b) => {
            manager::started(core, b).await?;
            core.update(|cx| started(cx, id, b))?;
            Ok(false)
        }
        Stand::Fallback(_) => Ok(input_drawn(core, id).await?.is_some()),
        Stand::Blocked => Ok(false),
    }
}

pub(crate) fn announce_wait(cx: &mut Cx<'_>, id: SessionId) {
    let label = hub::name_of(cx.editor(), id).unwrap_or_default();
    cx.editor()
        .message_literal(format!("→ {label}: waiting for the agent to start"));
}

async fn deliver(core: AsyncCx, id: SessionId) {
    let mut label = core
        .read(|r| hub::name_of(r.editor(), id))
        .ok()
        .flatten()
        .unwrap_or_default();
    let mut state_before = take_input(&core, id).await;
    let mut ready = state_before.is_ok();
    let startup = core.read(|r| starting(r.editor(), id)).unwrap_or(false);
    while let Ok(Some(mut held)) = core.update(|cx| next(cx.editor(), id, ready)) {
        let delivered = match &state_before {
            Ok(state) => {
                if let Input::Prompt(_, cancel) = &held.input {
                    let cancel = cancel.clone();
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => continue,
                        result = put(&core, id, &mut held, *state, startup) => result,
                    }
                } else {
                    put(&core, id, &mut held, *state, startup).await
                }
            }
            Err(err) => Err(err.clone()),
        };
        // A timeout belongs to the withdrawn input. Recheck readiness for the next one.
        if core.read(|r| gone(r.editor(), held.ticket)).unwrap_or(true) {
            state_before = take_input(&core, id).await;
            ready = state_before.is_ok();
            continue;
        }
        if let Ok(Some(renamed)) = core.read(|r| hub::name_of(r.editor(), id)) {
            label = renamed;
        }
        // A following question or readiness barrier depends on the preceding
        // paste. Never submit the rest of a failed batch on its own.
        state_before = match &delivered {
            Err(err) => Err(err.clone()),
            Ok(_) => core
                .read(|r| hub::state_of(r.editor(), id))
                .ok()
                .flatten()
                .ok_or(AgentError::NotRunning),
        };
        let _ = core.update(|cx| {
            if delivered.is_err()
                && let Some(typing) = gate_mut(cx.editor(), id).and_then(|g| g.typing.take())
            {
                typing.leave_draft(cx.editor());
                typing.end(cx.editor());
            }
            finish(cx, &label, held, delivered);
        });
    }
}

fn finish(cx: &mut Cx<'_>, label: &str, held: Held, outcome: Delivered) {
    let Held { input, done, ticket } = held;
    let unheard = match ticket {
        Some(ticket) => conclude(cx, label, ticket, outcome.map(drop)),
        None => done.send(outcome).err().and_then(Result::err),
    };
    if let Some(err) = unheard {
        say_failed(cx, label, &input, &err);
    }
}

fn gone(ed: &Editor, ticket: Option<TicketId>) -> bool {
    let tickets = ed.ext.get::<Gates>().map(|gates| &gates.tickets);
    ticket.is_some_and(|ticket| tickets.is_none_or(|t| !t.contains_key(&ticket)))
}

/// Claim the input in the same editor turn as its first write, after any wait for the foreground.
async fn write(core: &AsyncCx, id: SessionId, held: &mut Held) -> Result<Arc<str>, AgentError> {
    if let Input::Context(paste) = &mut held.input {
        paste.check_lines(core).await;
    }
    detect::check_foreground(core, id).await?;
    core.update(|cx| match &mut held.input {
        Input::Ready => Ok(Arc::from("")),
        Input::Context(paste) => {
            let text = paste.text(cx.editor(), id)?;
            if let Some(ticket) = held.ticket {
                ticket_mut(cx.editor(), ticket)
                    .ok_or(CmdError::Cancelled)?
                    .delivering = true;
            }
            api::paste_now(cx, id, &text)?;
            Ok(text)
        }
        Input::Prompt(text, cancel) => {
            if user_input(cx.editor(), id).is_some() {
                let name = hub::name_of(cx.editor(), id).ok_or(AgentError::NotRunning)?;
                return Err(CmdError::user(format!(
                    "{name} has unsent text in its input: send or clear it there first"
                ))
                .into());
            }
            if !cancel.commit() {
                return Err(CmdError::Cancelled.into());
            }
            api::type_prompt(cx, id, text)?;
            Ok(Arc::clone(text))
        }
    })?
}

async fn take_input(core: &AsyncCx, id: SessionId) -> Result<AgentState, AgentError> {
    let clock = &core.services().clock;
    let answered = [
        AgentState::Idle,
        AgentState::Done,
        AgentState::Error,
        AgentState::Working,
        AgentState::Unknown,
    ];
    loop {
        match core
            .read(|r| stand(r.editor(), id))?
            .ok_or(AgentError::NotRunning)?
        {
            Stand::Takes(state) => return Ok(state),
            Stand::Launching(b) => manager::started(core, b).await?,
            Stand::Blocked => {
                api::wait(core, id, &answered, None).await?;
            }
            Stand::Fallback(until) => {
                if until.is_some_and(|at| clock.now() >= at) {
                    return Err(AgentError::Timeout);
                }
                if let Some(state) = input_drawn(core, id).await? {
                    return Ok(state);
                }
            }
        }
    }
}

/// An unrecognized prompt needs stable output and bracketed paste as evidence of readiness.
/// Wait even on a blank screen.
async fn input_drawn(core: &AsyncCx, id: SessionId) -> Result<Option<AgentState>, AgentError> {
    let before = screen(core, id).await?;
    core.sleep_until(core.services().clock.now() + QUIET).await;
    if before.trim().is_empty() || screen(core, id).await? != before {
        return Ok(None);
    }
    core.update(|cx| {
        let ed = cx.editor();
        let (state, source) = hub::state_and_source(ed, id).ok_or(AgentError::NotRunning)?;
        if source == Some(StateSource::Process) {
            return Err(AgentError::NotRunning);
        }
        if matches!(state, AgentState::Blocked | AgentState::Error) || !bracketed_paste(ed, id) {
            return Ok(None);
        }
        // A delivery owns its gate through the last queued input.
        if gate(ed, id).is_some_and(|g| g.phase == Phase::Starting && !g.delivering) {
            remove(ed, id);
        }
        Ok(Some(state))
    })?
}

/// Terminal apps typically enable bracketed paste (mode 2004) when they draw their input.
fn bracketed_paste(ed: &Editor, id: SessionId) -> bool {
    hub::surface_of(ed, id)
        .and_then(|s| s.buffer())
        .and_then(|b| manager::terminal(ed, b))
        .is_some_and(|t| t.modes().load().bracketed_paste)
}

async fn screen(core: &AsyncCx, id: SessionId) -> Result<String, AgentError> {
    Ok(api::read(core, id, Source::Visible).await?)
}

/// An empty queue ends the hold on typing. Only a ready agent loses its startup gate.
fn next(ed: &mut Editor, id: SessionId, ready: bool) -> Option<Held> {
    let gate = gate_mut(ed, id)?;
    gate.enter = None;
    if let Some(held) = gate.queue.pop_front() {
        return Some(held);
    }
    if ready || gate.phase == Phase::Running {
        remove(ed, id);
    } else {
        gate.delivering = false;
        if let Some(typing) = gate.typing.take() {
            typing.end(ed);
        }
    }
    None
}

/// Only an empty input can disprove earlier typing (for example a deletion or a dialog answer).
/// Home leaves text to the right of the cursor. OpenCode ends even a full input with a bare bar.
fn empty_input(screen: &str, row: usize, col: usize) -> bool {
    let lines: Vec<_> = screen.lines().collect();
    let Some(last) = lines
        .iter()
        .rposition(|s| s.trim_start().starts_with(['›', '❯', '>', '│', '┃']))
    else {
        return false;
    };
    let mut at = last;
    while at > 0
        && lines[at].trim_start().starts_with(['┃', '│'])
        && lines[at - 1].trim_start().starts_with(['┃', '│'])
    {
        at -= 1;
    }
    let marker = lines[at].trim();
    if !matches!(marker, "›" | "❯" | ">" | "│ >" | "┃" | "┃ >") {
        return false;
    }
    // A soft wrap can separate OpenCode's final bar from the text above it.
    if marker == "┃" && at == last && row != at {
        return false;
    }
    let start = lines[at].trim_end().chars().count() + 1;
    if row < at || row == at && col > start {
        return false;
    }
    for (i, line) in lines.iter().enumerate().skip(at + 1) {
        let text = line.trim();
        if text.is_empty() || marker == "┃" && text == "┃" {
            continue;
        }
        // Some programs park the cursor below the footer. Inside the input, a
        // cursor on a continuation row can still represent whitespace or newlines.
        if row != at && row <= i {
            return false;
        }
        return match marker {
            "┃" => text.contains("enter send") && text.contains("ctrl+p commands"),
            "│ >" | "┃ >" => text.starts_with("╰─"),
            "❯" => detect::regions::horizontal_rule(text) || text.starts_with("? for shortcuts"),
            "›" => {
                i > at + 1
                    && (text.starts_with("⏎ send")
                        || text.starts_with("? for shortcuts")
                        || text.contains("context left")
                        || text.contains("· ~"))
            }
            _ => false,
        };
    }
    row == at && matches!(marker, "›" | "❯" | ">")
}

/// Home on a real draft also puts the cursor at column two. Check the dim cells
/// and the footer below the input, with or without a border.
fn codex_suggestion(terminal: &TerminalShared, screen: &str, row: usize, col: usize) -> bool {
    const PROMPT: &str = "› Ask Codex to do anything";
    let mut lines = screen.lines();
    if col != 2 || lines.nth(row).map(str::trim_end) != Some(PROMPT) {
        return false;
    }
    let Some(separator) = lines.next().map(str::trim) else {
        return false;
    };
    let footer = lines.rfind(|s| !s.trim().is_empty()).unwrap_or_default();
    if !(separator.is_empty() || detect::regions::horizontal_rule(separator))
        || !footer.contains("? for shortcuts")
        || lines.filter(|s| !s.trim().is_empty()).count() > 1
    {
        return false;
    }
    let mut rows = TermRows::default();
    if !terminal.copy(&mut rows) || !rows.cursor.in_viewport || usize::from(rows.cursor.row) != row {
        return false;
    }
    let cells = rows.row(rows.cursor.row);
    cells.get(col..PROMPT.chars().count()).is_some_and(|text| {
        text.iter()
            .all(|c| c.ch == ' ' || c.flags.contains(CellFlags::DIM))
    })
}

/// Never infer typing from a suggestion alone. Once the user has typed, an ambiguous
/// or incomplete screen keeps the draft protected, even if the cursor is at the start.
async fn reconcile_input(core: &AsyncCx, id: SessionId, cancel: &CancelToken) -> Result<(), AgentError> {
    let input = core.update(|cx| {
        let ed = cx.editor();
        hold_typing(ed, id);
        let terminal = user_input(ed, id)?;
        let codex = hub::live_kind(ed, id, "codex");
        Some((terminal, codex))
    })?;
    let Some((terminal, codex)) = input else {
        return Ok(());
    };
    core.services()
        .cpu
        .run(Prio::Io, cancel.clone(), move |_| {
            let empty = detect::read_settled(|| {
                let seq = terminal.content_seq();
                let screen = detect::read_rows(&terminal, None, false)?;
                let position = terminal.with_backend(|vt| {
                    if terminal.content_seq() != seq {
                        return Err(detect::ReadError::Redrawn);
                    }
                    if vt.update_open()
                        || terminal
                            .redraw_deadline()
                            .is_some_and(|until| until > Instant::now())
                    {
                        return Ok(None);
                    }
                    let first = vt.scrollbar().total.saturating_sub(u64::from(vt.size().rows));
                    let cursor = vt.cursor();
                    let row = u64::from(cursor.row).saturating_sub(first);
                    Ok(Some((row as usize, usize::from(cursor.col))))
                })?;
                Ok(position
                    .filter(|&(row, col)| {
                        empty_input(&screen, row, col)
                            || codex && codex_suggestion(&terminal, &screen, row, col)
                    })
                    .map(|_| seq))
            });
            if let Ok(Some(seq)) = empty {
                terminal.confirm_empty_input(seq);
            }
        })
        .await
        .map_err(|_| CmdError::Cancelled)?;
    Ok(())
}

/// During startup a busy agent can take context silently. Only prompts wait for the turn to end.
async fn put(core: &AsyncCx, id: SessionId, held: &mut Held, state: AgentState, startup: bool) -> Delivered {
    match &held.input {
        Input::Ready => {}
        Input::Context(_) => {
            reconcile_input(core, id, &CancelToken::never()).await?;
            if !startup || state == AgentState::Working {
                write(core, id, held).await?;
            } else {
                paste_landed(core, id, held).await?;
            }
        }
        Input::Prompt(text, cancel) => {
            let text = Arc::clone(text);
            if startup && matches!(state, AgentState::Working | AgentState::Blocked) {
                api::wait(
                    core,
                    id,
                    &[AgentState::Idle, AgentState::Done, AgentState::Error],
                    Some(READY_TIMEOUT),
                )
                .await?;
            }
            reconcile_input(core, id, cancel).await?;
            let result = if startup {
                submit_startup(core, id, held, &text)
                    .await
                    .map(Delivery::Observed)
            } else {
                let cancel = cancel.clone();
                write(core, id, held).await?;
                core.sleep_until(core.services().clock.now() + SUBMIT_DELAY).await;
                api::submit(core, id, &cancel, |_, _, _| Ok(())).await
            };
            if result.is_err() {
                core.update(|cx| defer_draft(cx, id))?;
            }
            let delivery = result?;
            core.update(|cx| list::note_prompt(cx, id, &text))?;
            return Ok(delivery);
        }
    }
    Ok(Delivery::Observed(state))
}

struct Echo {
    before: String,
    after: String,
}

/// A working agent can hide a draft. Retrying then could duplicate it.
async fn paste_landed(core: &AsyncCx, id: SessionId, held: &mut Held) -> Result<Echo, AgentError> {
    let mut needles = Vec::new();
    let before = squeeze(&screen(core, id).await?);
    for attempt in 0..2 {
        if attempt != 0 {
            let after = screen(core, id).await?;
            let now = squeeze(&after);
            if shows(&before, &now, &needles) {
                return Ok(Echo { before, after });
            }
            if now != before || core.read(|r| hub::state_of(r.editor(), id))? == Some(AgentState::Working) {
                break;
            }
        }
        let text = write(core, id, held).await?;
        needles = probes(&text);
        if let Some(after) = landed(core, id, |after, _| shows(&before, &squeeze(after), &needles)).await? {
            return Ok(Echo { before, after });
        }
    }
    Err(core.read(|r| no_echo(r.editor(), id))?)
}

/// Finishing an external editor wakes the client before Claude has consumed the saved file.
/// A superseding editor request invalidates this Enter even if the old text appears later.
pub(super) async fn submit_edited(
    core: &AsyncCx,
    id: SessionId,
    before: &str,
    text: &str,
    cancel: &CancelToken,
) -> Result<(), AgentError> {
    let echoed = edited_echo(before, text);
    let send = async {
        if landed(core, id, &echoed).await?.is_none() {
            return Err(core.read(|r| no_echo(r.editor(), id))?);
        }
        api::submit(core, id, cancel, |ed, _, screen| {
            if !echoed(screen, QUIET) {
                return Err(no_echo(ed, id));
            }
            Ok(())
        })
        .await
        .map(drop)
    };
    tokio::select! {
        () = cancel.cancelled() => Err(CmdError::Cancelled.into()),
        result = send => result,
    }
}

/// Claude may already show both ends of the prompt when it opens the editor. Look for
/// the edited text too, and exclude changes to the transcript when the input box is visible.
/// An unchanged prompt has no new echo, so wait for a steady screen after the editor returns.
fn edited_echo(before: &str, text: &str) -> impl Fn(&str, Duration) -> bool {
    let input = |screen: &str| {
        use detect::regions::{Input, Region, Snapshot};
        let snapshot = Snapshot::new(Input {
            screen,
            ..Default::default()
        });
        let body = Region::PromptBoxBody.extract(&snapshot);
        let area = if body.is_empty() {
            screen.rsplit_once("\n❯ ").map_or(screen, |(_, prompt)| prompt)
        } else {
            body
        };
        squeeze(area.trim_start().strip_prefix('❯').unwrap_or(area))
    };
    let before = input(before);
    let probes = probes(text);
    let expected = squeeze(text);
    move |screen, steady| {
        let after = input(screen);
        if before == expected {
            return after == expected && !screen.trim().is_empty() && steady >= QUIET;
        }
        after == expected || shows(&before, &after, &probes)
    }
}

fn no_echo(ed: &Editor, id: SessionId) -> AgentError {
    let label = hub::name_of(ed, id).unwrap_or_default();
    AgentError::Stalled(format!(
        "{label} did not show what it was sent within {} s",
        ECHO_TIMEOUT.as_secs()
    ))
}

async fn landed(
    core: &AsyncCx,
    id: SessionId,
    echoed: impl Fn(&str, Duration) -> bool,
) -> Result<Option<String>, AgentError> {
    let clock = &core.services().clock;
    let mut since = clock.now();
    let deadline = since + ECHO_TIMEOUT;
    let mut visible = String::new();
    loop {
        let next = screen(core, id).await?;
        let now = clock.now();
        if next != visible {
            visible = next;
            since = now;
        }
        if echoed(&visible, now - since) {
            return Ok(Some(visible));
        }
        if now >= deadline {
            return Ok(None);
        }
        core.sleep_until(now + ECHO_POLL).await;
    }
}

/// Only an identifiable input area can distinguish a draft from the same text
/// in the transcript. Keep its exact text, including any preceding context.
fn draft(screen: &str) -> Option<&str> {
    use detect::regions::{Input, Region, Snapshot};
    let snapshot = Snapshot::new(Input {
        screen,
        ..Default::default()
    });
    let body = Region::PromptBoxBody.extract(&snapshot);
    if let Some(input) = body.trim_start().strip_prefix('❯') {
        return Some(input.trim_end_matches('\n'));
    }
    let above = Region::BeforeCurrentPromptMarker.extract(&snapshot);
    screen.strip_prefix(above)?.strip_prefix('›')
}

/// Retry only while the same input is still visible and no new turn or dialog has taken it.
async fn submit_startup(
    core: &AsyncCx,
    id: SessionId,
    held: &mut Held,
    text: &str,
) -> Result<AgentState, AgentError> {
    let mut enter = CancelToken::detached();
    core.update(|cx| {
        let gate = gate_mut(cx.editor(), id).ok_or(AgentError::NotRunning)?;
        gate.enter = Some(enter.clone());
        Ok::<_, AgentError>(())
    })??;
    let echo = tokio::select! {
        biased;
        () = enter.cancelled() => return Err(CmdError::Cancelled.into()),
        result = paste_landed(core, id, held) => result?,
    };
    let clock = &core.services().clock;
    let probes = probes(text);
    let turn = core
        .read(|r| hub::session_ref(r.editor(), id).map(|s| s.turn))?
        .ok_or(AgentError::NotRunning)?;
    for attempt in 0..2 {
        if attempt != 0 {
            // The first Enter was committed. Quit during the turn wait also rules out a retry.
            enter = core
                .update(|cx| {
                    let pending = gate_mut(cx.editor(), id)?.enter.as_mut()?;
                    *pending = CancelToken::detached();
                    Some(pending.clone())
                })?
                .ok_or(CmdError::Cancelled)?;
        }
        cancellable(&enter, core.sleep_until(clock.now() + SUBMIT_DELAY)).await?;
        let send = api::submit(core, id, &enter, |ed, session, current| {
            let visible = shows(&echo.before, &squeeze(current), &probes)
                && (attempt == 0
                    || draft(&echo.after).is_some_and(|input| {
                        !text.trim().is_empty() && input.contains(text) && draft(current) == Some(input)
                    }));
            if !visible || session.turn != turn || session.state == AgentState::Working {
                return Err(stalled(ed, id));
            }
            Ok(())
        });
        cancellable(&enter, send).await??;
        match api::wait(
            core,
            id,
            &[AgentState::Working, AgentState::Blocked],
            Some(SUBMIT_TIMEOUT),
        )
        .await
        {
            Ok(state) => return Ok(state),
            Err(AgentError::Timeout) => {
                let session = core
                    .read(|r| hub::session(r.editor(), id))?
                    .ok_or(AgentError::NotRunning)?;
                if session.turn != turn {
                    return Ok(session.state);
                }
            }
            Err(err) => return Err(err),
        }
    }
    Err(core.read(|r| stalled(r.editor(), id))?)
}

fn stalled(ed: &Editor, id: SessionId) -> AgentError {
    let label = hub::name_of(ed, id).unwrap_or_default();
    AgentError::Stalled(format!(
        "{label} showed no work within {} s",
        SUBMIT_TIMEOUT.as_secs()
    ))
}

/// Ignore differences in tab stops and line wrapping when checking an echo.
fn squeeze(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A composer may keep only the end of a long paste in sight.
fn probes(text: &str) -> Vec<String> {
    let lines: Vec<String> = text.lines().map(squeeze).filter(|l| !l.is_empty()).collect();
    let (Some(first), Some(last)) = (lines.first(), lines.last()) else {
        return Vec::new();
    };
    let head: String = first.chars().take(PROBE_CHARS).collect();
    let skip = last.chars().count().saturating_sub(PROBE_CHARS);
    let tail: String = last.chars().skip(skip).collect();
    let mut probes = vec![head.trim_end().to_owned(), tail.trim_start().to_owned()];
    probes.dedup();
    probes
}

/// Count new matches to avoid mistaking an earlier copy in the transcript for an echo.
fn shows(before: &str, after: &str, probes: &[String]) -> bool {
    if probes.is_empty() {
        return after != before;
    }
    let more = |needle: &str| after.matches(needle).count() > before.matches(needle).count();
    let placeholders = |screen: &str| screen.to_lowercase().matches(PASTED).count();
    probes.iter().any(|p| more(p)) || placeholders(after) > placeholders(before)
}

fn say_failed(cx: &mut Cx<'_>, label: &str, input: &Input, err: &AgentError) {
    let text = match input {
        Input::Prompt(..) => format!("→ {label}: the prompt was not sent: {}", why(err)),
        Input::Context(_) => context_failed(label, err),
        Input::Ready => return,
    };
    cx.editor().message_literal(text);
}

fn context_failed(label: &str, err: &AgentError) -> String {
    format!("→ {label}: the context was not sent: {}", why(err))
}

fn why(err: &AgentError) -> String {
    match err {
        AgentError::NotRunning => String::from("it ended"),
        other => other.clone().cmd().to_string(),
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "the tests wait for real programs and read the files they write, never on the core"
)]
pub(crate) mod tests {
    use ned_app::headless::{Harness, HarnessOpts, ext};
    use ned_core::command::{InvokeOrigin, Prefix};
    use ned_vt::{Backend, TerminalBackend};

    use super::*;

    pub(crate) fn invocation(cx: &mut Cx<'_>) -> Invocation {
        let cancel = ned_base::CancelToken::quit_scoped(&cx.services().interrupt.quit);
        let ed = cx.editor();
        let frame = ed.focused_frame().expect("a frame");
        let view = ed.focused_view(frame).expect("a window");
        Invocation {
            id: ned_base::InvocationId::default(),
            command: ned_base::CommandId(0),
            frame,
            view,
            buffer: ed.views[view].buffer,
            prompt: None,
            prefix: Prefix::None,
            keys: KeySeq::Keys(Default::default()),
            origin: InvokeOrigin::Key,
            last: None,
            shift_translated: false,
            cancel,
            press: None,
            typed: true,
        }
    }

    /// One I/O worker lets a test stall a screen read.
    pub(crate) fn terminals() -> Harness {
        Harness::new(HarnessOpts {
            services: ext::services("term"),
            cpu: Some(ned_base::PoolConfig {
                io_workers: 1,
                ..ned_base::PoolConfig::small()
            }),
            ..Default::default()
        })
        .expect("editor")
    }

    /// One raw terminal reader. On Windows an MSYS shell can leave its `cat` behind.
    fn record_keys(h: &Harness, greeting: &str) -> Vec<std::ffi::OsString> {
        if ned_platform::RUNNING_ON_WINDOWS {
            let agent =
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/scenarios/agents/agent");
            let mut argv = ned_platform::test_tools::stand_in(&agent);
            argv.extend([h.path("keys").into_os_string(), greeting.into()]);
            argv
        } else {
            let script = r#"stty raw -echo && printf '%s' "$1" && exec cat > keys"#;
            ned_platform::test_tools::posix_argv(&["sh", "-c", script, "recorder", greeting])
        }
    }

    pub(crate) fn recorder(h: &Harness, placement: manager::Placement) -> hub::AgentSpec {
        hub::AgentSpec {
            kind: "codex".into(),
            argv: record_keys(h, "loading"),
            cwd: h.fixture().dir().to_path_buf(),
            project: None,
            placement,
        }
    }

    /// Wait for real PTY output without advancing the test clock.
    pub(crate) fn recorded(h: &mut Harness, expected: &str) -> String {
        let file = h.path("keys");
        let read = || std::fs::read_to_string(&file).ok();
        let _ = h.wait_for(
            |_| read().is_some_and(|got| got.contains(expected)),
            Duration::from_secs(10),
        );
        read().expect("the recorder started")
    }

    /// The null backend skips key and paste encoding. IME text still reaches the PTY.
    pub(crate) fn encoded(bytes: &str) -> &str {
        if Backend::NAME == "null" { "" } else { bytes }
    }

    pub(crate) fn assert_pending_context(h: &mut Harness, id: SessionId, expected: Option<&str>) {
        h.update(|cx| {
            let ed = cx.editor();
            let gate = gate(ed, id).expect("the agent is starting");
            assert!(gate.typing.is_some(), "typing still waits for the agent");
            let tickets = tickets_of(ed, id);
            assert_eq!(tickets.len(), usize::from(expected.is_some()));
            assert_eq!(gate.queue.len(), tickets.len());
            if let Some(expected) = expected {
                let held = &gate.queue[0];
                assert_eq!(held.ticket, Some(tickets[0]));
                let Input::Context(paste) = &held.input else {
                    panic!("expected context");
                };
                assert_eq!(&*paste.clone().text(ed, id).unwrap(), expected);
            }
        });
    }

    #[test]
    fn only_a_recognizably_empty_input_clears_prior_typing() {
        assert!(empty_input("› previous\n• Ready\n› ", 2, 2));
        assert!(empty_input("Allowed\n────\n❯ \n────", 2, 2));
        assert!(empty_input("› \n\n  ⏎ send   ⇧⏎ newline\n", 3, 0));
        assert!(empty_input("┃ \n┃\n  enter send   ctrl+p commands", 3, 0));
        assert!(empty_input("│ > \n╰────╯", 0, 4));
        assert!(!empty_input("› private", 0, 2), "Home");
        assert!(!empty_input("› \n  \n  ⏎ send", 1, 2), "a blank continuation");
        assert!(!empty_input("› previous\n❯ x", 1, 3));
        assert!(!empty_input("│ > \nwrapped\n╰────╯", 0, 4));
        assert!(!empty_input("┃ private\n┃\n  enter send   ctrl+p commands", 3, 0));
        assert!(!empty_input(
            "┃ private\nwrapped\n┃\n  enter send   ctrl+p commands",
            4,
            0
        ));
        assert!(!empty_input("┃\n┃ private\n┃", 0, 2));
        assert!(!empty_input("Allow? y", 0, 8));
        assert!(!empty_input("› ", 1, 0), "cursor below an incomplete prompt");
    }

    pub(crate) fn report(h: &mut Harness, session: SessionId, state: AgentState) {
        let report = hub::StateReport {
            session,
            state,
            source: StateSource::Hooks,
            reason: None,
        };
        h.update(|cx| hub::report(cx, report)).expect("reported");
    }

    #[test]
    fn a_silent_agent_never_becomes_ready_on_a_timer() {
        let mut h = terminals();
        let spec = recorder(&h, manager::Placement::Hidden);
        let id = h.update(|cx| hub::start(cx, spec)).expect("agent");
        assert_eq!(recorded(&mut h, ""), "");
        for queued in [
            None,
            Some(Input::Ready),
            Some(Input::Context(Paste::Text("context".into()))),
        ] {
            let held = queued.map(|input| h.update(|cx| hold(cx, id, input).unwrap()));
            let (send, mut result) = oneshot::channel();
            h.run("startup", move |core| async move {
                let _ = send.send(api::ready(&core, id, READY_TIMEOUT * 2).await);
            });
            h.advance(READY_TIMEOUT);
            if let Some(mut held) = held {
                assert!(matches!(held.try_recv(), Ok(Err(AgentError::Timeout))));
            }
            assert!(matches!(
                result.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            h.advance(READY_TIMEOUT);
            assert!(matches!(result.try_recv(), Ok(Err(AgentError::Timeout))));
        }
        let (send, mut result) = oneshot::channel();
        h.run("prompt", move |core| async move {
            let wait = api::PromptWait {
                until: vec![AgentState::Done],
                limit: Some(READY_TIMEOUT * 2),
            };
            let _ = send.send(api::prompt(&core, id, "explain", Some(wait)).await);
        });
        h.advance(READY_TIMEOUT);
        assert!(matches!(
            result.try_recv(),
            Ok(Err(AgentError::PromptTimeout(message))) if message.contains("not sent")
        ));
        assert_eq!(recorded(&mut h, ""), "");
        h.update(|cx| hub::kill(cx, id)).expect("stop");
    }

    pub(crate) fn recording_terminal(
        h: &mut Harness,
        kind: &'static str,
        state: AgentState,
    ) -> (SessionId, Arc<TerminalShared>) {
        let mut spec = recorder(h, manager::Placement::Window);
        spec.kind = kind.into();
        let id = h.update(|cx| hub::start(cx, spec)).unwrap();
        assert_eq!(recorded(h, ""), "");
        let term = h.update(|cx| {
            let b = hub::surface_of(cx.editor(), id).unwrap().buffer().unwrap();
            manager::terminal(cx.editor(), b).unwrap()
        });
        h.wait_for(
            |_| detect::read_screen(&term).is_ok_and(|s| s.contains("loading")),
            Duration::from_secs(10),
        )
        .unwrap();
        report(h, id, state);
        (id, term)
    }

    // Feed a frame without announcing an output event to the detector.
    pub(crate) fn draw(h: &mut Harness, term: &Arc<TerminalShared>, text: &str) {
        let before = term.content_seq();
        term.feed_first(format!("\x1b[2J\x1b[H{text}").into_bytes());
        h.wait_for(|_| term.content_seq() > before, Duration::from_secs(10))
            .unwrap();
    }

    pub(crate) fn hold_writer(term: &TerminalShared) -> std::sync::mpsc::Sender<()> {
        // Hold the writer behind a chunk that will itself be rejected without writing.
        let (resume, held) = std::sync::mpsc::channel();
        let barrier = move || {
            let _ = held.recv();
            false
        };
        let _receipt = term
            .job_handle()
            .unwrap()
            .write_if("unused".into(), Box::new(barrier))
            .unwrap();
        resume
    }

    const DIALOG: &str = "› 1. Yes, proceed (y)\r\n  Press enter to confirm or esc to cancel";

    #[test]
    #[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
    fn a_redraw_while_enter_waits_at_the_writer_rechecks_only_enter() {
        for (frame, expected) in [(DIALOG, "stopx"), ("progress\r\n› stop", "stop\rx")] {
            let mut h = terminals();
            let (id, term) = recording_terminal(&mut h, "codex", AgentState::Working);
            let mut result =
                h.update(|cx| hold(cx, id, Input::Prompt("stop".into(), CancelToken::never())).unwrap());
            assert_eq!(recorded(&mut h, "stop"), "stop");
            let resume = hold_writer(&term);
            h.advance(SUBMIT_DELAY);
            assert!(matches!(
                result.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            draw(&mut h, &term, frame);
            resume.send(()).unwrap();
            h.wait_for(|_| !result.is_empty(), Duration::from_secs(10))
                .unwrap();
            if frame == DIALOG {
                assert!(matches!(result.try_recv(), Ok(Err(AgentError::Blocked(_)))));
            } else {
                assert!(matches!(result.try_recv(), Ok(Ok(Delivery::Submitted { .. }))));
            }
            h.keys("x");
            assert_eq!(recorded(&mut h, "x"), expected);
            h.update(|cx| hub::kill(cx, id)).unwrap();
        }
    }

    #[test]
    #[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
    fn a_permission_dialog_can_overtake_startup_enter_at_the_writer() {
        let mut h = terminals();
        let (id, term) = recording_terminal(&mut h, "codex", AgentState::Blocked);
        let mut result =
            h.update(|cx| hold(cx, id, Input::Prompt("ask".into(), CancelToken::detached())).unwrap());
        report(&mut h, id, AgentState::Idle);
        assert_eq!(recorded(&mut h, "ask"), "ask");
        draw(&mut h, &term, "› ask");
        h.advance(ECHO_POLL);
        let resume = hold_writer(&term);
        h.advance(SUBMIT_DELAY);
        assert!(result.is_empty());
        draw(&mut h, &term, DIALOG);
        resume.send(()).unwrap();
        h.wait_for(|_| !result.is_empty(), Duration::from_secs(10))
            .unwrap();
        assert!(matches!(result.try_recv(), Ok(Err(AgentError::Blocked(_)))));
        h.keys("x");
        assert_eq!(recorded(&mut h, "x"), "askx");
        h.update(|cx| hub::kill(cx, id)).unwrap();
    }

    #[test]
    #[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
    fn a_permission_dialog_can_overtake_claudes_external_editor_at_the_writer() {
        let mut h = terminals();
        let (id, term) = recording_terminal(&mut h, "claude", AgentState::Idle);
        draw(&mut h, &term, "Ready\r\n❯ ask");
        let resume = hold_writer(&term);
        let (done, mut result) = oneshot::channel();
        assert!(
            h.run("submit edited prompt", move |core| async move {
                let cancel = CancelToken::detached();
                let _ = done.send(submit_edited(&core, id, "loading", "ask", &cancel).await);
            })
            .is_none()
        );
        draw(
            &mut h,
            &term,
            "Bash command\r\nDo you want to proceed?\r\n❯ 1. Yes",
        );
        resume.send(()).unwrap();
        h.wait_for(|_| !result.is_empty(), Duration::from_secs(10))
            .unwrap();
        assert!(matches!(result.try_recv(), Ok(Err(AgentError::Blocked(_)))));
        h.keys("x");
        assert_eq!(recorded(&mut h, "x"), "x");
        h.update(|cx| hub::kill(cx, id)).unwrap();
    }

    #[test]
    #[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
    fn a_dialog_visible_before_the_next_detection_pass_never_gets_enter() {
        for pending in ["", "1"] {
            let mut h = terminals();
            let (id, term) = recording_terminal(&mut h, "codex", AgentState::Working);
            let mut result =
                h.update(|cx| hold(cx, id, Input::Prompt("stop".into(), CancelToken::never())).unwrap());
            assert_eq!(recorded(&mut h, "stop"), "stop");
            if !pending.is_empty() {
                h.keys("1 RET");
            }
            draw(&mut h, &term, DIALOG);
            assert_eq!(
                h.update(|cx| hub::state_of(cx.editor(), id)),
                Some(AgentState::Working)
            );
            h.advance(SUBMIT_DELAY);
            assert!(matches!(result.try_recv(), Ok(Err(AgentError::Blocked(_)))));
            h.keys("RET");
            assert_eq!(
                recorded(&mut h, "\r"),
                "stop\r",
                "only the deliberate answer went through"
            );

            draw(&mut h, &term, "› stop\r\n\r\n  ⏎ send");
            report(&mut h, id, AgentState::Idle);
            h.wait_for(|_| term.user_text(), Duration::from_secs(10)).unwrap();
            let retry = h.run("retry", move |core| async move {
                api::prompt(&core, id, "stop", None).await
            });
            assert!(matches!(retry, Some(Err(AgentError::Cmd(_)))));
            h.keys("x");
            assert_eq!(
                recorded(&mut h, "x"),
                format!("stop\r{pending}x"),
                "one paste, no queued Enter"
            );
            h.update(|cx| hub::kill(cx, id)).unwrap();
        }
    }

    #[test]
    #[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
    fn only_a_dim_codex_suggestion_is_empty_at_home() {
        let mut h = terminals();
        let (id, term) = recording_terminal(&mut h, "codex", AgentState::Idle);
        let check = |h: &mut Harness, text: &str| {
            draw(h, &term, text);
            h.run("check draft", move |core| async move {
                reconcile_input(&core, id, &CancelToken::never()).await
            })
            .unwrap()
            .unwrap();
        };
        h.keys("<up>");
        assert!(!term.user_text(), "ignored Up");
        for (style, border, empty) in [
            ("0", "────", false),
            ("2", "────", true),
            ("0", "", false),
            ("2", "", true),
        ] {
            h.keys("<up>");
            check(&mut h, "› build");
            assert!(term.user_text(), "recalled input");
            let screen = format!(
                "{border}\r\n› \x1b[{style}mAsk Codex to do anything\x1b[0m\r\n{border}\r\n  GPT-6.3 Astra persistent · /srv/demo · Say hello\r\n  ← for agents · ? for shortcuts\x1b[2;3H"
            );
            h.keys("<down>");
            check(&mut h, &screen);
            assert_eq!(!term.user_text(), empty);
        }
        h.update(|cx| hub::kill(cx, id)).unwrap();
    }

    #[test]
    #[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
    fn a_follow_up_keeps_typing_after_enter_and_waits_for_its_own_turn() {
        let mut h = terminals();
        let spec = recorder(&h, manager::Placement::Window);
        let id = h.update(|cx| hub::start(cx, spec)).expect("agent");
        assert_eq!(recorded(&mut h, ""), "");
        report(&mut h, id, AgentState::Working);
        let (done, mut result) = oneshot::channel();
        h.run("follow-up", move |core| async move {
            let wait = api::PromptWait {
                until: vec![AgentState::Done],
                limit: None,
            };
            let _ = done.send(api::prompt(&core, id, "explain", Some(wait)).await);
        });
        assert_eq!(recorded(&mut h, "explain"), "explain");
        h.keys("n e x t");
        report(&mut h, id, AgentState::Done);
        h.advance(SUBMIT_DELAY);
        assert_eq!(recorded(&mut h, "next"), "explain\rnext");
        assert!(matches!(
            result.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        report(&mut h, id, AgentState::Working);
        report(&mut h, id, AgentState::Done);
        assert!(matches!(result.try_recv(), Ok(Ok(AgentState::Done))));
        h.update(|cx| hub::kill(cx, id)).expect("stop");
    }

    fn asking_agent(h: &mut Harness) -> (SessionId, TicketId, Outcome) {
        let spec = recorder(h, manager::Placement::Hidden);
        let id = h.update(|cx| hub::start(cx, spec)).expect("agent");
        assert_eq!(recorded(h, ""), "");
        report(h, id, AgentState::Blocked);
        let (ticket, outcome) = h.update(|cx| {
            let ticket =
                hold_context(cx, id, Paste::Text("context".into()), "waiting".into()).expect("it starts");
            let inv = invocation(cx);
            let key = waits::key(cx.editor(), inv.view);
            let watched = watch(cx, &inv, ticket, key);
            let (outcome, guard) = watched.expect("a ticket");
            assert!(guard.is_none(), "the send of a key needs nobody who waits");
            (ticket, outcome)
        });
        (id, ticket, outcome)
    }

    pub(crate) fn hold_io(
        core: &AsyncCx,
    ) -> (
        std::sync::mpsc::Sender<()>,
        impl Future<Output = Result<(), ned_base::Cancelled>>,
    ) {
        let (resume, hold) = std::sync::mpsc::channel();
        let worker = core.services().cpu.run(Prio::Io, CancelToken::never(), move |_| {
            let _ = hold.recv();
        });
        (resume, worker)
    }

    #[test]
    #[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
    fn a_press_during_the_screen_read_before_the_paste_writes_nothing_of_it() {
        let mut h = terminals();
        let (id, ticket, mut outcome) = asking_agent(&mut h);
        h.run("press", move |core| async move {
            let (resume, worker) = hold_io(&core);
            core.update(|cx| {
                let idle = hub::StateReport {
                    session: id,
                    state: AgentState::Idle,
                    source: StateSource::Hooks,
                    reason: None,
                };
                hub::report(cx, idle).expect("reported");
                drop(hold(cx, id, Input::Prompt("go on".into(), CancelToken::never())));
            })
            .expect("free");
            // The task takes the context off the queue, then its read waits for the held worker.
            while core
                .read(|r| gate(r.editor(), id).is_some_and(|g| g.queue.len() == 2))
                .expect("free")
            {
                tokio::task::yield_now().await;
            }
            core.update(|cx| {
                assert!(ticket_mut(cx.editor(), ticket).is_some_and(|t| !t.delivering));
                let frame = cx.editor().focused_frame().expect("a frame");
                assert!(waits::take(cx, frame));
            })
            .expect("free");
            drop(resume);
            worker.await.expect("released");
        })
        .expect("pressed in time");
        assert!(matches!(outcome.try_recv(), Ok(Err(CmdError::Cancelled))));
        let got = recorded(&mut h, "go on");
        assert!(got.contains("go on") && !got.contains("context"), "{got:?}");
        let messages = h.buffer("Messages");
        assert!(!messages.contains("the context was not sent"), "{messages}");
        h.update(|cx| hub::kill(cx, id)).expect("stop");
    }

    #[test]
    fn the_editors_end_answers_the_send_and_keeps_a_pending_context_back() {
        for (why, says) in [
            (
                Ended::Restarting,
                "The editor restarted before the agent started; the context was not sent",
            ),
            (Ended::Exiting, "The editor is exiting"),
        ] {
            let mut h = terminals();
            let (id, ticket, mut outcome) = asking_agent(&mut h);
            h.update(|cx| assert!(wait_ended(cx, ticket, why)));
            let err = outcome.try_recv().expect("answered").expect_err("it ends");
            assert_eq!(err.to_string(), says);
            assert!(matches!(err, CmdError::Reported(_)));
            h.update(|cx| assert!(tickets_of(cx.editor(), id).is_empty()));
            h.update(|cx| hub::kill(cx, id)).expect("stop");
        }
    }

    #[test]
    fn a_middle_edit_must_appear_in_claudes_input_before_enter() {
        let old = "Please check the old result and report back";
        let new = "Please check the new result and report back";
        assert_eq!(probes(old), probes(new));
        let screen = |log: &str, input: &str| format!("{log}\n──────────\n❯ {input}\n──────────\n");
        let before = screen("Ready", old);
        let echoed = edited_echo(&before, new);
        assert!(!echoed(&before, QUIET));
        assert!(!echoed(&screen(new, old), QUIET), "only the transcript changed");
        assert!(echoed(&screen("Ready", new), Duration::ZERO));
        let unchanged = edited_echo(&before, old);
        assert!(!unchanged(&before, QUIET - ECHO_POLL));
        assert!(unchanged(&before, QUIET));
        assert!(!unchanged(&screen(old, new), QUIET), "the input changed");
        let plain = |input: &str| format!("Ready\n❯ {input}");
        assert!(
            edited_echo(&plain(old), new)(&plain(new), Duration::ZERO),
            "a prompt without borders"
        );
    }

    fn agent_with_input() -> (ned_app::headless::Harness, SessionId) {
        use ned_app::headless::{Harness, HarnessOpts, ext};
        let mut h = Harness::new(HarnessOpts {
            services: ext::services("term"),
            ..Default::default()
        })
        .expect("editor");
        let spec = hub::AgentSpec {
            kind: "claude".into(),
            argv: record_keys(&h, "\x1b[?2004hready"),
            cwd: h.fixture().dir().to_path_buf(),
            project: None,
            placement: manager::Placement::Hidden,
        };
        let id = h.update(|cx| hub::start(cx, spec)).expect("agent");
        let term = h
            .update(|cx| {
                let b = hub::surface_of(cx.editor(), id)?.buffer()?;
                manager::terminal(cx.editor(), b)
            })
            .expect("terminal");
        h.wait_for(
            |_| {
                term.modes().load().bracketed_paste
                    && detect::read_screen(&term).is_ok_and(|s| s.trim() == "ready")
            },
            Duration::from_secs(10),
        )
        .expect("input");
        (h, id)
    }

    #[test]
    #[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
    fn a_stable_input_ends_startup_before_the_first_paste() {
        let (mut h, id) = agent_with_input();
        let (send, mut result) = oneshot::channel();
        h.run("readiness", move |core| async move {
            let _ = send.send(api::ready(&core, id, READY_TIMEOUT).await);
        });
        h.advance(QUIET);
        assert!(matches!(result.try_recv(), Ok(Ok(()))));
        h.update(|cx| {
            assert!(!starting(cx.editor(), id));
            api::paste(cx, id, "once").unwrap();
        });
        h.advance(ECHO_TIMEOUT * 2);
        assert_eq!(recorded(&mut h, "once").matches("once").count(), 1);
        h.update(|cx| hub::kill(cx, id)).expect("stop");
    }

    #[test]
    #[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
    fn a_hook_during_the_quiet_interval_supplies_the_state_at_delivery() {
        let (mut h, id) = agent_with_input();
        let result = Rc::new(std::cell::Cell::new(None));
        let put = result.clone();
        h.run("readiness", move |core| async move {
            put.set(take_input(&core, id).await.ok());
        });
        assert_eq!(result.get(), None);
        h.update(|cx| {
            hub::report(
                cx,
                hub::StateReport {
                    session: id,
                    state: AgentState::Working,
                    source: StateSource::Hooks,
                    reason: None,
                },
            )
        })
        .expect("hook");
        h.advance(QUIET);
        assert_eq!(result.get(), Some(AgentState::Working));
        h.update(|cx| hub::kill(cx, id)).expect("stop");
    }
}
