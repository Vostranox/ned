// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Each session owns one adapter job at a time. Its connection runs on the services runtime.
//! The core submits commands without waiting and applies deltas in order.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_client_protocol_schema::v1::{
    AuthMethodId, EnvVariable, Implementation, McpServer, McpServerStdio, ReadTextFileRequest,
    ReadTextFileResponse, WriteTextFileRequest, WriteTextFileResponse,
};
use futures_util::future::BoxFuture;
use ned_acp::client::{AcpClient, ClientCaps, PermissionAsk, PermissionKey, Withdrawn};
use ned_acp::conn::{
    AcpHandle, Command, ConnConfig, DELTA_LIMITS, Delta, Deltas, EndReason, Ready, Started, TurnEnd,
};
use ned_acp::decode::Stop;
use ned_acp::process;
use ned_api::server::identity::{self, Grant, Registration, Roles};
use ned_api::server::policy::CallerClass;
use ned_base::{BufferId, CancelToken, ErrorKind, Prio, SessionId};
use ned_core::command::args::cancellable;
use ned_core::files::visit::abbreviate;
use ned_core::project::ask::{self, Use};
use ned_core::project::{config, root};
use ned_core::prompt::Asker;
use ned_core::redisplay::modeline::WorkerActivity;
use ned_core::runtime::TaskScope;
use ned_core::runtime::inbox::CoreSender;
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_proc::{JobError, JobHandle, Owner};
use ned_rpc::{Offload, RpcError};
use ned_term::manager::{self, Placement};

use super::buffer::first_line;
use super::fs::{Files, Review};
use super::launch::Adapter;
use super::permission::Question;
use super::prompt::Queued;
use super::{
    auth, buffer, checkpoint, commands, elicitation, fs, launch, options, permission, preferences, prompt,
    sessions, status, trust,
};
use crate::context;
use crate::git::Place;
use crate::hub::{self, AgentSpec, StateReport};
use crate::review::proposal::withdraw;
use crate::session::{AgentState, StateSource, Surface, WaitFor};

/// Give the adapter time to close its session and exit after stdin closes.
const CLOSE_WAIT: Duration = Duration::from_millis(1500);

const SERVER_WAIT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Starting,
    /// Includes time waiting for the user to answer the login question.
    LoggingIn,
    /// Terminal login closes the connection. Success starts a new one.
    LoginTerminal(BufferId),
    Ready,
    Ended,
}

pub(crate) struct Link {
    /// Ignore late events from earlier connections of the same session.
    pub(crate) conn: u64,
    pub(crate) adapter: Adapter,
    job: JobHandle,
    pub(crate) handle: AcpHandle,
    pub(crate) identity: Option<Identity>,
    pub(crate) phase: Phase,
    pub(super) activity: Option<WorkerActivity>,
    /// Stopping the session cancels a pending or open login question.
    pub(crate) questions: CancelToken,
    pub(super) last_edit: Option<Instant>,
    /// The user asked to see the pending login while keeping the draft.
    pub(super) login_requested: bool,
    pub(crate) started: Option<Box<Started>>,
    pub(crate) ready: Option<Ready>,
    pub(crate) title: Option<Arc<str>>,
    pub(crate) reply: super::reply::Reply,
    pub(super) commands: commands::Commands,
    pub(super) preferences: preferences::Pending,
    pub(super) changing: Option<options::Change>,
    /// A requested mode was refused. Only a deliberate mode choice clears this.
    pub(super) mode_warning: Option<String>,
    pub(crate) turn: Option<Turn>,
    pub(crate) next: Option<Queued>,
    pub(crate) asked: VecDeque<Question>,
    pub(super) forms: VecDeque<elicitation::Pending>,
    /// An asynchronous question can stay open across the end of a turn.
    pub(super) after_forms: Option<(AgentState, Option<String>)>,
    /// Keep the time of a withdrawal too, since it can leave a different banner alone.
    pub(super) question_changed: Option<Instant>,
    pub(crate) reviews: Vec<Review>,
    asked_so_far: u64,
}

impl Link {
    pub(super) fn awaiting_login(&self) -> bool {
        self.phase == Phase::LoggingIn && self.activity.is_none()
    }

    pub(crate) fn number(&mut self) -> u64 {
        self.asked_so_far += 1;
        self.asked_so_far
    }
}

#[derive(Default)]
pub(crate) struct Turn {
    pub(super) preparing: Option<checkpoint::Pending>,
    /// Keep the prompt through capture and dispatch until the connection starts the turn.
    pub(super) undelivered: Option<Queued>,
    pub(super) waiter: Option<prompt::Waiter>,
    /// A cancelled turn still awaits the agent's reply.
    pub(crate) cancelled: bool,
    pub(super) clock: Option<status::Clock>,
    pub(super) stop_timed_out: bool,
    pub(super) calls: permission::Calls,
}

impl Turn {
    fn notify(&mut self, state: AgentState) {
        let ended = matches!(state, AgentState::Done | AgentState::Error);
        if let Some(waiter) = self.waiter.take_if(|w| ended || w.until.contains(&state)) {
            let _ = waiter.done.send(Ok(state));
        }
    }
}

/// Dropping the session identity revokes both the caller registration and the token.
pub(crate) struct Identity {
    pub(crate) caller: Registration,
    /// `NED_TOKEN` identifies calls from the adapter's `ned mcp` process as this session's.
    pub(crate) token: String,
    roles: Roles,
}

impl Identity {
    fn new(roles: Roles, id: SessionId) -> Result<Self, identity::TokenError> {
        let token = roles.issue_token(Grant {
            class: CallerClass::Agent,
            session: Some(id),
        })?;
        Ok(Self {
            caller: roles.register_caller(Some(id), None),
            token,
            roles,
        })
    }
}

impl Drop for Identity {
    fn drop(&mut self) {
        self.roles.revoke_token(&self.token);
    }
}

/// The connection numbers, unique in the editor.
#[derive(Default)]
struct Connections(u64);

fn caps() -> ClientCaps {
    ClientCaps {
        read_text_file: true,
        write_text_file: true,
        terminal_auth: true,
        plan: true,
        boolean_options: true,
        form_elicitation: true,
        terminal_output: true,
    }
}

pub(crate) struct Prepared {
    /// Input after the final question expires the request to show the agent.
    pub(crate) place: Place,
    adapter: Adapter,
    cli: Option<PathBuf>,
}

pub(crate) fn start(cx: &mut Cx<'_>, spec: AgentSpec, connection: Prepared) -> Result<SessionId, CmdError> {
    let thread = buffer::Thread {
        project: spec.project.or_else(|| hub::project_of(cx.editor(), &spec.cwd)),
        kind: spec.kind,
        cwd: spec.cwd,
    };
    let b = buffer::create(cx, thread)?;
    if spec.placement != Placement::Hidden && ned_term::placement::show(cx, b, spec.placement).is_none() {
        cx.editor().kill_buffer(b);
        return Err(CmdError::user("No window to show the agent in"));
    }
    prompt::go_to(cx, b).inspect_err(|_| cx.editor().kill_buffer(b))?;
    launch(cx, b, connection).inspect_err(|_| cx.editor().kill_buffer(b))
}

/// Folder access and project trust need separate decisions because the adapter inherits `[env]`.
pub(crate) async fn prepare(
    core: &AsyncCx,
    asker: Asker,
    choice: launch::Choice,
    kind: &str,
    cwd: &Path,
) -> Result<Option<Prepared>, CmdError> {
    let cancel = asker.cancel.clone();
    let launch::Choice {
        adapter,
        may_install,
        mut place,
    } = choice;
    let Some(grant) = trust::allowed(core, asker.clone(), &adapter.label, cwd, &mut place.questions).await?
    else {
        let message = format!("{} was not started", adapter.label);
        core.update(|cx| cx.editor().message_literal(message))?;
        return Ok(None);
    };
    // Starting an agent can be the first visit to a project.
    root::named_project(core, cwd, false).await;
    ask::settled_at(
        core,
        cwd,
        Use::Process(&adapter.command_line()),
        Some(&mut place.questions),
    )
    .await?;
    let adapter = if may_install {
        let purpose = super::installer::Purpose::Start(asker, &mut place.questions);
        let Some(adapter) = launch::resolve(core, kind, cwd, adapter, &cancel, purpose).await? else {
            return Ok(None);
        };
        adapter
    } else {
        adapter
    };
    preferences::load(&core.services().store).await;
    let cli = server_cli(core, &cancel, &adapter.label).await?;
    cancel.check()?;
    grant.remember()?;
    Ok(Some(Prepared { adapter, cli, place }))
}

/// The API server may still be starting. If it takes too long, start the agent without `ned mcp`.
async fn server_cli(core: &AsyncCx, cancel: &CancelToken, label: &str) -> Result<Option<PathBuf>, CmdError> {
    let Some(server) = core.read(|r| ned_api::server::server(r.editor()))? else {
        return Ok(None);
    };
    if let Some(endpoint) = server.endpoint() {
        return Ok(endpoint.cli.clone());
    }
    let _work = core.update(|cx| {
        let text = format!("{label}: waiting for ned's API server");
        WorkerActivity::begin(cx, text, Some("keyboard.quit_dwim"))
    })?;
    let ready = cancellable(cancel, tokio::time::timeout(SERVER_WAIT, server.ready())).await?;
    Ok(ready.ok().and_then(Result::ok).and_then(|endpoint| endpoint.cli))
}

