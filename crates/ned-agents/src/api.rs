// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Agent control for ned-api, the CLI and Lua. [`first_prompt`] orders prompts and pastes
//! through submission. Permission checks must bind the call to the session or command approved.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::{self, BoxFuture, Either, LocalBoxFuture};
use ned_api::methods::{ApiMethod, Exec, MethodCx, MethodSpec, decode, encode, erase, failure, gone};
use ned_api::server::policy::{CallerClass, Policy};
use ned_api::server::question::Subject;
use ned_api_proto::methods::{
    AgentCancel, AgentExplain, AgentGet, AgentInfo, AgentList, AgentListResult, AgentPrompt,
    AgentPromptParams, AgentRead, AgentReadParams, AgentReadResult, AgentRelease, AgentReleaseParams,
    AgentRename, AgentRenameParams, AgentReport, AgentReportParams, AgentReportSession,
    AgentReportSessionParams, AgentSendKeys, AgentSendKeysParams, AgentStart, AgentStartParams,
    AgentStateResult, AgentTarget, AgentWait, AgentWaitParams, Empty, Method as WireMethod,
};
use ned_base::{BufferId, CancelToken, ErrorKind, Kinded, Prio, SessionId, WireId};
use ned_core::edit::open_tx::Origin;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::shell::ShellKind;
use ned_core::{AsyncCx, CmdError, Cx, Editor, Reentrant};
use ned_display::KeyInput;
use ned_rpc::{RawJson, RpcError};
use ned_term::manager::{self, Placement, TermInput};

use serde_json::{Map, Value as Json, json};
use tokio::sync::oneshot;

use crate::acp::prompt::Waiter;
use crate::context::Paste;
use crate::first_prompt::{self, Delivery, Input};
use crate::hub::{self, AgentSpec, Request, StateReport};
use crate::session::{AgentSession, AgentState, StateSource, Surface, WaitFor};
use crate::{acp, detect};

/// Delay between pasting a prompt and sending Enter.
pub const SUBMIT_DELAY: Duration = Duration::from_millis(300);

/// Time to start a new turn, measured from submission or the previous turn's end.
pub const EFFECT_TIMEOUT: Duration = Duration::from_secs(5);

pub const READY_TIMEOUT: Duration = Duration::from_secs(30);

pub const RECENT_LINES: u32 = 80;

pub const SETTLED: [AgentState; 4] = [
    AgentState::Idle,
    AgentState::Done,
    AgentState::Error,
    AgentState::Blocked,
];

/// Copilot ignores a synthetic Enter after losing focus.
const FOCUS_IN: &[u8] = b"\x1b[I";

#[derive(Clone, Debug)]
pub enum AgentError {
    NotRunning,
    Blocked(String),
    /// No turn started in time, or the startup paste went unseen.
    Stalled(String),
    NotReady(String),
    Timeout,
    PromptTimeout(&'static str),
    Cmd(CmdError),
}

impl AgentError {
    /// herdr clients use `data.kind` to distinguish failures that share an RPC error code.
    pub fn rpc(&self) -> RpcError {
        let named = |kind: &str, message: &str| {
            let mut err = RpcError::new(self.kind(), message);
            err.data = Some(json!({ "kind": kind }));
            err
        };
        match self {
            AgentError::NotRunning => named("agent_not_running", "the agent session has ended"),
            AgentError::Blocked(m) => named("agent_blocked", m),
            AgentError::Stalled(m) => named("agent_prompt_stalled", m),
            AgentError::NotReady(m) => named("agent_not_ready", m),
            AgentError::Timeout => RpcError::new(self.kind(), "the wait timed out"),
            AgentError::PromptTimeout(message) => RpcError::new(self.kind(), *message),
            AgentError::Cmd(err) => failure(err),
        }
    }