pub(super) fn launch(
    cx: &mut Cx<'_>,
    b: BufferId,
    Prepared { adapter, cli, .. }: Prepared,
) -> Result<SessionId, CmdError> {
    // A restore can finish after the exit question has already counted the running agents.
    if ned_core::server::exiting(cx.editor()) || cx.editor().ending() {
        return Err(CmdError::Reported("The editor is exiting".into()));
    }
    let thread = buffer::thread(cx.editor(), b).cloned().ok_or_else(hub::gone)?;
    ned_core::session::record::changed(cx);
    let id = hub::start_acp(
        cx,
        b,
        Arc::clone(&thread.kind),
        thread.project.clone(),
        thread.cwd.clone(),
    );
    if let Err(err) = connect(cx, id, &thread, adapter, cli) {
        hub::ended(cx, id, None);
        return Err(CmdError::user(err.to_string()));
    }
    sessions::set_stopped(cx.editor(), id, false);
    Ok(id)
}

fn connect(
    cx: &mut Cx<'_>,
    id: SessionId,
    thread: &buffer::Thread,
    mut adapter: Adapter,
    cli: Option<PathBuf>,
) -> Result<(), identity::TokenError> {
    let conn = {
        let next = cx.editor().ext.get_or_default::<Connections>();
        next.0 += 1;
        next.0
    };
    let identity = identity::roles(cx.editor())
        .map(|roles| Identity::new(roles, id))
        .transpose()?;
    let mcp_servers = match (cli, &identity) {
        (Some(cli), Some(identity)) => vec![McpServer::Stdio(
            McpServerStdio::new("ned", cli)
                .args(vec!["mcp".to_owned()])
                .env(vec![EnvVariable::new("NED_TOKEN", identity.token.clone())]),
        )],
        _ => Vec::new(),
    };
    let without_mcp = mcp_servers.is_empty();
    let spec = sessions::adapter_spec(
        cx.editor(),
        &thread.kind,
        &thread.cwd,
        &adapter,
        Owner::Session(id),
    );
    let root = hub::project_of(cx.editor(), &thread.cwd).unwrap_or_else(|| thread.cwd.clone());
    let files = Files::new(cx, id, conn, root);
    let open = sessions::open(cx.editor(), id, &mut adapter.settings);
    let services = cx.services();
    let preferences = preferences::pending(&services.store, &thread.kind, &open, &adapter.settings);
    let config = ConnConfig::new(
        format!("{}#{conn}", thread.kind),
        Implementation::new("ned", env!("CARGO_PKG_VERSION")),
        thread.cwd.clone(),
    )
    .with_caps(caps())
    .with_open(open)
    .with_mcp_servers(mcp_servers)
    .with_offload(Offload::on(services.cpu.clone()));
    let client = Arc::new(Client {
        core: services.core.clone(),
        session: id,
        conn,
        files: Arc::new(files),
    });
    let (sink, mut deltas) = ned_base::batch_reader::<Deltas>(DELTA_LIMITS);
    let running = process::spawn(&services.jobs, &services.rt, &spec, config, client, sink);
    running.handle().log().event(if without_mcp {
        "no `ned mcp` for the agent: ned's API server or its thin client is missing"
    } else {
        "configured `ned mcp` with NED_TOKEN"
    });
    let job = running.job().clone();
    let core = services.core.clone();
    services.rt.spawn(async move {
        if let Ok(pid) = job.started().await {
            core.apply("agents.acp", move |cx| {
                // The adapter may have exited before the core receives its pid.
                if hub::acp_ref(cx.editor(), id)
                    .is_some_and(|link| link.conn == conn && link.phase != Phase::Ended)
                {
                    hub::set_pid(cx, id, pid);
                }
            });
        }
    });
    cx.spawn(TaskScope::Detached, "agents.acp", move |core| {
        Box::pin(async move {
            while let Some(mut batch) = deltas.recv().await {
                let replay = if let Some(history) = batch.take_history() {
                    let Ok(Some((dir, styles, cancel))) = core.read(|r| {
                        let ed = r.editor();
                        let link = hub::acp_ref(ed, id).filter(|link| link.conn == conn)?;
                        let dir = ed.buffers.get(buffer_of(ed, id)?)?.dir.clone();
                        Some((dir, buffer::styles_for(ed), link.questions.clone()))
                    }) else {
                        return;
                    };
                    let prepared = core
                        .services()
                        .cpu
                        .run(Prio::Interactive, cancel, move |token| {
                            super::render::Replay::prepare(history, &dir, styles, token)
                        })
                        .await;
                    match prepared {
                        Ok(Some(replay)) => Some(replay),
                        _ => {
                            let _ = core.update(|cx| {
                                if hub::acp_ref(cx.editor(), id).is_some_and(|link| link.conn == conn) {
                                    over(cx, id, Some("Could not restore the conversation".into()));
                                }
                            });
                            return;
                        }
                    }
                } else {
                    None
                };
                if core.update(|cx| apply(cx, id, conn, batch, replay)).is_err() {
                    return;
                }
            }
        })
    });
    let start = format!("{}: starting", adapter.label);
    let activity = WorkerActivity::begin(cx, start.clone(), Some("agents.cancel"));
    let command = buffer::shown(&adapter.command_line());
    let cwd = buffer::shown(&abbreviate(&thread.cwd));
    cx.editor().messages.push(format!("{start} {command} in {cwd}"));
    if let Some(b) = buffer_of(cx.editor(), id) {
        context::cancel_reads(cx.editor(), b);
        if let Some(buf) = cx.editor().buffers.get_mut(b) {
            buf.ext.remove::<status::NextStep>();
        }
    }
    let link = Link {
        conn,
        adapter,
        job: running.job().clone(),
        handle: running.handle().clone(),
        identity,
        phase: Phase::Starting,
        activity: Some(activity),
        questions: CancelToken::detached(),
        last_edit: None,
        login_requested: false,
        started: None,
        ready: None,
        title: sessions::title(cx.editor(), id),
        reply: Default::default(),
        commands: commands::Commands::default(),
        preferences,
        changing: None,
        mode_warning: None,
        turn: None,
        // A prompt queued during startup must survive a login.
        next: hub::acp_link(cx.editor(), id).and_then(|before| before.next.take()),
        asked: VecDeque::new(),
        forms: VecDeque::new(),
        after_forms: None,
        question_changed: None,
        reviews: Vec::new(),
        asked_so_far: 0,
    };
    hub::set_acp_link(cx.editor(), id, link);
    set_phase(cx, id, Phase::Starting);
    super::render::reset(cx.editor(), id);
    status::refresh(cx, id);
    Ok(())
}

/// Adapter variables override the project's trusted `[env]`.
pub(crate) fn environment(ed: &Editor, cwd: &Path, adapter: &Adapter) -> Vec<(OsString, Option<OsString>)> {
    let mut env = config::environment(ed, cwd);
    env.extend(
        adapter
            .env
            .iter()
            .map(|(name, value)| ((&**name).into(), Some((&**value).into()))),
    );
    env
}

pub(crate) fn buffer_of(ed: &Editor, id: SessionId) -> Option<BufferId> {
    match hub::surface_of(ed, id)? {
        Surface::Acp(b) => Some(b),
        _ => None,
    }
}

/// A session can take prompts and their attachments until shutdown begins.
pub(crate) fn recipient(ed: &Editor, id: SessionId) -> Option<&Link> {
    hub::acp_ref(ed, id).filter(|link| link.phase != Phase::Ended && !hub::was_killed(ed, id))
}

fn apply(
    cx: &mut Cx<'_>,
    id: SessionId,
    conn: u64,
    deltas: impl IntoIterator<Item = Delta>,
    mut replay: Option<super::render::Replay>,
) {
    let mut waits_changed = false;
    for delta in super::render::coalesce(deltas) {
        if hub::acp_ref(cx.editor(), id).is_none_or(|link| link.conn != conn) {
            return;
        }
        // Streaming text and usage updates need no status refresh.
        waits_changed |= !matches!(delta, Delta::Thread(_) | Delta::Usage(_));
        super::reply::observe(cx, id, &delta);
        super::render::update(cx, id, &delta);
        apply_one(cx, id, delta, &mut replay);
    }
    if waits_changed {
        status::refresh(cx, id);
    }
}

fn apply_one(cx: &mut Cx<'_>, id: SessionId, delta: Delta, replay: &mut Option<super::render::Replay>) {
    let label = label_of(cx.editor(), id);
    match delta {
        Delta::Started(started) => {
            if let Some(link) = hub::acp_link(cx.editor(), id) {
                link.started = Some(started);
                hub::changes(cx.editor()).notify_waiters();
            }
        }
        Delta::AuthRequired { message, choices } => {
            let already_tried =
                hub::acp_ref(cx.editor(), id).is_some_and(|link| link.phase == Phase::LoggingIn);
            set_phase(cx, id, Phase::LoggingIn);
            if choices.is_empty() || already_tried {
                return over(cx, id, Some(message));
            }
            finish_activity(cx, id, &format!("{label}: login needed"));
            note(cx, id, &format!("{label}: {}", first_line(&message)));
            auth::required(cx, id, choices);
        }
        Delta::Ready(_) if hub::was_killed(cx.editor(), id) => {}
        Delta::Ready(mut ready) => {
            if hub::acp_ref(cx.editor(), id).is_some_and(|link| link.phase == Phase::LoggingIn) {
                note(cx, id, "Logged in.");
            }
            if sessions::ready(cx, id, &mut ready, replay.take()).is_none() {
                return over(cx, id, Some("Could not restore the conversation".into()));
            }
            options::start(cx, id, ready);
        }
        Delta::Commands(list) => commands::update(cx, id, list),
        Delta::ConfigOptions(list) => options::replace(cx, id, list),
        Delta::Mode(mode) => options::mode_changed(cx, id, mode),
        Delta::SettingApplied => options::applied(cx, id),
        Delta::TurnStarted {
            continuation: true, ..
        } => {
            // Codex started work from the answer alone. A draft racing this
            // notification has no delivery receipt and must stay recoverable.
            if let Some(next) = checkpoint::withdraw(cx, id) {
                prompt::dropped(cx, id, next, "the agent resumed from your answer");
            }
            hub::begin_acp_turn(cx.editor(), id);
            if let Some(link) = hub::acp_link(cx.editor(), id) {
                link.turn.get_or_insert_default();
            }
            report_turn(cx, id);
        }
        Delta::TurnStarted {
            continuation: false, ..
        } => {
            if let Some(link) = hub::acp_link(cx.editor(), id)
                && let Some(next) = link.turn.get_or_insert_default().undelivered.take()
            {
                prompt::delivered(cx, id, next);
            }
            report_turn(cx, id);
        }
        Delta::TurnEnded(end) => turn_ended(cx, id, end),
        Delta::CancelTimedOut => {
            if let Some(turn) = hub::acp_link(cx.editor(), id).and_then(|link| link.turn.as_mut()) {
                turn.stop_timed_out = true;
                hub::clear_cancel_activity(cx.editor(), id);
                report_turn(cx, id);
            }
        }
        Delta::Thread(change) => permission::tool(cx, id, &change),
        Delta::Refused(why) | Delta::Failed(why) => failed(cx, id, &label, why),
        Delta::Ended(reason) => ended(cx, id, &reason),
        _ => {}
    }
}

pub(super) fn ready(cx: &mut Cx<'_>, id: SessionId) {
    let Some(link) = hub::acp_link(cx.editor(), id) else {
        return;
    };
    if link.mode_warning.is_some() {
        link.activity = None;
    } else {
        let outcome = format!("{}: ready", link.adapter.label);
        finish_activity(cx, id, &outcome);
    }
    set_phase(cx, id, Phase::Ready);
    if !prompt::send_next(cx, id) {
        report(cx, id, AgentState::Idle, None);
    }
}

/// Retire both kinds of request before another prompt can see them.
fn clear_requests(cx: &mut Cx<'_>, id: SessionId, keep_async: bool) {
    fs::withdraw_all(cx.editor(), id);
    permission::clear(cx, id);
    if let Some(link) = hub::acp_link(cx.editor(), id) {
        link.forms
            .retain(|request| keep_async && request.form.asynchronous);
        if link.forms.is_empty() {
            link.after_forms = None;
        }
    }
}

/// A successful turn can hand off to the next prompt without showing a finished state in between.
fn turn_ended(cx: &mut Cx<'_>, id: SessionId, end: TurnEnd) {
    clear_requests(cx, id, matches!(end, TurnEnd::Stopped(Stop::EndTurn)));
    let mut turn = hub::acp_link(cx.editor(), id).and_then(|link| link.turn.take());
    if hub::was_killed(cx.editor(), id) {
        return;
    }
    let stopped = turn.as_ref().is_some_and(|turn| turn.cancelled);
    let (state, reason) = match end {
        TurnEnd::Stopped(Stop::EndTurn) => {
            super::reply::complete(cx, id);
            (AgentState::Done, None)
        }
        TurnEnd::Stopped(Stop::Cancelled) => {
            // An explicit stop cleared the queue. Any prompt here arrived after the stop.
            if !stopped {
                prompt::drop_next(cx, id, "the agent cancelled the turn before it");
            }
            (AgentState::Done, Some("cancelled".to_owned()))
        }
        TurnEnd::Stopped(stop) => {
            if stop == Stop::Refusal {
                prompt::drop_next(cx, id, "the agent refused the turn before it");
            }
            (AgentState::Done, Some(first_line(&stop.to_string())))
        }
        TurnEnd::Failed(why) => (AgentState::Error, Some(first_line(&why))),
    };
    if let Some(turn) = &mut turn {
        turn.notify(state);
    }
    if state == AgentState::Error {
        prompt::drop_next(cx, id, "the turn before it failed");
        report(cx, id, state, reason);
    } else if stopped {
        report(cx, id, state, reason);
        prompt::send_next(cx, id);
    } else if !prompt::send_next(cx, id) {
        report(cx, id, state, reason);
    }
}

/// During terminal login the session outlives its connection.
fn ended(cx: &mut Cx<'_>, id: SessionId, reason: &EndReason) {
    let open = hub::acp_ref(cx.editor(), id)
        .is_some_and(|link| !matches!(link.phase, Phase::LoginTerminal(_) | Phase::Ended));
    if open {
        if *reason == EndReason::MissingSession {
            sessions::unavailable(cx.editor(), id);
        }
        let failure = match reason {
            EndReason::Closed => None,
            _ => Some(reason.to_string()),
        };
        over(cx, id, failure);
    }
}

pub(super) fn failed(cx: &mut Cx<'_>, id: SessionId, label: &str, why: String) {
    let first = first_line(&why);
    let text = format!("{label}: {first}");
    // A refused prompt never produces a turn-end event.
    if let Some(next) = checkpoint::withdraw(cx, id) {
        prompt::dropped(cx, id, next, &why);
        prompt::drop_next(cx, id, "the turn before it failed");
        cx.editor().message_literal(text);
        return report(cx, id, AgentState::Error, Some(first));
    }
    if options::failed(cx, id, &why) {
        return;
    }
    if hub::acp_ref(cx.editor(), id).is_some_and(|link| link.phase == Phase::LoggingIn) {
        over(cx, id, Some(why));
    } else {
        cx.editor().message_literal(text);
    }
}

fn over(cx: &mut Cx<'_>, id: SessionId, failure: Option<String>) {
    // A signal after a user stop is expected.
    let failure = failure.filter(|_| !hub::was_killed(cx.editor(), id));
    clear_requests(cx, id, false);
    let Some(link) = hub::acp_link(cx.editor(), id) else {
        return;
    };
    let login_hint =
        matches!(link.phase, Phase::LoggingIn | Phase::LoginTerminal(_)).then(|| link.adapter.login_hint());
    link.phase = Phase::Ended;
    link.changing = None;
    link.questions.cancel();
    link.identity = None;
    let activity = link.activity.take();
    let label = link.adapter.label.to_string();
    let missing = matches!(
        link.job.start_error(),
        Some(JobError::Spawn {
            kind: ErrorKind::NotFound,
            ..
        })
    )
    .then(|| Arc::clone(&link.adapter.command));
    let _ = link.handle.send(Command::Close);
    let first = failure.as_deref().map(first_line);
    match (activity, first.as_deref()) {
        (Some(work), first) => work.finish(cx, &format!("{label}: {}", first.unwrap_or("stopped"))),
        (None, Some(first)) => cx.editor().message_literal(format!("{label}: {first}")),
        (None, None) => {}
    }
    if let Some(next) = checkpoint::withdraw(cx, id) {
        prompt::dropped(cx, id, next, "the session ended");
    }
    prompt::drop_next(cx, id, "the session ended");
    if let Some(link) = hub::acp_link(cx.editor(), id) {
        link.turn = None;
    }
    match &failure {
        None => note(cx, id, &format!("{label} ended.")),
        Some(why) => note(cx, id, &format!("{label} ended: {why}")),
    }
    if let Some(b) = buffer_of(cx.editor(), id) {
        context::cancel_reads(cx.editor(), b);
        let install = missing.map(|program| {
            let kind = buffer::thread(cx.editor(), b).map_or("", |t| t.kind.as_ref());
            launch::install_hint(kind, &program)
        });
        status::stopped(cx, b, install, login_hint);
    }
    hub::connection_ended(cx, id, first.map(Arc::from));
}

pub(crate) fn shut_down(cx: &mut Cx<'_>, id: SessionId, link: Link) {
    link.questions.cancel();
    fs::withdraw(cx.editor(), link.reviews);
    if let Some(identity) = &link.identity {
        withdraw(cx.editor(), identity.caller.id(), None);
    }
    if let Phase::LoginTerminal(b) = link.phase {
        manager::end(cx.editor(), b);
    }
    // Jobs can outlive a closed connection, even when the close command fails.
    let _ = link.handle.send(Command::Close);
    let handle = link.handle;
    let job = link.job;
    let jobs = cx.services().jobs.clone();
    cx.services().rt.spawn(async move {
        let _ = tokio::time::timeout(CLOSE_WAIT, async {
            handle.ended().await;
            job.exited().await;
        })
        .await;
        jobs.kill_owned_by(&Owner::Session(id));
    });
}

fn stopping(cx: &mut Cx<'_>, id: SessionId) {
    hub::mark_killed(cx, id);
    if let Some(link) = hub::acp_link(cx.editor(), id) {
        link.changing = None;
    }
    if let Some(next) = checkpoint::withdraw(cx, id) {
        prompt::dropped(cx, id, next, "the session ended");
    }
    prompt::drop_next(cx, id, "the session ended");
    clear_requests(cx, id, false);
    status::refresh(cx, id);
}

/// Let an idle adapter close its session and children on `/quit`. A busy or
/// unresponsive agent can still be stopped immediately with `agents.kill`.
pub(super) fn quit(cx: &mut Cx<'_>, id: SessionId) {
    if hub::acp_ref(cx.editor(), id).is_some_and(|link| link.phase == Phase::Ready)
        && !sessions::busy(cx.editor(), id)
        && send(cx.editor(), id, Command::Close).is_ok()
    {
        stop(cx.editor(), id);
        stopping(cx, id);
    } else {
        kill(cx, id);
    }
}

/// A live connection reports its own end. During terminal login there is no connection to do so.
pub(crate) fn kill(cx: &mut Cx<'_>, id: SessionId) {
    stop(cx.editor(), id);
    match hub::acp_ref(cx.editor(), id).map(|link| link.phase) {
        Some(Phase::Starting | Phase::LoggingIn | Phase::Ready) => {
            stopping(cx, id);
            cx.services().jobs.kill_owned_by(&Owner::Session(id));
        }
        Some(Phase::LoginTerminal(_)) => stop_login(cx, id),
        Some(Phase::Ended) | None => {
            hub::mark_killed(cx, id);
            hub::ended(cx, id, None);
        }
    }
}