    pub fn cmd(self) -> CmdError {
        match self {
            AgentError::Cmd(err) => err,
            AgentError::NotRunning => hub::gone(),
            AgentError::Timeout => CmdError::user("The wait timed out"),
            AgentError::PromptTimeout(message) => CmdError::user(message),
            AgentError::Blocked(m) | AgentError::Stalled(m) | AgentError::NotReady(m) => CmdError::user(m),
        }
    }
}

impl Kinded for AgentError {
    fn kind(&self) -> ErrorKind {
        match self {
            AgentError::NotRunning => ErrorKind::NotFound,
            AgentError::Blocked(_) | AgentError::NotReady(_) => ErrorKind::Conflict,
            AgentError::Stalled(_) | AgentError::Timeout | AgentError::PromptTimeout(_) => ErrorKind::Timeout,
            AgentError::Cmd(err) => err.kind(),
        }
    }
}

impl From<CmdError> for AgentError {
    fn from(err: CmdError) -> AgentError {
        AgentError::Cmd(err)
    }
}

impl From<Reentrant> for AgentError {
    fn from(err: Reentrant) -> AgentError {
        AgentError::Cmd(CmdError::from(err))
    }
}

fn busy(err: Reentrant) -> RpcError {
    failure(&err)
}

pub async fn wait(
    core: &AsyncCx,
    id: SessionId,
    until: &[AgentState],
    limit: Option<Duration>,
) -> Result<AgentState, AgentError> {
    let deadline = limit.map(|l| core.services().clock.now() + l);
    wait_for(core, id, deadline, |s| until.contains(&s.state)).await
}

async fn wait_for(
    core: &AsyncCx,
    id: SessionId,
    deadline: Option<Instant>,
    matches: impl Fn(&AgentSession) -> bool,
) -> Result<AgentState, AgentError> {
    let changes = core.update(|cx| hub::changes(cx.editor()))?;
    loop {
        let notified = changes.notified();
        let mut notified = pin!(notified);
        notified.as_mut().enable();
        if let Some(state) = core.read(|r| {
            let session = hub::session_ref(r.editor(), id).ok_or(AgentError::NotRunning)?;
            if matches(session) {
                Ok(Some(session.state))
            } else if session.source == Some(StateSource::Process) {
                Err(AgentError::NotRunning)
            } else {
                Ok(None)
            }
        })?? {
            return Ok(state);
        }
        match deadline {
            None => notified.await,
            Some(at) => {
                let sleep = pin!(core.sleep_until(at));
                if let Either::Right(_) = future::select(notified, sleep).await {
                    return Err(AgentError::Timeout);
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptWait {
    pub until: Vec<AgentState>,
    pub limit: Option<Duration>,
}

/// One deadline covers delivery and the optional turn wait.
pub async fn prompt(
    core: &AsyncCx,
    id: SessionId,
    text: &str,
    waiting: Option<PromptWait>,
) -> Result<AgentState, AgentError> {
    let until = waiting.as_ref().map(|w| w.until.as_slice());
    let limit = waiting.as_ref().and_then(|w| w.limit);
    send_prompt(core, id, text, until, limit, CancelToken::never()).await
}

/// The deadline applies even without a turn wait.
pub(crate) async fn send_prompt(
    core: &AsyncCx,
    id: SessionId,
    text: &str,
    until: Option<&[AgentState]>,
    limit: Option<Duration>,
    cancel: CancelToken,
) -> Result<AgentState, AgentError> {
    let deadline = limit.map(|l| core.services().clock.now() + l);
    let result = if core.read(|r| acp::session::buffer_of(r.editor(), id).is_some())? {
        prompt_acp(core, id, text, until, deadline, cancel).await
    } else {
        let delivered = core
            .update(|cx| first_prompt::hold(cx, id, Input::Prompt(Arc::from(text), cancel.clone())))?
            .ok_or(AgentError::NotRunning)?;
        let delivery = held(
            core,
            delivered,
            deadline,
            "The wait timed out. Terminal delivery may still complete",
        )
        .await;
        cancel.check().map_err(CmdError::from)?;
        if let Err(AgentError::Timeout) = delivery {
            return Err(AgentError::PromptTimeout(
                "Terminal startup timed out. The prompt was not sent",
            ));
        }
        after_delivery(core, id, delivery?, until, deadline).await
    };
    match result {
        Err(AgentError::Timeout) => Err(AgentError::PromptTimeout(
            "The wait timed out. The prompt was already sent",
        )),
        result => result,
    }
}

/// A caller that accepts queueing can return before delivery. A ready prompt still has to reach ACP.
async fn prompt_acp(
    core: &AsyncCx,
    id: SessionId,
    text: &str,
    until: Option<&[AgentState]>,
    deadline: Option<Instant>,
    cancel: CancelToken,
) -> Result<AgentState, AgentError> {
    let (waiter, result) = until
        .map(|until| {
            let (done, result) = oneshot::channel();
            let waiter = Waiter {
                until: until.to_vec(),
                done,
            };
            (waiter, result)
        })
        .unzip();
    let sent = core.update(|cx| {
        let session = hub::session(cx.editor(), id).ok_or(AgentError::NotRunning)?;
        if session.state == AgentState::Blocked {
            return Err(blocked(cx.editor(), &session));
        }
        acp::prompt::send(cx, id, text, cancel, waiter)
    })??;
    if sent.queued && until.is_none() {
        return Ok(AgentState::Working);
    }
    held(
        core,
        sent.delivered,
        deadline,
        "The wait timed out. The prompt is still queued and may run later",
    )
    .await?;
    match result {
        Some(result) => {
            held(
                core,
                result,
                deadline,
                "The wait timed out. The prompt was already sent",
            )
            .await
        }
        None => Ok(AgentState::Working),
    }
}

/// The error of a prompt to `session` while it waits for an answer.
fn blocked(ed: &Editor, session: &AgentSession) -> AgentError {
    AgentError::Blocked(format!("{} is blocked: answer it first", session.name(ed)))
}

/// A startup submission can have observed a whole turn before the caller resumes.
async fn after_delivery(
    core: &AsyncCx,
    id: SessionId,
    delivery: Delivery,
    until: Option<&[AgentState]>,
    deadline: Option<Instant>,
) -> Result<AgentState, AgentError> {
    let clock = &core.services().clock;
    let Some(until) = until else {
        let state = match delivery {
            Delivery::Submitted { state, .. } | Delivery::Observed(state) => state,
        };
        return Ok(core.read(|r| hub::state_of(r.editor(), id))?.unwrap_or(state));
    };
    let observed = match delivery {
        Delivery::Observed(state) => state,
        Delivery::Submitted { state, turn } => {
            // A follow-up may still be queued behind work at Enter. Its predecessor's
            // result cannot answer it, even if both state changes arrive in one poll.
            if state == AgentState::Working {
                wait_for(core, id, deadline, |s| {
                    s.turn != turn || !matches!(s.state, AgentState::Working | AgentState::Blocked)
                })
                .await?;
            }
            let effect = clock.now() + EFFECT_TIMEOUT;
            let end = deadline.map_or(effect, |at| at.min(effect));
            match wait_for(core, id, Some(end), |s| s.turn != turn).await {
                Err(AgentError::Timeout) if end == effect => {
                    let label = core
                        .read(|r| hub::name_of(r.editor(), id))?
                        .ok_or(AgentError::NotRunning)?;
                    return Err(AgentError::Stalled(format!(
                        "{label} showed no work within {} s",
                        EFFECT_TIMEOUT.as_secs()
                    )));
                }
                other => other?,
            }
        }
    };
    if until.contains(&observed) {
        return Ok(observed);
    }
    wait_for(core, id, deadline, |s| until.contains(&s.state)).await
}

/// Timing out leaves the prompt queued. Later failures go to the echo area.
async fn held<T>(
    core: &AsyncCx,
    delivered: oneshot::Receiver<Result<T, AgentError>>,
    deadline: Option<Instant>,
    timeout: &'static str,
) -> Result<T, AgentError> {
    let delivered = async { delivered.await.unwrap_or(Err(AgentError::NotRunning)) };
    let Some(at) = deadline else {
        return delivered.await;
    };
    let (delivered, sleep) = (pin!(delivered), pin!(core.sleep_until(at)));
    match future::select(delivered, sleep).await {
        Either::Left((outcome, _)) => outcome,
        Either::Right(_) => Err(AgentError::PromptTimeout(timeout)),
    }
}

pub(crate) fn type_prompt(cx: &mut Cx<'_>, id: SessionId, text: &str) -> Result<(), AgentError> {
    let (b, session) = typed_into(cx.editor(), id)?;
    if &*session.kind == "copilot" {
        manager::send(cx, b, TermInput::Bytes(Arc::from(FOCUS_IN)))?;
    }
    send_paste(cx, id, b, text)
}

/// Recheck the caller's draft and turn on each redraw, then claim Enter at the writer.
pub(crate) async fn submit(
    core: &AsyncCx,
    id: SessionId,
    cancel: &CancelToken,
    validate: impl Fn(&Editor, &AgentSession, &str) -> Result<(), AgentError>,
) -> first_prompt::Delivered {
    use ned_platform::pty::InputFailure;
    // Only a stale receipt guarantees that no byte of Enter has gone out.
    for _ in 0..3 {
        cancel.check().map_err(CmdError::from)?;
        detect::check_foreground(core, id).await?;
        let screen = detect::submission_screen(core, id).await?;
        let (b, delivery, receipt) = core.update(|cx| {
            cancel.check().map_err(CmdError::from)?;
            let ed = cx.editor();
            let (b, session) = typed_into(ed, id)?;
            if !screen.can_submit {
                return Err(blocked(ed, &session));
            }
            validate(ed, &session, screen.text.trim_end_matches(['\n', ' ']))?;
            let receipt = manager::tap_if_current(ed, b, key("RET")?, &screen.terminal, screen.seq, cancel)?;
            let delivery = Delivery::Submitted {
                state: session.state,
                turn: session.turn,
            };
            Ok((b, delivery, receipt))
        })??;
        match receipt.await {
            Err(InputFailure::Stale) => {}
            Err(_) => return Err(AgentError::NotRunning),
            Ok(()) => {
                core.update(|cx| detect::recheck(cx, b))?;
                return Ok(delivery);
            }
        }
    }
    Err(CmdError::from(detect::ReadError::Redrawn).into())
}

/// Recheck at delivery so queued input cannot answer a dialog that opened in the meantime.
fn typed_into(ed: &Editor, id: SessionId) -> Result<(BufferId, AgentSession), AgentError> {
    let session = hub::session(ed, id).ok_or(AgentError::NotRunning)?;
    if session.source == Some(StateSource::Process) {
        return Err(AgentError::NotRunning);
    }
    let b = terminal_of(ed, id)?;
    if session.state == AgentState::Blocked || first_prompt::deferred(ed, id) {
        return Err(blocked(ed, &session));
    }
    Ok((b, session))
}

/// Leaves the input unsubmitted so the user can finish the prompt.
pub fn paste(cx: &mut Cx<'_>, id: SessionId, text: &str) -> Result<(), AgentError> {
    if detect::detected_terminal(cx.editor(), id).is_some() {
        typed_into(cx.editor(), id)?;
    }
    if first_prompt::hold(cx, id, Input::Context(Paste::Text(Arc::from(text)))).is_some() {
        return Ok(());
    }
    paste_now(cx, id, text)
}

pub(crate) fn paste_now(cx: &mut Cx<'_>, id: SessionId, text: &str) -> Result<(), AgentError> {
    let (b, _) = typed_into(cx.editor(), id)?;
    if !text.is_empty()
        && manager::terminal(cx.editor(), b).is_some_and(|terminal| terminal.user_text())
        && !text.starts_with(char::is_whitespace)
    {
        return send_paste(cx, id, b, &format!(" {text}"));
    }
    send_paste(cx, id, b, text)
}

/// Without brackets each line break in a prompt or its context could submit a turn.
fn send_paste(cx: &mut Cx<'_>, id: SessionId, b: BufferId, text: &str) -> Result<(), AgentError> {
    let input = if text.contains(['\r', '\n']) {
        TermInput::BracketedPaste(Arc::from(text))
    } else {
        TermInput::Paste(Arc::from(text))
    };
    manager::send(cx, b, input)?;
    hub::touch(cx.editor(), id);
    Ok(())
}

pub fn key(spec: &str) -> Result<KeyInput, CmdError> {
    let ned = herdr_key(spec).unwrap_or_else(|| spec.to_owned());
    let mut keys = KeyInput::try_spec(&ned).map_err(|err| CmdError::user(format!("No key {spec}: {err}")))?;
    if keys.len() != 1 {
        return Err(CmdError::user(format!("{spec} is not one key")));
    }
    Ok(keys.remove(0))
}

fn herdr_key(spec: &str) -> Option<String> {
    let lower = spec.to_ascii_lowercase();
    let named = match lower.as_str() {
        "enter" | "return" => "RET",
        "esc" | "escape" => "ESC",
        "tab" => "TAB",
        "shift+tab" | "backtab" => "<backtab>",
        "space" => "SPC",
        "backspace" => "<backspace>",
        "delete" => "<delete>",
        "up" | "down" | "left" | "right" | "home" | "end" | "pageup" | "pagedown" => {
            return Some(format!("<{lower}>"));
        }
        "minus" => "-",
        "plus" => "+",
        _ => {
            if let Some(n) = lower.strip_prefix('f').filter(|n| n.parse::<u8>().is_ok()) {
                return Some(format!("<f{n}>"));
            }
            let (mods, last) = lower.rsplit_once('+')?;
            let mut out = String::new();
            for m in mods.split('+') {
                out.push_str(match m {
                    "ctrl" | "control" => "C-",
                    "alt" | "meta" => "M-",
                    "shift" => "S-",
                    "super" => "s-",
                    _ => return None,
                });
            }
            out.push_str(&herdr_key(last).unwrap_or_else(|| last.to_owned()));
            return Some(out);
        }
    };
    Some(named.to_owned())
}

/// Validate all keys before sending any.
pub fn send_keys(cx: &mut Cx<'_>, id: SessionId, keys: &[String]) -> Result<(), CmdError> {
    let b = terminal_of(cx.editor(), id)?;
    let keys: Vec<KeyInput> = keys.iter().map(|k| key(k)).collect::<Result<_, _>>()?;
    for key in keys {
        manager::send(cx, b, TermInput::Key(key))?;
    }
    hub::touch(cx.editor(), id);
    detect::recheck(cx, b);
    Ok(())
}

fn terminal_of(ed: &Editor, id: SessionId) -> Result<BufferId, CmdError> {
    let why = match hub::surface_of(ed, id).ok_or_else(hub::gone)? {
        Surface::Terminal(b) => return Ok(b),
        Surface::Acp(_) => "runs through ACP: it takes prompts, not keys",
        Surface::External => "runs outside ned",
    };
    let name = hub::name_of(ed, id).unwrap_or_default();
    Err(CmdError::user(format!("{name} {why}")))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// The terminal screen or visible ACP transcript, soft wraps joined.
    Visible,
    /// The last N terminal rows or ACP transcript lines.
    Recent(u32),
    /// Join terminal soft wraps. ACP transcript lines already have no soft wraps.
    RecentUnwrapped(u32),
    /// The terminal screen used for detection.
    Detection,
}

impl Source {
    pub fn named(name: &str, lines: Option<u32>) -> Option<Source> {
        let lines = lines.unwrap_or(RECENT_LINES);
        Some(match name {
            "visible" => Source::Visible,
            "recent" => Source::Recent(lines),
            "recent-unwrapped" => Source::RecentUnwrapped(lines),
            "detection" => Source::Detection,
            _ => return None,
        })
    }
}

pub async fn read(core: &AsyncCx, id: SessionId, source: Source) -> Result<String, CmdError> {
    if let Some(b) = core.read(|r| acp::session::buffer_of(r.editor(), id))? {
        return core.update(|cx| match source {
            Source::Recent(n) | Source::RecentUnwrapped(n) => {
                acp::buffer::transcript_tail(cx.editor(), b, n).ok_or_else(hub::gone)
            }
            Source::Visible => acp::buffer::visible_transcript(cx.editor(), b)
                .ok_or_else(|| CmdError::user("No window shows this conversation. Use recent to read it")),
            Source::Detection => Err(CmdError::user(
                "Detection requires a terminal. Use recent for ACP",
            )),
        })?;
    }
    let shared = core.read(|r| {
        let ed = r.editor();
        terminal_of(ed, id).and_then(|b| manager::terminal(ed, b).ok_or_else(hub::gone))
    })??;
    let mut text = core
        .services()
        .cpu
        .run(Prio::Io, CancelToken::detached(), move |_| match source {
            Source::Detection | Source::Visible => detect::read_screen(&shared),
            Source::Recent(n) | Source::RecentUnwrapped(n) => {
                let unwrap = matches!(source, Source::RecentUnwrapped(_));
                detect::read_settled(|| detect::read_rows(&shared, Some(n), unwrap))
            }
        })
        .await
        .map_err(|_| CmdError::Cancelled)??;
    if source != Source::Detection {
        text.truncate(text.trim_end_matches(['\n', ' ']).len());
    }
    Ok(text)
}

/// The launching agent may drive the new session without further approval.
pub fn launch(cx: &mut Cx<'_>, spec: AgentSpec, by: Option<SessionId>) -> Result<SessionId, CmdError> {
    let id = hub::start(cx, spec)?;
    if let Some(by) = by {
        hub::set_starter(cx.editor(), id, by);
    }
    Ok(id)
}

/// An unrecognized screen must show stable input even after the queue's startup deadline.
pub async fn ready(core: &AsyncCx, id: SessionId, limit: Duration) -> Result<(), AgentError> {
    let clock = &core.services().clock;
    let deadline = clock.now() + limit;
    let ready = [
        AgentState::Unknown,
        AgentState::Idle,
        AgentState::Done,
        AgentState::Error,
        AgentState::Blocked,
    ];
    loop {
        let left = deadline.saturating_duration_since(clock.now());
        if left.is_zero() {
            return Err(AgentError::Timeout);
        }
        let state = wait(core, id, &ready, Some(left)).await?;
        if matches!(state, AgentState::Blocked | AgentState::Error) {
            let label = core.read(|r| hub::name_of(r.editor(), id))?;
            return Err(AgentError::NotReady(format!(
                "{} is {} during its start",
                label.unwrap_or_default(),
                state.name()
            )));
        }
        let input = pin!(first_prompt::shows_input(core, id));
        let timeout = pin!(core.sleep_until(deadline));
        match future::select(input, timeout).await {
            Either::Left((result, _)) => {
                if result? {
                    return Ok(());
                }
            }
            Either::Right(_) => return Err(AgentError::Timeout),
        }
    }
}

pub fn info(ed: &Editor, session: &AgentSession, now: Instant) -> AgentInfo {
    let (surface, buffer) = match session.surface {
        Surface::Terminal(b) => ("terminal", Some(b)),
        Surface::Acp(b) => ("acp", Some(b)),
        Surface::External => ("external", None),
    };
    let words = |argv: &[OsString]| argv.iter().map(|w| w.to_string_lossy().into_owned()).collect();
    AgentInfo {
        session: session.id.to_wire(),
        kind: session.kind.to_string(),
        name: session.name(ed),
        state: session.state.name().to_owned(),
        reason: session.reason.as_deref().map(str::to_owned),
        wait_for: session.wait_for.map(|w| w.name().to_owned()),
        source: session.source.map(|s| s.name().to_owned()),
        surface: surface.to_owned(),
        buffer: buffer.map(WireId::to_wire),
        project: session.project.as_ref().map(|p| p.to_string_lossy().into_owned()),
        native_id: session.native_id.as_deref().map(str::to_owned),
        turn: session.turn,
        request: session.request,
        seen: session.seen,
        since_ms: u64::try_from(now.saturating_duration_since(session.since).as_millis()).unwrap_or(u64::MAX),
        resume: session.resume.as_ref().map(|r| words(&r.argv)),
        checkpoints: u64::try_from(session.checkpoints.len()).unwrap_or(u64::MAX),
    }
}

pub fn describe(ed: &Editor, session: &AgentSession, now: Instant) -> Json {
    serde_json::to_value(info(ed, session, now)).unwrap_or(Json::Null)
}

pub use ned_api_proto::methods::AgentSessionRef as SessionRef;

pub fn resolve(ed: &Editor, r: &SessionRef) -> Option<SessionId> {
    match r {
        SessionRef::Wire(wire) => SessionId::from_wire(*wire).filter(|id| hub::state_of(ed, *id).is_some()),
        SessionRef::Name(name) => {
            let mut found = named(ed, name);
            let first = found.next()?;
            found.next().is_none().then_some(first.id)
        }
    }
}

fn named<'a>(ed: &'a Editor, name: &'a str) -> impl Iterator<Item = &'a AgentSession> + 'a {
    hub::each(ed).filter(move |s| s.name(ed) == name)
}

/// Only strict callers get an explicit ambiguity error.
fn resolve_for(ed: &Editor, r: &SessionRef, strict: bool) -> Result<SessionId, RpcError> {
    if strict && let Some(err) = ambiguity(ed, r) {
        return Err(err);
    }
    resolve(ed, r).ok_or_else(|| {
        let mut error = AgentError::NotRunning.rpc();
        if let SessionRef::Name(name) = r
            && named(ed, name).next().is_none()
        {
            error.message =
                format!("No agent named {name:?} is running. Use `ned agent list` to see the names.");
        }
        error
    })
}

fn ambiguity(ed: &Editor, r: &SessionRef) -> Option<RpcError> {
    let SessionRef::Name(name) = r else {
        return None;
    };
    named(ed, name).nth(1).is_some().then(|| {
        RpcError::invalid_params(format!(
            "{name} names several agent sessions: name one by its id (agent.list)"
        ))
    })
}

/// Resolve once so a rename cannot redirect the call while the user decides.
fn vet_session(
    ed: &Editor,
    method: &str,
    r: &SessionRef,
    caller: Option<SessionId>,
) -> Result<(SessionId, Option<Subject>), RpcError> {
    let id = resolve_for(ed, r, true)?;
    let own = caller.is_some() && hub::started_by(ed, id) == caller;
    let subject = (!own).then(|| {
        let label = hub::name_of(ed, id).unwrap_or_default();
        Subject::new(&format!("{method} {label} (session {})", id.to_wire()))
    });
    Ok((id, subject))
}

/// Default to hidden for agent callers to avoid taking the user's windows.
fn start_spec(ed: &Editor, p: AgentStartParams, agent: bool) -> Result<AgentSpec, RpcError> {
    let placement = match p.placement.as_deref() {
        Some(name) => Some(
            hub::placement_named(name)
                .ok_or_else(|| RpcError::invalid_params(format!("no placement {name}")))?,
        ),
        None if agent => Some(Placement::Hidden),
        None => None,
    };
    if p.cwd.as_deref().is_some_and(|dir| !Path::new(dir).is_absolute()) {
        return Err(RpcError::invalid_params("cwd must be an absolute directory"));
    }
    if !p.argv.is_empty() && !p.args.is_empty() {
        return Err(RpcError::invalid_params(
            "give args, which follow the agent's program, or argv, the whole command line",
        ));
    }
    let request = Request {
        kind: p.kind.map(|k| Arc::from(k.as_str())),
        argv: p.argv.into_iter().map(OsString::from).collect(),
        cwd: p.cwd.map(PathBuf::from),
        project: None,
        placement,
    };
    let mut spec = hub::spec_for(ed, request).map_err(|e| failure(&e))?;
    if !p.args.is_empty() {
        spec.argv = std::iter::once(detect::executable(&spec.kind).to_owned())
            .chain(p.args)
            .map(OsString::from)
            .collect();
    }
    Ok(spec)
}

/// Keep the approved command and directory even if the selected window changes.
async fn vet_start(cx: &MethodCx, params: &mut Option<RawJson>) -> Result<Subject, RpcError> {
    let mut bound: Map<String, Json> = decode(params.clone())?;
    let p: AgentStartParams = decode(params.take())?;
    let (spec, kind, argv) = cx
        .core
        .call("ned-api agent check", move |cx| {
            let ed = cx.editor();
            let spec = start_spec(ed, p, true)?;
            let (kind, argv) = hub::command(ed, &spec).map_err(|e| failure(&e))?;
            Ok::<_, RpcError>((spec, kind, argv))
        })
        .await
        .map_err(gone)??;
    let cwd = spec
        .cwd
        .to_str()
        .ok_or_else(|| RpcError::invalid_params("name the directory to start in"))?;
    bound.insert("kind".to_owned(), json!(&*spec.kind));
    bound.insert("cwd".to_owned(), json!(cwd));
    *params = Some(encode(&bound)?);
    let words: Vec<String> = argv
        .iter()
        .map(|word| ShellKind::Posix.quote(&word.to_string_lossy()))
        .collect();
    Ok(Subject::new(&format!("{} {kind}", AgentStart::NAME))
        .with_detail(&format!("{}  in {cwd}", words.join(" "))))
}

fn states(names: Option<&[String]>, default: &[AgentState]) -> Result<Vec<AgentState>, RpcError> {
    match names {
        None | Some([]) => Ok(default.to_vec()),
        Some(names) => names
            .iter()
            .map(|n| AgentState::parse(n).ok_or_else(|| RpcError::invalid_params(format!("no state {n}"))))
            .collect(),
    }
}

type Answer<M> = LocalBoxFuture<'static, Result<<M as WireMethod>::Result, RpcError>>;

type Body<M> = fn(AsyncCx, Called, <M as WireMethod>::Params) -> Answer<M>;

#[derive(Clone, Copy, Debug)]
struct Called {
    session: Option<SessionId>,
    agent: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Vet {
    Policy,
    /// Only sessions started by the caller bypass the permission prompt.
    OwnSession,
    Command,
}

struct Method<M: WireMethod> {
    agent: Policy,
    vet: Vet,
    body: Body<M>,
}

impl<M> ApiMethod for Method<M>
where
    M: WireMethod + 'static,
    M::Params: Send,
    M::Result: Send,
{
    fn spec(&self) -> MethodSpec {
        MethodSpec {
            name: M::NAME,
            doc: M::DOC,
            exec: Exec::Task,
            mutates: false,
            agent: self.agent,
        }
    }

    fn call(&self, cx: MethodCx, params: Option<RawJson>) -> BoxFuture<'static, Result<RawJson, RpcError>> {
        let body = self.body;
        Box::pin(async move {
            let params: M::Params = decode(params)?;
            let called = Called {
                session: cx.caller.session,
                agent: cx.caller.class == CallerClass::Agent,
            };
            let result = cx
                .core
                .spawn_call(Origin::Api(cx.caller.id), move |core| body(core, called, params))
                .await
                .map_err(gone)??;
            encode(&result)
        })
    }

    fn agent_check<'a>(
        &self,
        cx: MethodCx,
        params: &'a mut Option<RawJson>,
    ) -> BoxFuture<'a, Result<Option<Subject>, RpcError>> {
        let vet = self.vet;
        Box::pin(async move {
            match vet {
                _ if cx.caller.class != CallerClass::Agent => return Ok(None),
                Vet::Policy => return Ok(None),
                Vet::Command => return vet_start(&cx, params).await.map(Some),
                Vet::OwnSession => {}
            }
            let mut bound: Map<String, Json> = decode(params.clone())?;
            // Every method an agent drives a session with names it as `AgentTarget` does.
            let target: AgentTarget = decode(params.take())?;
            let caller = cx.caller.session;
            let (id, subject) = cx
                .core
                .call("ned-api agent check", move |cx| {
                    vet_session(cx.editor(), M::NAME, &target.session, caller)
                })
                .await
                .map_err(gone)??;
            bound.insert("session".to_owned(), Json::from(id.to_wire()));
            *params = Some(encode(&bound)?);
            Ok(subject)
        })
    }
}

fn target(core: &AsyncCx, r: &SessionRef, strict: bool) -> Result<SessionId, RpcError> {
    core.read(|rd| resolve_for(rd.editor(), r, strict))
        .map_err(busy)?
}

/// Agents can report only on their own session. Other callers must name one.
fn reported(core: &AsyncCx, r: Option<&SessionRef>, called: Called) -> Result<SessionId, RpcError> {
    let denied = || {
        RpcError::new(
            ErrorKind::PermissionDenied,
            "an agent reports only about its own session",
        )
    };
    match (called.agent, called.session, r) {
        (true, Some(own), None) => Ok(own),
        (true, Some(own), Some(r)) => {
            let id = target(core, r, true)?;
            if id == own { Ok(id) } else { Err(denied()) }
        }
        (true, None, _) => Err(denied()),
        (false, _, Some(r)) => target(core, r, false),
        (false, _, None) => Err(RpcError::invalid_params("name the session the report is about")),
    }
}

fn state_answer(core: &AsyncCx, id: SessionId) -> Result<AgentStateResult, RpcError> {
    let state = core
        .read(|r| hub::state_of(r.editor(), id))
        .map_err(busy)?
        .ok_or_else(|| AgentError::NotRunning.rpc())?;
    Ok(state_result(id, state))
}

fn state_result(id: SessionId, state: AgentState) -> AgentStateResult {
    AgentStateResult {
        session: id.to_wire(),
        state: state.name().to_owned(),
    }
}

fn info_answer(core: &AsyncCx, id: SessionId) -> Result<AgentInfo, RpcError> {
    let now = core.services().clock.now();
    core.read(|r| hub::session(r.editor(), id).map(|s| info(r.editor(), &s, now)))
        .map_err(busy)?
        .ok_or_else(|| AgentError::NotRunning.rpc())
}

/// A failed readiness wait can leave a live session. Include its id.
pub(crate) fn with_session(mut err: RpcError, id: SessionId) -> RpcError {
    let mut data = match err.data.take() {
        Some(Json::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    data.insert("session".to_owned(), json!(id.to_wire()));
    err.data = Some(Json::Object(data));
    err
}

fn list(core: AsyncCx, _: Called, _: Empty) -> Answer<AgentList> {
    Box::pin(async move {
        let now = core.services().clock.now();
        core.read(|r| {
            let ed = r.editor();
            AgentListResult {
                sessions: hub::sessions(ed).iter().map(|s| info(ed, s, now)).collect(),
            }
        })
        .map_err(busy)
    })
}

fn get(core: AsyncCx, _: Called, p: AgentTarget) -> Answer<AgentGet> {
    Box::pin(async move {
        let id = target(&core, &p.session, false)?;
        info_answer(&core, id)
    })
}

fn start_method(core: AsyncCx, called: Called, p: AgentStartParams) -> Answer<AgentStart> {
    Box::pin(async move {
        let (waits, timeout) = (p.wait.unwrap_or(true), p.timeout_ms);
        let id = core
            .update(|cx| {
                let spec = start_spec(cx.editor(), p, called.agent)?;
                launch(cx, spec, called.session).map_err(|e| failure(&e))
            })
            .map_err(busy)??;
        if waits {
            let limit = timeout.map_or(READY_TIMEOUT, Duration::from_millis);
            ready(&core, id, limit)
                .await
                .map_err(|e| with_session(e.rpc(), id))?;
        }
        info_answer(&core, id)
    })
}

fn prompt_method(core: AsyncCx, called: Called, p: AgentPromptParams) -> Answer<AgentPrompt> {
    Box::pin(async move {
        let id = target(&core, &p.session, called.agent)?;
        let until = p.wait.then(|| states(p.until.as_deref(), &SETTLED)).transpose()?;
        let limit = p.timeout_ms.map(Duration::from_millis);
        let state = send_prompt(&core, id, &p.text, until.as_deref(), limit, CancelToken::never())
            .await
            .map_err(|e| e.rpc())?;
        Ok(state_result(id, state))
    })
}

fn wait_method(core: AsyncCx, _: Called, p: AgentWaitParams) -> Answer<AgentWait> {
    Box::pin(async move {
        let id = target(&core, &p.session, false)?;
        let until = states(p.until.as_deref(), &SETTLED)?;
        let state = wait(&core, id, &until, p.timeout_ms.map(Duration::from_millis))
            .await
            .map_err(|e| e.rpc())?;
        Ok(state_result(id, state))
    })
}

fn read_method(core: AsyncCx, _: Called, p: AgentReadParams) -> Answer<AgentRead> {
    Box::pin(async move {
        let id = target(&core, &p.session, false)?;
        let name = p.source.as_deref().unwrap_or("recent");
        let source = Source::named(name, p.lines)
            .ok_or_else(|| RpcError::invalid_params(format!("no source {name}")))?;
        let text = read(&core, id, source).await.map_err(|e| failure(&e))?;
        Ok(AgentReadResult { text })
    })
}

fn keys_method(core: AsyncCx, called: Called, p: AgentSendKeysParams) -> Answer<AgentSendKeys> {
    Box::pin(async move {
        let id = target(&core, &p.session, called.agent)?;
        core.update(|cx| send_keys(cx, id, &p.keys))
            .map_err(busy)?
            .map_err(|e| failure(&e))?;
        Ok(Empty {})
    })
}

fn cancel_method(core: AsyncCx, called: Called, p: AgentTarget) -> Answer<AgentCancel> {
    Box::pin(async move {
        let id = target(&core, &p.session, called.agent)?;
        core.update(|cx| hub::cancel(cx, id))
            .map_err(busy)?
            .map_err(|e| failure(&e))?;
        Ok(Empty {})
    })
}

fn explain_method(core: AsyncCx, _: Called, p: AgentTarget) -> Answer<AgentExplain> {
    Box::pin(async move {
        let id = target(&core, &p.session, false)?;
        let explained = detect::explain_session(&core, id)
            .await
            .map_err(|e| failure(&e))?;
        serde_json::from_value(explained.to_json()).map_err(RpcError::internal)
    })
}

fn report_method(core: AsyncCx, called: Called, p: AgentReportParams) -> Answer<AgentReport> {
    Box::pin(async move {
        let state = AgentState::parse(&p.state)
            .ok_or_else(|| RpcError::invalid_params(format!("no state {}", p.state)))?;
        let id = reported(&core, p.session.as_ref(), called)?;
        let wait_for = WaitFor::reported(state, p.wait_for.as_deref()).map_err(RpcError::invalid_params)?;
        let report = StateReport {
            session: id,
            source: StateSource::Hooks,
            state,
            reason: p.reason.map(|r| Arc::from(r.as_str())),
        };
        core.update(|cx| hub::report_request(cx, report, wait_for, p.request_id.map(Arc::from)))
            .map_err(busy)?
            .map_err(|e| failure(&e))?;
        state_answer(&core, id)
    })
}

fn native_method(core: AsyncCx, called: Called, p: AgentReportSessionParams) -> Answer<AgentReportSession> {
    Box::pin(async move {
        if p.native_id.is_empty() {
            return Err(RpcError::invalid_params("native_id is empty"));
        }
        if p.native_id.starts_with('-') {
            return Err(RpcError::invalid_params(
                "native_id starts with `-`: the agent would resume with an option instead of a session",
            ));
        }
        let id = reported(&core, p.session.as_ref(), called)?;
        core.update(|cx| {
            if let Some(dir) = p.cwd.as_deref() {
                let dir = hub::reported_cwd(cx.editor(), Some(id), Path::new(dir))
                    .ok_or_else(|| RpcError::invalid_params("cwd must be an absolute directory"))?;
                hub::set_cwd(cx, id, &dir);
            }
            hub::link_native(cx, id, &p.native_id);
            Ok::<_, RpcError>(())
        })
        .map_err(busy)??;
        info_answer(&core, id)
    })
}

fn release_method(core: AsyncCx, called: Called, p: AgentReleaseParams) -> Answer<AgentRelease> {
    Box::pin(async move {
        let id = reported(&core, p.session.as_ref(), called)?;
        core.update(|cx| hub::withdraw(cx, id, StateSource::Hooks))
            .map_err(busy)?;
        state_answer(&core, id)
    })
}

/// A wrapper can identify its agent with `NED_AGENT=claude fence -- claude`.
pub const AGENT_HINT: &str = "NED_AGENT";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JobMember {
    pub pid: u32,
    pub argv: Vec<OsString>,
    pub exe: Option<PathBuf>,
}

/// Higher values win when several processes in one foreground job look like agents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Sureness {
    Script = 1,
    Program = 2,
    /// The program renamed itself to the agent (`argv[0]` names it, its executable does not).
    Renamed = 3,
}

fn member_agent(member: &JobMember, known: &dyn Fn(&str) -> Option<String>) -> Option<(String, Sureness)> {
    let executable = member
        .exe
        .as_ref()
        .and_then(|exe| detect::identify::identify(&[exe.as_os_str().to_owned()], known));
    let direct = member
        .argv
        .first()
        .and_then(|word| detect::identify::identify(std::slice::from_ref(word), known));
    let Some(direct) = direct else {
        return executable.map(|name| (name, Sureness::Program)).or_else(|| {
            detect::identify::identify(&member.argv, known).map(|name| (name, Sureness::Script))
        });
    };
    let exe_names_it = executable.as_ref() == Some(&direct);
    let sure = if member.exe.is_none() || exe_names_it {
        Sureness::Program
    } else {
        Sureness::Renamed
    };
    Some((direct, sure))
}

/// A known hint wins. Break ties in confidence by group leader, then earliest member.
pub fn identify_job(
    leader: u32,
    members: &[JobMember],
    hint: Option<&str>,
    known: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    identify_job_member(leader, members, hint, known).map(|(name, _)| name)
}

/// Keeps the PID of the executable or wrapper that supplied the identity.
pub(crate) fn identify_job_member(
    leader: u32,
    members: &[JobMember],
    hint: Option<&str>,
    known: &dyn Fn(&str) -> Option<String>,
) -> Option<(String, u32)> {
    let named = hint.and_then(|s| {
        let name = s.trim();
        detect::identify::agent(name)
            .map(|a| a.label.to_owned())
            .or_else(|| known(name))
    });
    let found = members
        .iter()
        .enumerate()
        .filter_map(|(at, m)| {
            member_agent(m, known).map(|(agent, sure)| (sure, m.pid == leader, at, agent, m.pid))
        })
        .filter(|(_, _, _, agent, _)| named.as_ref().is_none_or(|name| name == agent))
        .max_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)).then(b.2.cmp(&a.2)))
        .map(|(_, _, _, agent, pid)| (agent, pid));
    found.or_else(|| named.map(|name| (name, leader)))
}

pub(crate) fn rename_target(ed: &Editor, id: SessionId) -> Result<BufferId, CmdError> {
    let session = hub::session(ed, id).ok_or_else(hub::gone)?;
    session.surface.buffer().ok_or_else(|| {
        CmdError::user(format!(
            "{} runs outside ned; it has no buffer to rename",
            session.name(ed)
        ))
    })
}

pub fn rename(cx: &mut Cx<'_>, id: SessionId, name: &str) -> Result<Arc<str>, CmdError> {
    let b = rename_target(cx.editor(), id)?;
    ned_core::buffer::name::rename(cx.editor(), b, name)
}

fn rename_method(core: AsyncCx, called: Called, p: AgentRenameParams) -> Answer<AgentRename> {
    Box::pin(async move {
        let id = target(&core, &p.session, called.agent)?;
        core.update(|cx| rename(cx, id, &p.name))
            .map_err(busy)?
            .map_err(|e| failure(&e))?;
        info_answer(&core, id)
    })
}

fn register<M>(reg: &mut Registrar<'_>, agent: Policy, vet: Vet, body: Body<M>)
where
    M: WireMethod + 'static,
    M::Params: Send,
    M::Result: Send,
{
    reg.api_method(erase(Method::<M> { agent, vet, body }));
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    register::<AgentList>(reg, Policy::Allow, Vet::Policy, list);
    register::<AgentGet>(reg, Policy::Allow, Vet::Policy, get);
    register::<AgentStart>(reg, Policy::Prompt, Vet::Command, start_method);
    register::<AgentPrompt>(reg, Policy::Allow, Vet::OwnSession, prompt_method);
    register::<AgentWait>(reg, Policy::Allow, Vet::Policy, wait_method);
    register::<AgentRead>(reg, Policy::Allow, Vet::Policy, read_method);
    register::<AgentSendKeys>(reg, Policy::Allow, Vet::OwnSession, keys_method);
    register::<AgentCancel>(reg, Policy::Allow, Vet::OwnSession, cancel_method);
    register::<AgentExplain>(reg, Policy::Allow, Vet::Policy, explain_method);
    register::<AgentReport>(reg, Policy::Allow, Vet::Policy, report_method);
    register::<AgentReportSession>(reg, Policy::Allow, Vet::Policy, native_method);
    register::<AgentRelease>(reg, Policy::Allow, Vet::Policy, release_method);
    register::<AgentRename>(reg, Policy::Allow, Vet::OwnSession, rename_method);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_reads_restart_after_redraws_but_stop_on_a_bad_page_or_continuous_output() {
        use detect::ReadError::{Page, Redrawn};

        let mut snapshots = [Err(Redrawn), Err(Redrawn), Ok("latest".to_owned())].into_iter();
        assert_eq!(
            detect::read_settled(|| snapshots.next().unwrap()).unwrap(),
            "latest"
        );
        let mut failed = [Err::<String, _>(Page)].into_iter();
        assert!(detect::read_settled(|| failed.next().unwrap()).is_err());
        let mut streaming = 0;
        assert!(
            detect::read_settled(|| {
                streaming += 1;
                assert!(streaming <= 4);
                Err::<String, _>(Redrawn)
            })
            .is_err()
        );
        assert_eq!(streaming, 4);
    }

    fn member(pid: u32, argv: &[&str], exe: Option<&str>) -> JobMember {
        JobMember {
            pid,
            argv: argv.iter().map(OsString::from).collect(),
            exe: exe.map(PathBuf::from),
        }
    }

    #[test]
    fn a_job_names_its_agent_beyond_its_leader() {
        let none = |_: &str| None;
        let wrapper = [
            member(10, &["npx", "@anthropic-ai/claude-code"], Some("/usr/bin/node")),
            member(
                11,
                &["node", "/n/node_modules/@anthropic-ai/claude-code/cli.js"],
                Some("/usr/bin/node"),
            ),
        ];
        assert_eq!(
            identify_job(10, &wrapper, None, &none).as_deref(),
            Some("claude"),
            "a member's script"
        );
        assert_eq!(
            identify_job(4, &[member(4, &[], Some(r"C:\bin\copilot.exe"))], None, &none).as_deref(),
            Some("copilot")
        );
        let script = [
            member(20, &["bash", "./run-agent.sh"], Some("/usr/bin/bash")),
            member(21, &["codex", "--model", "x"], Some("/usr/lib/codex/codex")),
        ];
        assert_eq!(
            identify_job(20, &script, None, &none).as_deref(),
            Some("codex"),
            "a member program"
        );
        let renamed = [
            member(
                30,
                &["node", "/x/node_modules/@openai/codex/bin/codex.js"],
                Some("/usr/bin/node"),
            ),
            member(31, &["claude"], Some("/usr/bin/node")),
        ];
        assert_eq!(
            identify_job(30, &renamed, None, &none).as_deref(),
            Some("claude"),
            "renamed beats a script"
        );
        let two = [member(41, &["codex"], None), member(40, &["claude"], None)];
        assert_eq!(
            identify_job(40, &two, None, &none).as_deref(),
            Some("claude"),
            "the leader among equals"
        );
        assert_eq!(
            identify_job(
                40,
                &[member(40, &["fence", "--", "x"], None)],
                Some("claude"),
                &none
            )
            .as_deref(),
            Some("claude"),
            "the hint"
        );
        assert_eq!(
            identify_job(40, &[member(40, &["bash"], None)], Some("nonsense"), &none),
            None
        );
        let known = |name: &str| (name == "toy").then(|| "toy".to_owned());
        assert_eq!(
            identify_job(1, &[member(1, &["sh"], None)], Some("toy"), &known).as_deref(),
            Some("toy")
        );
    }

    #[test]
    fn a_multiline_prompt_needs_bracketed_paste_before_any_line_is_sent() {
        use first_prompt::tests::{recorded, recorder, report, terminals};

        let mut h = terminals();
        let spec = recorder(&h, manager::Placement::Hidden);
        let id = h.update(|cx| hub::start(cx, spec)).expect("agent");
        assert_eq!(recorded(&mut h, ""), "");
        report(&mut h, id, AgentState::Idle);
        for text in ["one\ntwo", "one\rtwo", "one\r\ntwo"] {
            let result = h.run("prompt", move |core| async move {
                prompt(&core, id, text, None).await
            });
            let err = result.expect("refused before Enter").expect_err("plain input");
            assert!(err.cmd().to_string().contains("bracketed paste"));
        }
        h.advance(SUBMIT_DELAY);
        h.update(|cx| {
            let b = hub::surface_of(cx.editor(), id)
                .and_then(Surface::buffer)
                .expect("terminal");
            manager::send(cx, b, TermInput::Text("end".into()))
        })
        .expect("still accepts input");
        assert_eq!(recorded(&mut h, "end"), "end");
        h.update(|cx| hub::kill(cx, id)).expect("stop");
    }

    #[test]
    fn a_short_turn_observed_during_delivery_needs_no_second_start() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let id = h.update(|cx| {
            let b = cx.editor().buffers.by_name("scratch").expect("scratch");
            let id = hub::attach(cx, b, "claude".into());
            for state in [AgentState::Working, AgentState::Done] {
                hub::report(
                    cx,
                    hub::StateReport {
                        session: id,
                        source: StateSource::Hooks,
                        state,
                        reason: None,
                    },
                )
                .expect("report");
            }
            id
        });
        let result = h.run("wait", move |core| async move {
            let delivery = Delivery::Observed(AgentState::Working);
            after_delivery(&core, id, delivery, Some(&[AgentState::Done]), None).await
        });
        assert!(matches!(result, Some(Ok(AgentState::Done))), "{result:?}");
    }
}