fn stop(ed: &mut Editor, id: SessionId) {
    sessions::set_stopped(ed, id, true);
    if let Some(link) = hub::acp_ref(ed, id)
        && link.phase == Phase::Starting
    {
        link.questions.cancel();
    }
}

fn stop_login(cx: &mut Cx<'_>, id: SessionId) {
    hub::mark_killed(cx, id);
    let terminal = hub::acp_ref(cx.editor(), id).map(|link| link.phase);
    over(cx, id, None);
    if let Some(Phase::LoginTerminal(b)) = terminal {
        manager::end(cx.editor(), b);
    }
}

pub(crate) fn disconnected() -> CmdError {
    CmdError::user("The agent has ended: \\[agents.acp_retry] reconnects")
}

/// Stop a start, login, setting change or running turn.
///
/// # Errors
///
/// [`CmdError::User`] if the session ended or the connection cannot accept the command.
pub(crate) fn cancel(cx: &mut Cx<'_>, id: SessionId) -> Result<(), CmdError> {
    let label = label_of(cx.editor(), id);
    let link = hub::acp_ref(cx.editor(), id).ok_or_else(hub::gone)?;
    match link.phase {
        Phase::Ended => Err(CmdError::user(format!("{label} has ended"))),
        Phase::Starting | Phase::LoggingIn => {
            let what = if link.phase == Phase::LoggingIn {
                "login"
            } else {
                "start"
            };
            // The connection may have finished opening. Cancel would then only stop a turn.
            send(cx.editor(), id, Command::Close)?;
            prompt::cancel_next(cx, id, "the session ended");
            stop(cx.editor(), id);
            stopping(cx, id);
            cx.editor()
                .message_literal(format!("{label}: stopping the {what}"));
            Ok(())
        }
        Phase::LoginTerminal(_) => {
            prompt::cancel_next(cx, id, "the session ended");
            sessions::set_stopped(cx.editor(), id, true);
            stop_login(cx, id);
            cx.editor().message_literal(format!("{label}: login stopped"));
            Ok(())
        }
        Phase::Ready if link.turn.is_none() => {
            if !link.forms.is_empty() {
                // Include requests still being decoded on the connection task.
                send(cx.editor(), id, Command::Cancel)?;
                elicitation::cancel(cx, id);
            } else if link.changing.is_some() {
                // The agent may have changed permissions without confirming them.
                send(cx.editor(), id, Command::Close)?;
                prompt::cancel_next(cx, id, "the session ended");
                stop(cx.editor(), id);
                stopping(cx, id);
            } else if link.next.is_some() {
                prompt::cancel_next(cx, id, "you cancelled the queued prompt");
                report(cx, id, AgentState::Idle, None);
                status::refresh(cx, id);
            } else {
                cx.editor().message_literal(format!("{label}: no active turn"));
            }
            Ok(())
        }
        Phase::Ready => {
            let timed_out = link.turn.as_ref().is_some_and(|turn| turn.stop_timed_out);
            if checkpoint::pending(cx.editor(), id).is_some()
                && let Some(next) = checkpoint::withdraw(cx, id)
            {
                prompt::dropped(cx, id, next, "you stopped the turn");
                prompt::cancel_next(cx, id, "you stopped the turn before it");
                report(cx, id, AgentState::Idle, Some("cancelled".to_owned()));
                status::refresh(cx, id);
                return Ok(());
            }
            send(cx.editor(), id, Command::Cancel)?;
            if let Some(turn) = hub::acp_link(cx.editor(), id).and_then(|link| link.turn.as_mut()) {
                turn.cancelled = true;
            }
            clear_requests(cx, id, false);
            prompt::cancel_next(cx, id, "you stopped the turn before it");
            report_turn(cx, id);
            if !timed_out {
                hub::cancelling(cx, id, &label);
            }
            status::refresh(cx, id);
            Ok(())
        }
    }
}

/// Sends `command` to session `id`'s connection.
///
/// # Errors
///
/// [`CmdError::User`] if the session ended or the connection cannot accept the command.
pub(crate) fn send(ed: &Editor, id: SessionId, command: Command) -> Result<(), CmdError> {
    if hub::was_killed(ed, id) {
        return Err(hub::gone());
    }
    let link = hub::acp_ref(ed, id).ok_or_else(hub::gone)?;
    link.handle
        .send(command)
        .map_err(|err| CmdError::user(err.to_string()))
}

/// Keep the login spinner active until the session opens or login fails.
///
/// # Errors
///
/// As [`send`].
pub(crate) fn authenticate(
    cx: &mut Cx<'_>,
    id: SessionId,
    method: AuthMethodId,
    name: &str,
) -> Result<(), CmdError> {
    send(cx.editor(), id, Command::Authenticate(method))?;
    let label = label_of(cx.editor(), id);
    let activity = WorkerActivity::begin(cx, format!("{label}: logging in ({name})"), None);
    if let Some(link) = hub::acp_link(cx.editor(), id) {
        link.activity = Some(activity);
    }
    status::refresh(cx, id);
    Ok(())
}

pub(crate) fn login_started(cx: &mut Cx<'_>, id: SessionId, b: BufferId) {
    let label = label_of(cx.editor(), id);
    note(cx, id, &format!("Log in to {label} in its terminal."));
    set_phase(cx, id, Phase::LoginTerminal(b));
    if let Some(link) = hub::acp_ref(cx.editor(), id) {
        let _ = link.handle.send(Command::Close);
    }
    status::refresh(cx, id);
}

/// Keep a failed login terminal open so the user can read its output.
pub(crate) fn login_ended(cx: &mut Cx<'_>, id: SessionId, b: BufferId, login: Result<(), String>) {
    let ed = cx.editor();
    let Some(link) = hub::acp_ref(ed, id).filter(|link| link.phase == Phase::LoginTerminal(b)) else {
        return;
    };
    if let Err(why) = login {
        over(cx, id, Some(format!("the login failed: {why}")));
        return;
    }
    let adapter = link.adapter.clone();
    let Some(thread) = buffer_of(ed, id).and_then(|thread| buffer::thread(ed, thread).cloned()) else {
        return;
    };
    let cli = ned_api::server::server(ed)
        .and_then(|server| server.endpoint().cloned())
        .and_then(|endpoint| endpoint.cli);
    if let Err(err) = connect(cx, id, &thread, adapter, cli) {
        over(cx, id, Some(err.to_string()));
    } else {
        set_phase(cx, id, Phase::LoggingIn);
        status::refresh(cx, id);
    }
    manager::end(cx.editor(), b);
}

pub(crate) fn not_logged_in(cx: &mut Cx<'_>, id: SessionId, err: &CmdError) {
    if !matches!(err, CmdError::Quit | CmdError::Cancelled) {
        over(cx, id, Some(err.to_string()));
        return;
    }
    let label = label_of(cx.editor(), id);
    note(cx, id, &format!("Not logged in to {label}."));
    hub::mark_killed(cx, id);
    over(cx, id, None);
    cx.editor()
        .message_literal(format!("{label} was not started: not logged in"));
}

pub(super) fn set_phase(cx: &mut Cx<'_>, id: SessionId, phase: Phase) {
    if let Some(link) = hub::acp_link(cx.editor(), id) {
        link.phase = phase;
        match phase {
            Phase::Starting => report(cx, id, AgentState::Working, None),
            Phase::LoggingIn | Phase::LoginTerminal(_) => {
                report(cx, id, AgentState::Blocked, Some("login".to_owned()));
            }
            Phase::Ready | Phase::Ended => {}
        }
    }
}

fn finish_activity(cx: &mut Cx<'_>, id: SessionId, outcome: &str) {
    if let Some(work) = hub::acp_link(cx.editor(), id).and_then(|link| link.activity.take()) {
        work.finish(cx, outcome);
    }
}

pub(crate) fn label_of(ed: &Editor, id: SessionId) -> String {
    hub::acp_ref(ed, id).map_or_else(
        || hub::name_of(ed, id).unwrap_or_default(),
        |link| link.adapter.label.to_string(),
    )
}

pub(super) fn note(cx: &mut Cx<'_>, id: SessionId, text: &str) {
    if let Some(b) = buffer_of(cx.editor(), id) {
        buffer::note(cx, b, text);
    }
}

pub(super) fn report(cx: &mut Cx<'_>, id: SessionId, state: AgentState, reason: Option<String>) {
    if let Some(link) = hub::acp_link(cx.editor(), id)
        && !link.forms.is_empty()
        && link.phase == Phase::Ready
    {
        link.after_forms = Some((state, reason));
        return report_turn(cx, id);
    }
    let _ = hub::report(
        cx,
        StateReport {
            session: id,
            source: StateSource::Acp,
            state,
            reason: reason.map(Arc::from),
        },
    );
}

/// Permission requests travel separately from deltas and may reach the core after their turn ends.
pub(crate) fn report_turn(cx: &mut Cx<'_>, id: SessionId) {
    let ed = cx.editor();
    let Some(link) = hub::acp_ref(ed, id) else {
        return;
    };
    let wait = if link.turn.is_some()
        && let Some(q) = permission::open(ed, id)
    {
        Some((q.number, WaitFor::Permission, q.summary()))
    } else if link.turn.is_some()
        && let Some(review) = link.reviews.first()
    {
        Some((review.number, WaitFor::Input, format!("review {}", review.name)))
    } else {
        link.forms
            .front()
            .map(|q| (q.number, WaitFor::Input, q.summary()))
    };
    let Some(link) = hub::acp_link(ed, id) else { return };
    let Some((number, wait_for, what)) = wait else {
        let deferred = link.after_forms.take();
        if let Some(turn) = &mut link.turn {
            turn.notify(AgentState::Working);
            let reason = turn.stop_timed_out.then(|| "unresponsive".to_owned());
            report(cx, id, AgentState::Working, reason);
        } else if let Some((state, reason)) = deferred {
            report(cx, id, state, reason);
        }
        return;
    };
    if let Some(turn) = &mut link.turn {
        turn.notify(AgentState::Blocked);
    }
    let _ = hub::report_request(
        cx,
        StateReport {
            session: id,
            source: StateSource::Acp,
            state: AgentState::Blocked,
            reason: Some(Arc::from(what)),
        },
        wait_for,
        Some(Arc::from(number.to_string())),
    );
}

struct Client {
    core: CoreSender,
    session: SessionId,
    conn: u64,
    files: Arc<Files>,
}

impl AcpClient for Client {
    fn elicit(
        &self,
        request: serde_json::Value,
        cancel: CancelToken,
    ) -> BoxFuture<'static, Result<serde_json::Value, RpcError>> {
        Box::pin(elicitation::ask(
            self.core.clone(),
            self.session,
            self.conn,
            request,
            cancel,
        ))
    }

    fn permission(&self, ask: PermissionAsk) {
        let (id, conn) = (self.session, self.conn);
        self.core
            .apply("agents.acp", move |cx| permission::register(cx, id, conn, ask));
    }

    fn permission_withdrawn(&self, key: &PermissionKey, why: Withdrawn) {
        let (id, conn, key) = (self.session, self.conn, key.clone());
        self.core.apply("agents.acp", move |cx| {
            permission::withdraw(cx, id, conn, &key, why)
        });
    }

    fn read_text_file(
        &self,
        request: ReadTextFileRequest,
    ) -> BoxFuture<'static, Result<ReadTextFileResponse, RpcError>> {
        Box::pin(Arc::clone(&self.files).read(request))
    }

    fn write_text_file(
        &self,
        request: WriteTextFileRequest,
        over: CancelToken,
    ) -> BoxFuture<'static, Result<WriteTextFileResponse, RpcError>> {
        Box::pin(Arc::clone(&self.files).write(request, over))
    }
}

#[cfg(test)]
#[expect(clippy::disallowed_methods, reason = "a test looks for its programs itself")]
pub(crate) mod tests {
    use ned_app::headless::{Harness, HarnessOpts, ext};
    use ned_base::ViewId;
    use ned_core::view::{Axis, ops, pointer};
    use ned_display::TermState;
    use ned_term::manager::{TermKind, TermSpec};
    use tokio::sync::oneshot;

    use super::*;
    use crate::acp::render;

    const LIMIT: Duration = Duration::from_secs(20);

    fn fake() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        let name = format!("ned-test-acp{}", std::env::consts::EXE_SUFFIX);
        let found = exe
            .ancestors()
            .skip(1)
            .take(2)
            .map(|dir| dir.join(&name))
            .find(|candidate| candidate.is_file());
        if found.is_none() {
            eprintln!("skipped: ned-test-acp is not built (cargo build -p ned-acp --bin ned-test-acp)");
        }
        found
    }

    fn session(scenario: &str) -> Option<(Harness, SessionId, PathBuf)> {
        session_with(scenario, ext::services("integration"))
    }

    /// Make the fake's delay outlast the test. A running spinner can keep the harness from settling.
    fn session_with(
        scenario: &str,
        services: ned_app::assemble::ServiceOverrides,
    ) -> Option<(Harness, SessionId, PathBuf)> {
        let fake = fake()?;
        let mut h = Harness::new(HarnessOpts {
            services,
            ..HarnessOpts::default()
        })
        .expect("a harness");
        let cwd = h.fixture().dir().to_path_buf();
        let adapter = Adapter {
            command: Arc::from(fake.to_string_lossy()),
            args: ["--scenario", scenario, "--delay-ms", "60000"]
                .map(Arc::from)
                .to_vec(),
            env: Default::default(),
            settings: Default::default(),
            label: Arc::from("Codex"),
        };
        let id = h.update(|cx| {
            let thread = buffer::Thread {
                kind: Arc::from("codex"),
                cwd,
                project: None,
            };
            let b = buffer::create(cx, thread).expect("a thread buffer");
            ned_term::placement::show(cx, b, Placement::Window).expect("the thread window");
            let place = Place::now(cx.editor());
            let id = launch(
                cx,
                b,
                Prepared {
                    adapter,
                    cli: None,
                    place,
                },
            )
            .expect("the session");
            assert_eq!(hub::session_in(cx.editor(), b), Some(id));
            id
        });
        Some((h, id, fake))
    }

    fn phase(h: &Harness, id: SessionId) -> Option<Phase> {
        h.core()
            .read(|r| hub::acp_ref(r.editor(), id).map(|link| link.phase))
            .expect("a read")
    }

    pub(crate) fn wait_for_phase(h: &mut Harness, id: SessionId, expected: Phase) {
        h.wait_for(|h| phase(h, id) == Some(expected), LIMIT)
            .expect("session phase");
    }

    pub(crate) fn connected(scenario: &str) -> Option<(Harness, SessionId)> {
        let (mut h, id, _) = session(scenario)?;
        wait_for_phase(&mut h, id, Phase::Ready);
        Some((h, id))
    }

    fn long_thread() -> Option<(Harness, SessionId, BufferId, ViewId)> {
        let (mut h, id) = connected("options")?;
        let (b, view) = h.update(|cx| {
            let b = buffer_of(cx.editor(), id).expect("thread");
            let view = ned_core::list::target::selected_window(cx.editor()).expect("window");
            prompt::go_to(cx, b).expect("prompt");
            prompt::send(cx, id, &"earlier\n".repeat(40), CancelToken::never(), None).expect("sent");
            (b, view)
        });
        h.wait_for(
            |h| h.core().read(|r| hub::state_of(r.editor(), id)).expect("state") == Some(AgentState::Done),
            LIMIT,
        )
        .expect("long answer");
        assert!(h.update(|cx| cx.editor().views[view].layout.top().block > 0));
        Some((h, id, b, view))
    }

    #[test]
    fn clearing_shows_the_first_line_and_the_next_answer_as_it_streams() {
        let Some((mut h, id, b, view)) = long_thread() else {
            return;
        };
        h.type_text("/clear");
        h.update(|cx| {
            let screen = cx.editor().views[view].layout.screen_text();
            assert!(
                screen.lines().last().is_some_and(|line| line.ends_with("/clear")),
                "{screen}"
            );
            crate::composer::clear(cx, b).expect("clear the prompt");
            render::clear(cx, b);
        });
        let top = h.update(|cx| cx.editor().views[view].layout.top());
        assert_eq!((top.block, top.row, top.px), (0, 0, 0));
        h.update(|cx| prompt::send(cx, id, "/script ignore-cancel", CancelToken::never(), None).map(drop))
            .expect("sent");
        h.wait_for(|h| h.screen().lines().any(|s| s.trim() == "working"), LIMIT)
            .expect("first chunk on screen");
        let screen = h.screen();
        assert!(
            screen.contains("/script ignore-cancel") && screen.contains("Fast · Ask"),
            "{screen}"
        );
        h.type_text("draft");
        h.update(|cx| cancel(cx, id)).expect("cancelled");
        h.wait_for(|h| h.screen().contains("still going and done"), LIMIT)
            .expect("later chunks on screen");
        let screen = h.screen();
        assert!(screen.contains("working") && screen.contains("draft"), "{screen}");
    }

    #[test]
    fn only_the_prompt_window_follows_a_reply_above_a_tall_draft() {
        let Some((mut h, id, b, view)) = long_thread() else {
            return;
        };
        let reader = h
            .update(|cx| ops::split(cx, view, Axis::Vertical, true, None))
            .expect("split");
        h.update(|cx| pointer::scroll(cx.editor(), reader, -6));
        let top = h.update(|cx| cx.editor().views[reader].layout.top());
        h.update(|cx| {
            crate::composer::rewrite(cx, b, &"line\n".repeat(20)).expect("draft");
            prompt::go_to(cx, b).expect("prompt");
        });
        h.type_text("last");
        h.update(|cx| prompt::send(cx, id, "/script cancel-ok", CancelToken::never(), None).map(drop))
            .expect("sent");
        let name = h.update(|cx| cx.editor().buffers.get(b).expect("thread").name().to_string());
        h.wait_for(|h| h.buffer(&name).lines().any(|s| s.trim() == "working"), LIMIT)
            .expect("first chunk");
        h.update(|cx| {
            let ed = cx.editor();
            ed.flush(b);
            assert_eq!(ed.views[reader].layout.top(), top);
            assert_eq!(ed.views[view].layout.screen_text().lines().last(), Some("last"));
            pointer::scroll(ed, view, -1);
        });
        h.update(|cx| {
            let ed = cx.editor();
            assert!(!ed.views[view].layout.screen_text().contains("last"));
            assert_eq!(ed.views[reader].layout.top(), top);
            cancel(cx, id).expect("cancelled");
        });
    }

    fn wait_blocked(h: &mut Harness, id: SessionId) {
        let blocked = |h: &Harness| {
            let state = h.core().read(|r| hub::state_of(r.editor(), id));
            state.expect("a read") == Some(AgentState::Blocked)
        };
        h.wait_for(blocked, LIMIT).expect("asked");
    }

    pub(crate) fn asking() -> Option<(Harness, SessionId, u64, PermissionAsk)> {
        let (mut h, id) = connected("ok")?;
        h.update(|cx| prompt::send(cx, id, "/script permission", CancelToken::never(), None).map(drop))
            .expect("sent");
        wait_blocked(&mut h, id);
        let (conn, ask) = h.update(|cx| {
            let link = hub::acp_ref(cx.editor(), id).expect("a link");
            (link.conn, link.asked[0].ask.clone())
        });
        Some((h, id, conn, ask))
    }

    #[test]
    fn a_question_and_its_turn_may_reach_the_core_in_either_order() {
        let Some((mut h, id, conn, ask)) = asking() else {
            return;
        };
        let start = || Delta::TurnStarted {
            label: String::new(),
            continuation: false,
        };
        let end = || Delta::TurnEnded(TurnEnd::Stopped(Stop::EndTurn));
        h.update(|cx| {
            let state = |cx: &mut Cx<'_>| hub::state_of(cx.editor(), id).expect("the session");
            let asks = |cx: &mut Cx<'_>| permission::register(cx, id, conn, ask.clone());
            permission::withdraw(cx, id, conn, &ask.key, Withdrawn::TurnEnded);
            assert_eq!(
                state(cx),
                AgentState::Blocked,
                "not at work before the turn's end"
            );
            apply(cx, id, conn, [end()], None);
            assert_eq!(state(cx), AgentState::Done);

            apply(cx, id, conn, [start(), end()], None);
            asks(cx);
            permission::withdraw(cx, id, conn, &ask.key, Withdrawn::TurnEnded);
            assert_eq!(state(cx), AgentState::Done, "a question behind its turn's end");

            asks(cx);
            apply(cx, id, conn, [start()], None);
            assert_eq!(state(cx), AgentState::Working, "the tool is not displayed yet");
            let change = ned_acp::thread::Delta::CallChanged(ask.entry, Box::default());
            apply(cx, id, conn, [Delta::Thread(change)], None);
            assert_eq!(
                state(cx),
                AgentState::Blocked,
                "a question before its turn's start"
            );
            permission::withdraw(cx, id, conn, &ask.key, Withdrawn::ByAgent);
            assert_eq!(state(cx), AgentState::Working, "the turn goes on");
        });
    }

    #[test]
    fn a_question_behind_another_is_a_new_request_once_it_is_asked() {
        let Some((mut h, id, conn, ask)) = asking() else {
            return;
        };
        h.update(|cx| {
            let request = |cx: &mut Cx<'_>| hub::session(cx.editor(), id).expect("the session").request;
            let question = |cx: &mut Cx<'_>| permission::open(cx.editor(), id).expect("a question").number;
            let first = request(cx);
            let original = question(cx);
            // The agent may use the id of a request again.
            let key = ask.key.clone();
            permission::register(cx, id, conn, ask);
            assert_eq!(request(cx), first, "one question at a time");
            assert_eq!(question(cx), original);
            permission::withdraw(cx, id, conn, &key, Withdrawn::ByAgent);
            assert_ne!(
                question(cx),
                original,
                "an old answer cannot apply to the next question"
            );
            assert_eq!(request(cx), first + 1, "it is announced as well");
        });
    }

    #[test]
    fn a_mixed_selection_waits_for_capabilities_and_keeps_unreadable_pictures_as_links() {
        for scenario in ["links-only", "images"] {
            let Some((mut h, id, _)) = session(scenario) else {
                return;
            };
            h.wait_for(|h| phase(h, id) == Some(Phase::Ready), LIMIT)
                .expect("ready");
            h.fixture().write("small.gif", "GIF89a").expect("picture");
            let files = context::Context::Files(
                ["notes.txt", "missing.png", "small.gif"]
                    .into_iter()
                    .map(|name| (h.path(name), name.to_owned()))
                    .collect(),
            );
            let b = h.update(|cx| buffer_of(cx.editor(), id).expect("thread"));
            let ctx = files.clone();
            let _ = h.run("attach", move |core| async move {
                let started = core
                    .update(|cx| {
                        hub::acp_link(cx.editor(), id)
                            .expect("link")
                            .started
                            .take()
                            .expect("capabilities")
                    })
                    .expect("update");
                let cancel = CancelToken::never();
                let mut attach = std::pin::pin!(crate::acp::images::attach(&core, id, ctx, &cancel));
                assert!(futures_util::poll!(attach.as_mut()).is_pending());
                core.update(|cx| {
                    assert!(context::attaching(cx.editor(), b));
                    apply_one(cx, id, Delta::Started(started), &mut None);
                })
                .expect("initialized");
                assert_eq!(attach.await.expect("attached"), scenario == "images");
            });
            h.wait_for(
                |h| {
                    h.core()
                        .read(|r| !context::attaching(r.editor(), b))
                        .expect("read")
                },
                LIMIT,
            )
            .expect("attachment complete");
            h.update(|cx| {
                let attached = context::attached(cx.editor(), b);
                assert_eq!(attached.len(), 1);
                assert_eq!(attached[0].ctx, files);
                assert_eq!(attached[0].images.contains_key(&2), scenario == "images");
                assert!(!attached[0].images.contains_key(&1));
            });
        }
    }

    #[test]
    fn a_late_attachment_keeps_the_new_send_target_and_focus() {
        use crate::first_prompt::tests::{invocation, recorder};
        use crate::send_target::{self, Recipient};

        let Some((mut h, first, _)) = session("links-only") else {
            return;
        };
        h.wait_for(|h| phase(h, first) == Some(Phase::Ready), LIMIT)
            .unwrap();
        let spec = recorder(&h, Placement::Hidden);
        let (second, inv, other, thread) = h.update(|cx| {
            let second = hub::start(cx, spec).unwrap();
            let ed = cx.editor();
            let b = buffer_of(ed, first).unwrap();
            let source = ed.buffers.by_name("scratch").unwrap();
            let view = ned_core::list::target::selected_window(ed).unwrap();
            ops::show(ed, view, source).unwrap();
            let other = ops::split(cx, view, Axis::Vertical, true, None).unwrap();
            ops::select(cx.editor(), view).unwrap();
            (second, invocation(cx), other, b)
        });
        let files = context::Context::Files(vec![(h.path("picture.gif"), "picture.gif".into())]);
        h.run("attach", move |core| async move {
            let started = core
                .update(|cx| hub::acp_link(cx.editor(), first).unwrap().started.take().unwrap())
                .unwrap();
            let source = inv.buffer;
            let mut send = std::pin::pin!(context::send_to(&core, Asker::of(&inv), first, files, source));
            assert!(futures_util::poll!(send.as_mut()).is_pending());
            core.update(|cx| {
                let ed = cx.editor();
                ops::select(ed, other).unwrap();
                send_target::remember_agent(ed, source, second);
                ops::select(ed, inv.view).unwrap();
                apply_one(cx, first, Delta::Started(started), &mut None);
            })
            .unwrap();
            send.await.unwrap();
            core.update(|cx| {
                let ed = cx.editor();
                assert_eq!(context::attached(ed, thread).len(), 1);
                assert_eq!(ed.focused_view(inv.frame), Some(inv.view));
                assert_eq!(ed.views[inv.view].buffer, source);
            })
            .unwrap();
            let target = send_target::agent(&core, &inv, source, false, false)
                .await
                .unwrap();
            assert!(matches!(target, Recipient::Session(id) if id == second));
        })
        .expect("attachment finished");
        h.update(|cx| hub::kill(cx, second)).unwrap();
    }

    #[test]
    fn batched_picture_reads_stay_with_the_draft_that_requested_them() {
        use std::io;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use agent_client_protocol_schema::v1::ImageContent;
        use ned_platform::fs::ssh::is_remote;
        use ned_platform::fs::{Bytes, DirEntry, SaveRequest, SavedFile, Stat, Vfs};

        use crate::acp::{draft, images};
        use crate::composer;
        use crate::context::Context;

        struct Pictures {
            inner: Arc<dyn Vfs>,
            batches: Arc<AtomicUsize>,
        }

        impl Vfs for Pictures {
            fn stat_many(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, Vec<Option<Stat>>> {
                if !paths.iter().any(|p| is_remote(p)) {
                    return self.inner.stat_many(paths);
                }
                self.batches.fetch_add(1, Ordering::Relaxed);
                Box::pin(async move {
                    if paths.iter().any(|p| p.ends_with("growing.gif")) {
                        tokio::task::yield_now().await;
                    }
                    let size = |path: PathBuf| {
                        let len = match path.file_name()?.to_str()? {
                            "large.gif" => 5 << 20,
                            "growing.gif" => 6,
                            "small.gif" => return None,
                            _ => panic!("unexpected metadata request for {path:?}"),
                        };
                        Some(Stat {
                            len,
                            ..Stat::default()
                        })
                    };
                    paths.into_iter().map(size).collect()
                })
            }

            fn read(&self, path: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
                if !is_remote(path) {
                    return self.inner.read(path);
                }
                assert!(path.ends_with("growing.gif") || path.ends_with("small.gif"));
                let growing = path.ends_with("growing.gif");
                Box::pin(async move {
                    tokio::task::yield_now().await;
                    Ok(if growing {
                        Bytes::from_static(b"GIF89a123456789")
                    } else {
                        Bytes::from_static(b"GIF89a1234")
                    })
                })
            }

            fn stat(&self, path: &Path) -> BoxFuture<'_, io::Result<Stat>> {
                assert!(!is_remote(path));
                self.inner.stat(path)
            }

            fn list_dir(&self, path: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
                self.inner.list_dir(path)
            }

            fn save(
                &self,
                path: &Path,
                data: Bytes,
                req: &SaveRequest,
            ) -> BoxFuture<'_, io::Result<SavedFile>> {
                self.inner.save(path, data, req)
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let batches = Arc::clone(&calls);
        let mut services = ext::services("integration");
        services.vfs = Some(Arc::new(move |inner| {
            Arc::new(Pictures {
                inner,
                batches: Arc::clone(&batches),
            })
        }));
        let Some((mut h, id, _)) = session_with("images", services) else {
            return;
        };
        h.wait_for(|h| phase(h, id) == Some(Phase::Ready), LIMIT)
            .expect("ready");
        let inv = h.update(|cx| {
            let inv = crate::first_prompt::tests::invocation(cx);
            // Only the small picture fits in the typed draft's remaining 12 raw bytes.
            let picture = |data| {
                let mut file =
                    images::Attachment::from(Context::Files(vec![("old.gif".into(), "old".into())]));
                file.images.insert(0, ImageContent::new(data, "image/gif").into());
                file
            };
            let mut attached = vec![picture("a".repeat((8 << 20) - 8)); 3];
            draft::recover(cx.editor(), inv.buffer, "recovered".into(), attached.clone());
            composer::remember(cx.editor(), "codex".into(), "sent");
            attached.push(picture("R0lGODlh".into()));
            let typed = draft::Draft {
                text: "typed".into(),
                attached,
            };
            composer::restore_draft(cx, inv.buffer, typed).unwrap();
            inv
        });
        let b = inv.buffer;
        let files = (0..495)
            .map(|i| format!("{i}/large.gif"))
            .chain(["growing.gif", "notes.txt", "small.gif"].map(String::from));
        let ctx = Context::Files(
            files
                .map(|name| (format!("/ssh:host:/{name}").into(), name))
                .collect(),
        );
        let _ = h.run("attach", move |core| async move {
            let mut attach = std::pin::pin!(images::attach(&core, id, ctx, &inv.cancel));
            assert!(futures_util::poll!(attach.as_mut()).is_pending());
            core.update(|cx| composer::walk(cx, &inv, 1)).unwrap().unwrap();
            assert!(futures_util::poll!(attach.as_mut()).is_pending());
            assert!(core.update(|cx| composer::walk(cx, &inv, 1)).unwrap().is_err());
            attach.await.unwrap();
        });
        h.wait_for(
            |h| h.core().read(|r| !context::attaching(r.editor(), b)).unwrap(),
            LIMIT,
        )
        .unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 4);
        h.update(|cx| {
            use ned_core::edit::commit::{redo_buffer, undo_buffer};

            assert_eq!(context::attached(cx.editor(), b).len(), 3);
            let inv = crate::first_prompt::tests::invocation(cx);
            let check_picture = |ed: &Editor| {
                let attached = context::attached(ed, b);
                assert_eq!(attached.len(), 5);
                assert_eq!(attached[4].images.len(), 1);
                assert!(attached[4].images.contains_key(&497));
            };
            undo_buffer(cx, inv.view).unwrap();
            check_picture(cx.editor());
            redo_buffer(cx, inv.view).unwrap();
            assert_eq!(context::attached(cx.editor(), b).len(), 3);
            composer::walk(cx, &inv, -1).unwrap();
            check_picture(cx.editor());
        });
    }

    #[test]
    fn a_continuation_invalidates_an_already_read_reply_before_insertion() {
        use ned_acp::decode::Role;
        use ned_acp::thread::{Block, Delta as Change, Entry, EntryId, Message};

        let Some((mut h, id, _)) = session("ok") else {
            return;
        };
        h.wait_for(|h| phase(h, id) == Some(Phase::Ready), LIMIT)
            .expect("ready");
        let entry = EntryId(1);
        let (conn, origin) = h.update(|cx| {
            let conn = hub::acp_ref(cx.editor(), id).expect("link").conn;
            let message = Entry::Message(Message {
                role: Role::Agent,
                id: None,
                blocks: vec![Block::Text("one".into())],
                sent: false,
            });
            apply(
                cx,
                id,
                conn,
                [
                    Delta::TurnStarted {
                        label: String::new(),
                        continuation: false,
                    },
                    Delta::Thread(Change::Added(entry, message)),
                    Delta::TurnEnded(TurnEnd::Stopped(Stop::EndTurn)),
                ],
                None,
            );
            let ed = cx.editor();
            (
                conn,
                context::ReplyOrigin::of(ed, hub::session_ref(ed, id).expect("session")),
            )
        });
        let current = h.run("reply", move |core| async move {
            let read = origin.reported_reply(&core).await.expect("read");
            assert_eq!(read.as_deref(), Some("one"));
            core.update(|cx| {
                apply(
                    cx,
                    id,
                    conn,
                    [
                        Delta::Thread(Change::Appended {
                            id: entry,
                            text: " two".into(),
                        }),
                        Delta::Thread(Change::Pushed {
                            id: entry,
                            block: Block::Text("three".into()),
                        }),
                    ],
                    None,
                );
                assert!(matches!(
                    origin.newest_reply(cx.editor(), read),
                    Err(CmdError::Cancelled)
                ));
            })
            .expect("update");
            crate::acp::reply::read(&core, id).await.expect("continued reply")
        });
        assert_eq!(current.as_deref(), Some("one two\nthree"));
    }

    #[test]
    fn stopping_during_capture_withdraws_the_prompt_before_delivery() {
        use ned_acp::decode::Role;
        use ned_acp::thread::{Block, Delta as Change, Entry, EntryId, Message};

        let Some((mut h, id, _)) = session("ok") else {
            return;
        };
        h.wait_for(|h| phase(h, id) == Some(Phase::Ready), LIMIT)
            .expect("ready");
        let log = h.update(|cx| {
            prompt::send(cx, id, "first", CancelToken::never(), None).expect("accepted");
            Arc::clone(hub::acp_ref(cx.editor(), id).expect("session").handle.log())
        });
        h.wait_for(
            |h| h.core().read(|r| hub::state_of(r.editor(), id)).expect("state") == Some(AgentState::Done),
            LIMIT,
        )
        .expect("first turn finished");
        let reply = h.run("stop", move |core| async move {
            let mut send = std::pin::pin!(crate::api::prompt(&core, id, "second", None));
            assert!(futures_util::poll!(send.as_mut()).is_pending());
            core.update(|cx| {
                let conn = hub::acp_ref(cx.editor(), id).expect("session").conn;
                let late = Entry::Message(Message {
                    role: Role::Agent,
                    id: None,
                    blocks: vec![Block::Text("late".into())],
                    sent: false,
                });
                apply(
                    cx,
                    id,
                    conn,
                    [Delta::Thread(Change::Added(EntryId(99), late))],
                    None,
                );
                cancel(cx, id).expect("stopped");
                assert!(hub::acp_ref(cx.editor(), id).is_some_and(|link| link.turn.is_none()));
            })
            .expect("update");
            assert!(send.await.is_err());
            crate::acp::reply::read(&core, id).await.expect("first reply")
        });
        assert_eq!(reply.as_deref(), Some("You said: first"));
        assert_eq!(
            log.after(0)
                .iter()
                .filter(|entry| entry.text.ends_with("session/prompt"))
                .count(),
            1
        );
    }

    #[test]
    fn a_queued_prompt_waiting_for_a_setting_keeps_the_session_working() {
        let Some((mut h, id, conn, _)) = asking() else {
            return;
        };
        h.update(|cx| {
            hub::acp_link(cx.editor(), id).expect("link").changing = Some(options::Change {
                key: Arc::from("model"),
                value: options::SettingValue::Id(Arc::from("slow")),
                mode: false,
                preference: Some(preferences::Preference::Model),
                implicit: false,
                model_applied: None,
            });
            let cancel = CancelToken::detached();
            prompt::send(cx, id, "next", cancel.clone(), None).expect("queued");
            apply(
                cx,
                id,
                conn,
                [Delta::TurnEnded(TurnEnd::Stopped(Stop::EndTurn))],
                None,
            );
            let session = hub::session(cx.editor(), id).expect("session");
            assert_eq!(session.state, AgentState::Working);
            assert_eq!(session.turn, 1);
            prompt::discard(cx, id, &cancel);
            assert_eq!(hub::state_of(cx.editor(), id), Some(AgentState::Idle));
        });
    }

    #[test]
    fn a_prompt_the_connection_refuses_starts_no_turn() {
        let Some((mut h, id, conn, _)) = asking() else {
            return;
        };
        h.update(|cx| {
            apply(
                cx,
                id,
                conn,
                [Delta::TurnEnded(TurnEnd::Stopped(Stop::EndTurn))],
                None,
            );
            let mut sent = prompt::send(cx, id, "again", CancelToken::never(), None).expect("accepted");
            assert!(matches!(
                sent.delivered.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ));
            assert_eq!(hub::state_of(cx.editor(), id), Some(AgentState::Working));
            apply(
                cx,
                id,
                conn,
                [Delta::Refused("the session is closing".to_owned())],
                None,
            );
            assert!(sent.delivered.try_recv().expect("refusal").is_err());
            assert_eq!(hub::state_of(cx.editor(), id), Some(AgentState::Error));
            assert!(hub::acp_ref(cx.editor(), id).is_some_and(|link| link.turn.is_none()));
        });
    }

    #[test]
    fn a_disconnected_thread_never_targets_the_only_agent() {
        let Some((mut h, id, ..)) = asking() else { return };
        let inv = h.update(|cx| {
            let b = buffer_of(cx.editor(), id).expect("the live thread");
            let thread = buffer::thread(cx.editor(), b).expect("the thread").clone();
            let other = buffer::create(cx, thread).expect("another thread");
            let view = crate::first_prompt::tests::invocation(cx).view;
            buffer::note(cx, other, "private");
            cx.editor().show_buffer(view, other);
            assert_eq!(hub::current(cx.editor(), view, other), None);
            assert!(matches!(hub::project_target(cx.editor(), view, other), Ok(None)));
            assert_eq!(hub::automatic(cx.editor(), view, other), None);
            crate::send_target::remember_agent(cx.editor(), other, id);
            let sels = &mut cx.editor().views[view].sels;
            sels.set(
                0,
                ned_text::Selection {
                    head: 7,
                    mark: Some(0),
                    goal: None,
                },
            );
            sels.set_region(ned_text::RegionState::Active);
            crate::first_prompt::tests::invocation(cx)
        });
        let lookup = inv.clone();
        let target = h.run(
            "target",
            move |core| async move { hub::target(&core, &lookup).await },
        );
        assert!(target.expect("the lookup ran").is_err());
        let sent = h.run("agents.send", move |core| context::send_command(core, inv));
        let err = sent.expect("the send ran").expect_err("no automatic recipient");
        assert_eq!(err.to_string(), disconnected().to_string());
        let b = h.update(|cx| buffer_of(cx.editor(), id).expect("the thread"));
        assert!(h.update(|cx| context::attached(cx.editor(), b).is_empty()));
    }

    #[test]
    fn a_second_cancel_reaches_the_agent_and_a_replacement_waits_for_its_answer() {
        let Some((mut h, id, _)) = session("ok") else {
            return;
        };
        h.wait_for(|h| phase(h, id) == Some(Phase::Ready), LIMIT)
            .expect("ready");
        let name = h.update(|cx| {
            prompt::send(cx, id, "/script cancel-twice", CancelToken::never(), None).expect("sent");
            hub::name_of(cx.editor(), id).expect("the thread")
        });
        h.wait_for(|h| h.buffer(&name).contains("\n  working\n"), LIMIT)
            .expect("first prompt delivered");
        h.update(|cx| {
            cancel(cx, id).expect("first stop");
            cancel(cx, id).expect("second stop");
            let sent = prompt::send(cx, id, "replacement", CancelToken::never(), None).expect("queued");
            assert!(sent.queued);
        });
        h.wait_for(|h| h.buffer(&name).contains("You said: replacement"), LIMIT)
            .expect("the replacement ran after cancellation");
    }

    #[test]
    fn killing_an_agent_at_work_is_no_failure() {
        let Some((mut h, id, conn, _)) = asking() else {
            return;
        };
        h.update(|cx| {
            let before = hub::session(cx.editor(), id).expect("the session").turn;
            let (done, mut result) = oneshot::channel();
            let waiter = prompt::Waiter {
                until: vec![AgentState::Working],
                done,
            };
            prompt::send(cx, id, "later", CancelToken::never(), Some(waiter)).expect("queued");
            assert!(crate::send_target::can_receive(cx.editor(), id));
            hub::kill(cx, id).expect("killed");
            assert!(!crate::send_target::can_receive(cx.editor(), id));
            assert!(hub::acp_ref(cx.editor(), id).expect("ending").next.is_none());
            apply(
                cx,
                id,
                conn,
                [Delta::TurnEnded(TurnEnd::Stopped(Stop::EndTurn))],
                None,
            );
            assert!(result.try_recv().expect("prompt dropped").is_err());
            assert_eq!(hub::session(cx.editor(), id).expect("the session").turn, before);
            assert!(prompt::send(cx, id, "again", CancelToken::never(), None).is_err());
            let text = context::Context::Text {
                from: "scratch".into(),
                text: "too late".into(),
            };
            assert!(context::deliver(cx, id, &text).is_err());
            let b = buffer_of(cx.editor(), id).expect("the thread");
            assert!(context::attached(cx.editor(), b).is_empty());
        });
        h.wait_for(|h| phase(h, id).is_none(), LIMIT)
            .expect("the session went");
        let messages = h.buffer("Messages");
        assert!(!messages.contains("failed"), "{messages}");
    }

    #[test]
    fn a_review_closing_after_its_turn_cannot_answer_the_next_waiter() {
        let Some((mut h, id, _)) = session("ok") else {
            return;
        };
        h.update(crate::review::buffer::register_test_faces);
        h.wait_for(|h| phase(h, id) == Some(Phase::Ready), LIMIT)
            .expect("ready");
        let write = format!("/script fs-write {}", h.path("a.txt").display());
        let (done, mut result) = oneshot::channel();
        h.update(|cx| {
            prompt::send(cx, id, &write, CancelToken::never(), None).expect("sent");
            let waiter = prompt::Waiter {
                until: crate::api::SETTLED.to_vec(),
                done,
            };
            prompt::send(cx, id, "next", CancelToken::never(), Some(waiter)).expect("queued");
        });
        wait_blocked(&mut h, id);
        h.update(|cx| {
            let conn = hub::acp_ref(cx.editor(), id).expect("the link").conn;
            apply(
                cx,
                id,
                conn,
                [Delta::TurnEnded(TurnEnd::Stopped(Stop::EndTurn))],
                None,
            );
            assert_eq!(hub::state_of(cx.editor(), id), Some(AgentState::Working));
            assert!(matches!(
                result.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
        });
    }

    #[test]
    fn a_failed_login_leaves_the_reason_and_the_way_to_retry() {
        let Some((mut h, id, _)) = session("slow-auth") else {
            return;
        };
        h.wait_for(|h| h.screen().contains("Log in now?"), LIMIT)
            .expect("asked");
        assert!(h.screen().contains("Authentication required"));
        h.advance(Duration::from_millis(500)).keys("M-y").settle();
        h.update(|cx| {
            let conn = hub::acp_ref(cx.editor(), id).expect("a link").conn;
            let why = "the login failed: no network".to_owned();
            apply(cx, id, conn, [Delta::Failed(why)], None);
        });
        let name = h.update(|cx| {
            let b = buffer_of(cx.editor(), id).expect("the conversation");
            cx.editor().buffers.get(b).expect("the buffer").name().to_string()
        });
        let text = h.buffer(&name);
        assert!(text.contains("no network"), "{text}");
        assert!(text.contains("Log in once in a terminal"), "{text}");
        assert!(text.contains("agents.acp_retry"), "{text}");
    }

    #[test]
    fn cancelling_a_login_in_a_terminal_ends_the_terminal_and_the_session() {
        let Some((mut h, id, fake)) = session("ok") else {
            return;
        };
        h.wait_for(|h| phase(h, id) == Some(Phase::Ready), LIMIT)
            .expect("ready");
        let login = h.update(|cx| {
            // The fake waits for messages, as a login waits for the user.
            let b = manager::spawn(
                cx,
                TermSpec {
                    name: Arc::from("codex login"),
                    kind: TermKind::Login,
                    argv: vec![OsString::from(fake)],
                    cwd: std::env::temp_dir(),
                    env: Vec::new(),
                    placement: Placement::Popup,
                    state: TermState::Char,
                    follow: false,
                },
            )
            .expect("a terminal");
            crate::detect::watch(cx, b, None);
            assert!(!crate::detect::recheck(cx, b), "no agent is looked for in it");
            login_started(cx, id, b);
            b
        });
        let jobs = |h: &Harness| h.core().services().jobs.list().len();
        h.wait_for(|h| jobs(h) == 1, LIMIT)
            .expect("the first connection's adapter ended");
        assert_eq!(phase(&h, id), Some(Phase::LoginTerminal(login)));
        let (view, entry) = h.update(|cx| {
            let ed = cx.editor();
            let thread = buffer_of(ed, id).expect("thread");
            let view = ed.view_showing(thread).expect("thread window");
            let entry = crate::live_rows::Entry::of(ed, thread).expect("agent row");
            let frame = ed.frame_showing(view).expect("frame");
            let within = ned_core::space::space_of(ed, frame);
            ned_core::view::ops::select(ed, view).expect("select thread");
            crate::live::visit_in(cx, frame, entry.buffer, Some(within)).expect("open row");
            assert_eq!(hub::selected_buffer(cx.editor()), Some(login));
            ned_core::view::ops::select(cx.editor(), view).expect("select thread");
            (view, entry)
        });
        h.run("actions", move |core| async move {
            crate::live_actions::menu(core, view, entry).await.expect("menu")
        });
        h.type_text("Open").keys("RET");
        assert_eq!(h.update(|cx| hub::selected_buffer(cx.editor())), Some(login));
        h.update(|cx| cancel(cx, id)).expect("cancelled");
        assert_eq!(phase(&h, id), None, "the session went");
        h.wait_for(|h| jobs(h) == 0, LIMIT).expect("the login ended");
    }

    #[test]
    fn closing_the_logins_terminal_fails_the_login() {
        let Some((mut h, id, _)) = session("ok") else {
            return;
        };
        h.wait_for(|h| phase(h, id) == Some(Phase::Ready), LIMIT)
            .expect("ready");
        h.update(|cx| {
            let b = cx.editor().buffers.by_name("scratch").expect("scratch");
            login_started(cx, id, b);
            hub::buffer_killed(cx, b);
        });
        assert_eq!(phase(&h, id), Some(Phase::Ended));
        let exited = h.update(|cx| {
            let ed = cx.editor();
            let row = crate::live_rows::Entry::of(ed, buffer_of(ed, id)?)?;
            Some(row.exited(ed))
        });
        assert_eq!(exited, Some(true), "Live lists it with what has exited");
        let ended = h.update(|cx| hub::session(cx.editor(), id)).expect("the session");
        assert_eq!(ended.state, AgentState::Error);
        assert_eq!(
            ended.reason.as_deref(),
            Some("the login failed: its terminal was closed")
        );
    }

    #[test]
    fn only_the_connection_ends_an_acp_session() {
        let Some((mut h, id, _)) = session("ok") else {
            return;
        };
        h.wait_for(|h| phase(h, id) == Some(Phase::Ready), LIMIT)
            .expect("ready");
        // A program under the adapter may report the end of a session of its own.
        h.update(|cx| hub::end(cx, id));
        assert_eq!(phase(&h, id), Some(Phase::Ready));
    }
}
