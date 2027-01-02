// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! A shell-launched session lasts while the agent occupies the shell. A dedicated terminal
//! keeps its result until the buffer closes or the program restarts.

use ned_core::redisplay::modeline::WorkerActivity;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::hash::{BuildHasher, RandomState};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ned_api::methods::reach::AgentProject;
use ned_api::server::identity;
use ned_base::{BufferId, CancelToken, SessionId, TimerId, ViewId, WireId};
use ned_core::command::args::{ArgSpec, ArgValue};
use ned_core::command::def::{CmdResult, CommandDef, Handler};
use ned_core::command::dispatch::{CommandEnd, PostInvocationHook};
use ned_core::command::invocation::{Invocation, Prefix};
use ned_core::event::bus::BufferKinds;
use ned_core::event::kinds::EventKind;
use ned_core::project::root::{self, cached_root, find_root};
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::value::{Callback, Handle, Value};
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_display::{KeyInput, TermState};
use ned_git::checkpoint::CheckpointRef;
use ned_platform::proc::{Group, GroupSignal};
use ned_proc::{ExitInfo, ExitStatus};
use ned_term::manager::{self, Placement, TermInput, TermKind, TermSpec};
use rustc_hash::FxHashMap;
use slotmap::SlotMap;
use tokio::sync::Notify;

use crate::acp;
use crate::acp::session::{Link, Phase};
use crate::arbiter::{self, View, Views};
use crate::claude::hooks;
use crate::composer::AgentChoice;
use crate::git::Place;
use crate::session::{AgentSession, AgentState, ResumeSpec, StateSource, Surface, WaitFor};
use crate::{context, detect, first_prompt, list, list_buffer, notify, resume};

/// Delay before passive viewing acknowledges a wait or error.
pub const SEEN_AFTER: Duration = Duration::from_secs(1);

pub const STATE_CHANGED: &str = "agent.state_changed";

pub const DETECTED: &str = "agent.detected";

/// The event [`link_native`] fires when it sets or changes a session's native id.
pub const SESSION_CHANGED: &str = "agent.session_changed";

/// A process exit can fire this event while its terminal still holds the session.
pub const EXITED: &str = "agent.exited";

/// Give the foreground group time to exit after Terminate before sending Kill.
const KILL_GRACE: Duration = Duration::from_millis(1500);

ned_core::declare_options! {
    /// The agent to start by default. Use its key (for example, `codex`), even if you set a different display label.
    pub DEFAULT_KIND: Arc<str> = "agents.default", default Arc::from("claude"), scopes GLOBAL | PROJECT;
    /// The terminal command to run when starting the default agent without a prefix.
    /// Use a prefix to choose its ACP conversation instead.
    /// Leave it empty to run the agent's own program. ned splits the command into shell words
    /// (`claude --model opus`). Quote paths with spaces.
    /// If the first word is the agent's name, `agents.executables` applies.
    pub PROGRAM: Arc<str> = "agents.program", default Arc::from(""), scopes GLOBAL | PROJECT,
        example Arc::from("claude --model opus");
    /// The program each agent runs, by its label (`claude`, `codex`, …), in place of its own name.
    /// A path (`~` is your home directory), or a name looked up in `PATH` (`env.path_prepend` included).
    /// Every start of the agent with its own command runs it: `agents.new_here`, `agents.new_project` and
    /// `agents.new_worktree` (with a prefix too, and `agents.program`'s command when its first word is the
    /// agent's name), `ned.agents.start` and the API's `agent.start` without a command, and a session's
    /// resume. A change applies to the agents started from then on.
    pub EXECUTABLES: BTreeMap<Arc<str>, Arc<str>> = "agents.executables", default BTreeMap::new(),
        scopes GLOBAL,
        example BTreeMap::from([(Arc::from("claude"), Arc::from("~/.claude/local/claude"))]);
    /// Show a new agent's terminal or ACP conversation in `window` (the selected window), `popup` or `tab`.
    pub PLACEMENT: Arc<str> = "agents.placement", default Arc::from("window"), scopes GLOBAL | PROJECT,
        type ned_core::option::OptType::Enum(Arc::from([Arc::from("window"), Arc::from("popup"), Arc::from("tab")]));
    /// Ask which agent to start, including when sending context starts one.
    /// The picker lists installed agents with `agents.default` first. For an agent in
    /// `agents.use_acp`, choose its name for a conversation or the terminal row for its own program.
    /// When off, ned starts the default agent using `agents.use_acp` unless you supply a prefix or
    /// set a terminal command in `agents.program`.
    pub CHOOSE: bool = "agents.choose", default true, scopes GLOBAL | PROJECT, example false;
    /// Include the active region as context when starting an agent.
    /// `agents.new_here` and `agents.new_project` leave it in the agent's input for your
    /// question, or attach it to the first prompt of an ACP agent. Explicit sends ignore this setting.
    pub NEW_SENDS_REGION: bool = "agents.new_sends_region", default true, scopes GLOBAL | PROJECT, example false;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateReport {
    pub session: SessionId,
    pub source: StateSource,
    pub state: AgentState,
    pub reason: Option<Arc<str>>,
}

#[derive(Clone, Debug)]
pub struct AgentSpec {
    pub kind: Arc<str>,
    /// Empty runs the manifest's default command.
    pub argv: Vec<OsString>,
    pub cwd: PathBuf,
    pub project: Option<PathBuf>,
    pub placement: Placement,
}

#[derive(Default)]
pub(crate) struct Hub {
    sessions: SlotMap<SessionId, Entry>,
    by_buffer: FxHashMap<BufferId, SessionId>,
    ticks: u64,
    changes: Rc<Notify>,
}

pub(crate) struct Entry {
    checkpoint_key: std::cell::OnceCell<Arc<str>>,
    checkpoint_roots: FxHashMap<Arc<str>, PathBuf>,
    /// The first checkpoint or last finished review. During lookup this pins the first resumed capture.
    review_base: Option<CheckpointRef>,
    lookup_review_base: bool,
    /// The process under an ACP adapter can name a different transcript.
    transcript_id: Option<Arc<str>>,
    prompt: u64,
    awaiting_checkpoint: Option<CancelToken>,
    pub(crate) session: AgentSession,
    views: Views,
    /// The PID registered with ned-api can be a foreground group member other than the leader.
    pid: Option<u32>,
    own_terminal: bool,
    /// The tick of its last use: shown in the selected window, visited, prompted.
    used: u64,
    seen_timer: Option<TimerId>,
    started_by: Option<SessionId>,
    /// The user ended it (`agents.kill`): its exit is no error to show.
    killed: bool,
    cwd: Option<PathBuf>,
    /// Ignore directory reports from feeds already received when the agent named its directory.
    cwd_through: u64,
    /// A report contradicts a visible blocker and awaits a fresh screen read.
    awaiting_screen: bool,
    /// Kept from delivery of Escape until the turn or session ends.
    cancelling: Option<WorkerActivity>,
    acp: Option<Box<Link>>,
}

fn hub(ed: &Editor) -> Option<&Hub> {
    ed.ext.get::<Hub>()
}

fn hub_mut(ed: &mut Editor) -> &mut Hub {
    ed.ext.get_or_default::<Hub>()
}

fn entry_mut(ed: &mut Editor, id: SessionId) -> Option<&mut Entry> {
    ed.ext.get_mut::<Hub>()?.sessions.get_mut(id)
}

pub(crate) fn each(ed: &Editor) -> impl Iterator<Item = &AgentSession> {
    hub(ed)
        .into_iter()
        .flat_map(|h| h.sessions.values().map(|e| &e.session))
}

pub(crate) fn state_of(ed: &Editor, id: SessionId) -> Option<AgentState> {
    session_ref(ed, id).map(|s| s.state)
}

pub(crate) fn surface_of(ed: &Editor, id: SessionId) -> Option<Surface> {
    session_ref(ed, id).map(|s| s.surface)
}

pub(crate) fn name_of(ed: &Editor, id: SessionId) -> Option<String> {
    session_ref(ed, id).map(|s| s.name(ed))
}

/// The checkpoint namespace is chosen once per conversation, before any asynchronous write.
pub(crate) fn checkpoint_key(ed: &Editor, id: SessionId) -> Option<Arc<str>> {
    let entry = hub(ed)?.sessions.get(id)?;
    Some(Arc::clone(entry.checkpoint_key.get_or_init(|| {
        entry
            .session
            .checkpoints
            .first()
            .map(|c| Arc::clone(&c.session))
            .or_else(|| {
                let session = &entry.session;
                if let Surface::Acp(b) = session.surface {
                    // Only reopenable ids survive the adapter process.
                    let native = acp::sessions::native(ed, b)?;
                    let key = format!("{}\0{native}", session.kind);
                    let digest = ned_core::project::sha256::hex(key.as_bytes());
                    Some(Arc::from(format!("acp-{digest}")))
                } else {
                    session.native_id.clone()
                }
            })
            .unwrap_or_else(|| {
                // Git refs outlive the session table. A restart can reuse the same slot.
                let nonce = RandomState::new().hash_one(id);
                Arc::from(format!("agent-{nonce:016x}"))
            })
    })))
}

pub(crate) fn gone() -> CmdError {
    CmdError::user("The agent session has ended")
}

pub(crate) fn not_connected() -> CmdError {
    CmdError::user("The agent is not connected")
}

pub fn sessions(ed: &Editor) -> Vec<AgentSession> {
    let mut all: Vec<AgentSession> = hub(ed)
        .map(|h| h.sessions.values().map(|e| e.session.clone()).collect())
        .unwrap_or_default();
    all.sort_by(arbiter::attention_order);
    all
}

pub fn session(ed: &Editor, id: SessionId) -> Option<AgentSession> {
    session_ref(ed, id).cloned()
}

pub(crate) fn session_ref(ed: &Editor, id: SessionId) -> Option<&AgentSession> {
    Some(&hub(ed)?.sessions.get(id)?.session)
}

/// Whether ned started session `id`'s terminal for its agent. It stays so after the agent's exit.
pub(crate) fn has_own_terminal(ed: &Editor, id: SessionId) -> bool {
    hub(ed)
        .and_then(|h| h.sessions.get(id))
        .is_some_and(|e| e.own_terminal)
}

pub(crate) fn state_and_source(ed: &Editor, id: SessionId) -> Option<(AgentState, Option<StateSource>)> {
    let s = session_ref(ed, id)?;
    Some((s.state, s.source))
}

pub fn session_in(ed: &Editor, buffer: BufferId) -> Option<SessionId> {
    hub(ed)?.by_buffer.get(&buffer).copied()
}

pub(crate) fn for_buffer(ed: &Editor, buffer: BufferId) -> Option<&AgentSession> {
    let hub = hub(ed)?;
    Some(&hub.sessions.get(*hub.by_buffer.get(&buffer)?)?.session)
}

pub(crate) fn live_kind(ed: &Editor, id: SessionId, kind: &str) -> bool {
    hub(ed)
        .and_then(|hub| hub.sessions.get(id))
        .is_some_and(|e| &*e.session.kind == kind && e.views.get(StateSource::Process).is_none())
}

pub fn find_native(ed: &Editor, kind: &str, native_id: &str) -> Option<SessionId> {
    let kind = detect::label(ed, kind).unwrap_or_else(|| Arc::from(kind));
    hub(ed)?
        .sessions
        .iter()
        .filter(|(_, e)| {
            e.session.kind == kind
                && (e
                    .session
                    .cli_session_id()
                    .is_some_and(|id| id.as_ref() == native_id)
                    || e.transcript_id.as_deref() == Some(native_id))
                && e.views.get(StateSource::Process).is_none()
        })
        .max_by_key(|(_, e)| e.session.surface != Surface::External)
        .map(|(id, _)| id)
}

/// Take `notified()` before checking the state to avoid missing a change.
pub(crate) fn changes(ed: &mut Editor) -> Rc<Notify> {
    Rc::clone(&hub_mut(ed).changes)
}

/// An agent may drive sessions it started without asking the user.
pub(crate) fn set_starter(ed: &mut Editor, id: SessionId, by: SessionId) {
    if let Some(entry) = entry_mut(ed, id) {
        entry.started_by = Some(by);
    }
}

pub(crate) fn started_by(ed: &Editor, id: SessionId) -> Option<SessionId> {
    hub(ed)?.sessions.get(id)?.started_by
}

pub(crate) fn touch(ed: &mut Editor, id: SessionId) {
    let _ = touch_entry(ed, id);
}

fn touch_entry(ed: &mut Editor, id: SessionId) -> Option<&mut Entry> {
    let hub = hub_mut(ed);
    hub.ticks += 1;
    let tick = hub.ticks;
    let entry = hub.sessions.get_mut(id)?;
    entry.used = tick;
    Some(entry)
}

pub fn start(cx: &mut Cx<'_>, spec: AgentSpec) -> Result<SessionId, CmdError> {
    start_with_names(cx, spec, None)
}

pub(crate) fn start_with_names(
    cx: &mut Cx<'_>,
    spec: AgentSpec,
    saved: Option<&ned_core::session::recipe::Restoring>,
) -> Result<SessionId, CmdError> {
    let (kind, argv) = command(cx.editor(), &spec)?;
    let b = manager::spawn_for_project(
        cx,
        TermSpec {
            name: Arc::clone(&kind),
            kind: TermKind::Agent(Arc::clone(&kind)),
            argv,
            cwd: spec.cwd.clone(),
            env: Vec::new(),
            placement: spec.placement,
            state: TermState::Char,
            follow: false,
        },
        spec.project.as_deref(),
        saved,
        |cx, b, root| {
            let ed = cx.editor();
            if let Some(id) = session_in(ed, b)
                && let Some(entry) = entry_mut(ed, id)
                && entry.session.project.as_ref() != Some(&root)
            {
                entry.session.project = Some(root);
                list_buffer::changed(cx);
                ned_core::buffer::state::state_changed(cx);
            }
        },
    )?;
    let project = spec.project.or_else(|| project_of(cx.editor(), &spec.cwd));
    // Keep the original command for resume detection even with an executable override.
    let command = ResumeSpec {
        argv: spec.argv,
        cwd: spec.cwd,
    };
    resume::remember_command(cx.editor(), b, &kind, &command);
    Ok(launched(cx, b, kind, project, command.cwd))
}

pub(crate) fn command(ed: &Editor, spec: &AgentSpec) -> Result<(Arc<str>, Vec<OsString>), CmdError> {
    let kind = known_kind(ed, &spec.kind)?;
    let argv = if spec.argv.is_empty() {
        default_argv(&kind)
    } else {
        spec.argv.clone()
    };
    let argv = with_executable(ed, &kind, argv);
    Ok((kind, argv))
}

fn default_argv(kind: &str) -> Vec<OsString> {
    vec![OsString::from(detect::executable(kind))]
}

fn known_kind(ed: &Editor, kind: &str) -> Result<Arc<str>, CmdError> {
    detect::label(ed, kind).ok_or_else(|| detect::unknown_agent(kind))
}

pub(crate) fn launched(
    cx: &mut Cx<'_>,
    b: BufferId,
    kind: Arc<str>,
    project: Option<PathBuf>,
    cwd: PathBuf,
) -> SessionId {
    let id = insert(cx, kind, Surface::Terminal(b), project, Some(cwd), None);
    if let Some(entry) = entry_mut(cx.editor(), id) {
        entry.own_terminal = true;
    }
    first_prompt::open(cx, id);
    resume::link_command(cx, id, b);
    id
}

pub(crate) fn start_acp(
    cx: &mut Cx<'_>,
    b: BufferId,
    kind: Arc<str>,
    project: Option<PathBuf>,
    cwd: PathBuf,
) -> SessionId {
    let native = acp::sessions::native(cx.editor(), b);
    let reopened = native.is_some();
    let id = insert(cx, kind, Surface::Acp(b), project, Some(cwd), native);
    if reopened {
        let base = acp::sessions::review_base(cx, id, b);
        restore_review_base(cx.editor(), id, base);
    }
    if let Some(buffer) = cx.editor().buffers.get_mut(b) {
        buffer.ext.insert(ned_core::buffer::lifecycle::SessionJob(id));
    }
    id
}

pub(crate) fn acp_ref(ed: &Editor, id: SessionId) -> Option<&Link> {
    hub(ed)?.sessions.get(id)?.acp.as_deref()
}

pub(crate) fn acp_link(ed: &mut Editor, id: SessionId) -> Option<&mut Link> {
    entry_mut(ed, id)?.acp.as_deref_mut()
}

/// Count ACP prompts at submission. A queued prompt can start without a change of state.
pub(crate) fn begin_acp_turn(ed: &mut Editor, id: SessionId) {
    if let Some(entry) = touch_entry(ed, id) {
        entry.session.turn += 1;
    }
}

pub(crate) fn set_acp_link(ed: &mut Editor, id: SessionId, link: Link) {
    if let Some(entry) = entry_mut(ed, id) {
        entry.acp = Some(Box::new(link));
    }
}

/// The user ended session `id` (a kill, a stopped start): its end is no error to show.
pub(crate) fn mark_killed(cx: &mut Cx<'_>, id: SessionId) {
    if let Some(entry) = entry_mut(cx.editor(), id) {
        entry.killed = true;
        if let Some(link) = &entry.acp {
            link.questions.cancel();
        }
        ned_core::session::record::changed(cx);
    }
}

/// Whether the user ended session `id` ([`mark_killed`]).
pub(crate) fn was_killed(ed: &Editor, id: SessionId) -> bool {
    hub(ed)
        .and_then(|hub| hub.sessions.get(id))
        .is_some_and(|entry| entry.killed)
}

/// Shows that session `id`'s turn is being cancelled, until it reaches done or idle.
pub(crate) fn cancelling(cx: &mut Cx<'_>, id: SessionId, label: &str) {
    let text = format!("{label}: cancellation requested");
    if entry_mut(cx.editor(), id).is_some_and(|entry| entry.cancelling.is_some()) {
        cx.editor().message_literal(text);
        return;
    }
    let work = WorkerActivity::begin(cx, text, None);
    if let Some(entry) = entry_mut(cx.editor(), id) {
        entry.cancelling = Some(work);
    }
}

pub(crate) fn clear_cancel_activity(ed: &mut Editor, id: SessionId) {
    if let Some(work) = entry_mut(ed, id).and_then(|entry| entry.cancelling.take()) {
        work.clear(ed);
    }
}

/// Keep the result until retry or buffer close unless the user explicitly ended the session.
pub(crate) fn connection_ended(cx: &mut Cx<'_>, id: SessionId, failure: Option<Arc<str>>) {
    if was_killed(cx.editor(), id) {
        ended(cx, id, None);
        return;
    }
    let state = if failure.is_some() {
        AgentState::Error
    } else {
        AgentState::Done
    };
    record_end(cx, id, state, failure);
    if let Some(s) = session(cx.editor(), id) {
        emit_exit(cx, &s, None);
    }
}

/// Records that session `id`'s agent is gone while the session stays: no other source counts from now
/// on. The process id is released at once, so a future process cannot inherit its identity.
fn record_end(cx: &mut Cx<'_>, id: SessionId, state: AgentState, reason: Option<Arc<str>>) {
    let at = cx.services().clock.now();
    let Some(entry) = entry_mut(cx.editor(), id) else {
        return;
    };
    let pid = entry.pid.take();
    if state == AgentState::Error {
        entry.cancelling = None;
    }
    entry.views.set(
        StateSource::Process,
        View {
            state,
            wait_for: None,
            reason,
            request_id: None,
            at,
            visible_blocker: false,
        },
    );
    if let (Some(pid), Some(roles)) = (pid, identity::roles(cx.editor())) {
        roles.forget(pid);
    }
    apply_verdict(cx, id);
}

/// The program `agents.executables` names for agent `kind`, if any.
pub(crate) fn configured_executable(ed: &Editor, kind: &str) -> Option<Arc<str>> {
    let executables = ned_core::option::opt(ed, EXECUTABLES, BufferId::default(), Default::default());
    let program = executables.get(kind)?.trim();
    (!program.is_empty()).then(|| Arc::from(program))
}

/// Apply `agents.executables` only when the command names the agent's own program.
pub(crate) fn with_executable(ed: &Editor, kind: &str, mut argv: Vec<OsString>) -> Vec<OsString> {
    if let Some(first) = argv.first_mut()
        && first.as_os_str() == detect::executable(kind)
        && let Some(program) = configured_executable(ed, kind)
    {
        *first = OsString::from(&*program);
    }
    argv
}

pub(crate) fn project_of(ed: &Editor, dir: &Path) -> Option<PathBuf> {
    match cached_root(ed, dir).flatten() {
        Some(root) => Some(root.dir),
        None => (!dir.as_os_str().is_empty()).then(|| dir.to_path_buf()),
    }
}

pub fn register_external(
    cx: &mut Cx<'_>,
    kind: &str,
    native_id: &str,
    project: Option<PathBuf>,
) -> SessionId {
    if let Some(id) = find_native(cx.editor(), kind, native_id) {
        return id;
    }
    let kind: Arc<str> = detect::label(cx.editor(), kind).unwrap_or_else(|| Arc::from(kind));
    let resume = resume::spec(&kind, native_id, project.as_deref());
    let cwd = project.clone();
    let id = insert(
        cx,
        kind,
        Surface::External,
        project,
        cwd,
        Some(Arc::from(native_id)),
    );
    if let Some(entry) = entry_mut(cx.editor(), id) {
        entry.session.resume = resume;
    }
    id
}

/// Use the shell's last reported directory as the agent's initial working directory.
pub(crate) fn attach(cx: &mut Cx<'_>, b: BufferId, kind: Arc<str>) -> SessionId {
    let ed = cx.editor();
    let dir = ed.buffers.get(b).map(|buf| buf.dir.clone()).unwrap_or_default();
    let project = project_of(ed, &dir);
    let cwd = (!dir.as_os_str().is_empty()).then_some(dir);
    insert(cx, kind, Surface::Terminal(b), project, cwd, None)
}

/// Original kind of a shell or quake buffer while a detected agent occupies it.
struct BeforeAgent(Arc<str>);

fn insert(
    cx: &mut Cx<'_>,
    kind: Arc<str>,
    surface: Surface,
    project: Option<PathBuf>,
    cwd: Option<PathBuf>,
    native_id: Option<Arc<str>>,
) -> SessionId {
    let now = cx.services().clock.now();
    let started_at = cx.services().clock.wall();
    let pending = project
        .as_ref()
        .filter(|dir| {
            surface == Surface::External
                && cached_root(cx.editor(), dir).is_none_or(|p| {
                    p.is_some_and(|p| ned_core::project::config::files(cx.editor(), &p.dir).is_none())
                })
        })
        .cloned();
    let external_name = (surface == Surface::External).then(|| {
        let ed = cx.editor();
        let base = project.as_deref().map_or_else(
            || kind.to_string(),
            |dir| format!("{}/{}", ned_core::project::root::display_name(ed, dir), kind),
        );
        if pending.is_some() {
            ed.buffers.hold_external(&base)
        } else {
            ed.buffers.reserve_external(&base)
        }
    });
    let hub = hub_mut(cx.editor());
    hub.ticks += 1;
    let created = hub.ticks;
    let id = hub.sessions.insert_with_key(|id| Entry {
        checkpoint_key: Default::default(),
        checkpoint_roots: Default::default(),
        review_base: None,
        lookup_review_base: false,
        transcript_id: None,
        awaiting_checkpoint: None,
        prompt: 0,
        session: AgentSession {
            id,
            kind,
            surface,
            external_name,
            project,
            native_id,
            resume: None,
            state: AgentState::Unknown,
            wait_for: None,
            reason: None,
            source: None,
            started_at,
            created,
            since: now,
            seen: true,
            turn: 0,
            request: 0,
            request_id: None,
            checkpoints: Vec::new(),
        },
        views: Views::default(),
        pid: None,
        own_terminal: false,
        used: created,
        seen_timer: None,
        started_by: None,
        killed: false,
        cwd,
        cwd_through: 0,
        awaiting_screen: false,
        cancelling: None,
        acp: None,
    });
    if let Some(b) = surface.buffer() {
        hub.by_buffer.insert(b, id);
    }
    hub.changes.notify_waiters();
    if let Some(id) = surface.buffer()
        && let Some(b) = cx.editor().buffers.get_mut(id)
        && matches!(
            b.props.kind.as_ref(),
            ned_core::buffer::kind::TERMINAL | ned_core::buffer::kind::QUAKE
        )
    {
        b.ext.insert(BeforeAgent(std::mem::replace(
            &mut b.props.kind,
            ned_core::buffer::kind::AGENT.into(),
        )));
    }
    if let Some(dir) = pending {
        resolve_external(cx, id, dir);
    }
    if let Some(session) = session(cx.editor(), id) {
        emit(cx, DETECTED, &session, None);
    }
    list_buffer::changed(cx);
    ned_core::buffer::state::state_changed(cx);
    id
}

/// A registry or hook can precede the first project visit. Wait for project settings
/// before reserving the name and notifying readers.
fn resolve_external(cx: &mut Cx<'_>, id: SessionId, dir: PathBuf) {
    cx.spawn(TaskScope::Detached, "agents.project", move |core| {
        Box::pin(async move {
            let project = root::named_project(&core, &dir, false).await;
            let _ = core.update(|cx| {
                let ed = cx.editor();
                let Some(agent) = session(ed, id) else { return };
                let Some(old) = agent.external_name else { return };
                let (dir, name) =
                    project.map_or_else(|| (dir.clone(), root::dir_name(&dir)), |p| (p.dir, p.name));
                ed.buffers.release_external(&old);
                let name = ed.buffers.reserve_external(&format!("{name}/{}", agent.kind));
                if let Some(entry) = entry_mut(ed, id) {
                    entry.session.project = Some(dir);
                    entry.session.external_name = Some(name);
                }
                list_buffer::changed(cx);
                ned_core::buffer::state::state_changed(cx);
            });
        })
    });
}

pub(crate) fn set_started_at(ed: &mut Editor, id: SessionId, start: std::time::SystemTime) {
    if let Some(entry) = entry_mut(ed, id) {
        entry.session.started_at = start;
    }
}

pub(crate) fn restore_review_base(ed: &mut Editor, id: SessionId, base: Option<CheckpointRef>) {
    if let Some(entry) = entry_mut(ed, id) {
        entry.lookup_review_base = base.is_none();
        entry.review_base = base;
    }
}

pub(crate) fn acp_opened(cx: &mut Cx<'_>, id: SessionId, native_id: &str, reopened: bool) {
    if let Some(entry) = entry_mut(cx.editor(), id)
        && entry.review_base.is_none()
    {
        entry.lookup_review_base = reopened;
    }
    set_native(cx, id, native_id);
}

/// A hook or registry identifies the underlying process, even before ACP finishes opening.
pub fn link_native(cx: &mut Cx<'_>, id: SessionId, native_id: &str) {
    if let Some(entry) = entry_mut(cx.editor(), id)
        && matches!(entry.session.surface, Surface::Acp(_))
    {
        if entry.transcript_id.as_deref() != Some(native_id) {
            entry.transcript_id = Some(Arc::from(native_id));
            hooks::forget_reply(cx.editor(), id);
        }
        return;
    }
    set_native(cx, id, native_id);
}

/// Changing the native session invalidates the previous session's last reply.
fn set_native(cx: &mut Cx<'_>, id: SessionId, native_id: &str) {
    let now = cx.services().clock.now();
    let Some(entry) = entry_mut(cx.editor(), id) else {
        return;
    };
    if entry.session.native_id.as_deref() == Some(native_id) {
        return;
    }
    let s = &mut entry.session;
    let replaced = s.native_id.replace(Arc::from(native_id)).is_some();
    if !matches!(s.surface, Surface::Acp(_)) {
        s.resume = resume::spec(&s.kind, native_id, entry.cwd.as_deref().or(s.project.as_deref()));
    }
    // An idle prompt in a different conversation cannot finish the previous turn.
    // Keep turn and request numbers monotonic for clients of this terminal.
    let previous = s.state;
    let switched = replaced
        && matches!(s.surface, Surface::Terminal(_))
        && entry.views.get(StateSource::Process).is_none();
    if switched {
        // Invalidate outstanding reviews even if the new conversation has no prompt yet.
        entry.prompt += 1;
        if let Some(cancel) = entry.awaiting_checkpoint.take() {
            cancel.cancel();
        }
        entry.checkpoint_key.take();
        entry.checkpoint_roots.clear();
        s.checkpoints.clear();
        entry.views = Views::default();
        entry.awaiting_screen = false;
        s.state = AgentState::Unknown;
        s.source = None;
        s.wait_for = None;
        s.request_id = None;
        s.reason = None;
        s.since = now;
        s.seen = true;
    }
    let session = s.clone();
    if switched && let Surface::Terminal(b) = session.surface {
        if let Some(timer) = entry.seen_timer.take() {
            cx.editor().timers.cancel(timer);
        }
        resume::restore_review(cx, id, native_id);
        clear_cancel_activity(cx.editor(), id);
        context::forget(cx.editor(), id);
        list::forget(cx.editor(), id);
        detect::session_changed(cx, b);
    }
    if replaced {
        hooks::forget_reply(cx.editor(), id);
    }
    if matches!(session.surface, Surface::Terminal(_)) {
        ned_core::session::record::changed(cx);
    }
    emit(cx, SESSION_CHANGED, &session, None);
    if switched && previous != session.state {
        announce(cx, &session, previous);
    } else {
        list_buffer::changed(cx);
    }
}

pub(crate) fn cwd(ed: &Editor, id: SessionId) -> Option<&Path> {
    hub(ed)?
        .sessions
        .get(id)?
        .cwd
        .as_deref()
        .filter(|dir| ned_platform::fs::ssh::is_absolute(dir))
}

/// An agent reports absolute paths as its host sees them.
pub(crate) fn reported_cwd<'a>(ed: &Editor, id: Option<SessionId>, dir: &'a Path) -> Option<Cow<'a, Path>> {
    use ned_platform::remote::names;

    if let Some(base) = id.and_then(|id| cwd(ed, id))
        && let Some(prefix) = ned_term::remote::host_prefix(base)
    {
        let path = names::remote_name(&prefix, dir);
        return (ned_platform::fs::ssh::is_remote(&path) && names::stays_on_host(&path, base))
            .then_some(Cow::Owned(path));
    }
    dir.is_absolute().then_some(Cow::Borrowed(dir))
}

/// File mentions and resume commands must use the same working directory.
pub fn set_cwd(cx: &mut Cx<'_>, id: SessionId, cwd: &Path) {
    let ed = cx.editor();
    let through = surface_of(ed, id)
        .and_then(Surface::buffer)
        .and_then(|b| manager::terminal(ed, b))
        .map_or(0, |term| term.content_seq());
    update_cwd(cx, id, cwd, through);
}

/// A local directory can finish validation after a newer report.
pub(crate) fn terminal_cwd(cx: &mut Cx<'_>, id: SessionId, cwd: &Path, content_seq: u64) {
    if hub(cx.editor())
        .and_then(|h| h.sessions.get(id))
        .is_some_and(|entry| content_seq > entry.cwd_through)
    {
        update_cwd(cx, id, cwd, content_seq);
    }
}

fn update_cwd(cx: &mut Cx<'_>, id: SessionId, cwd: &Path, through: u64) {
    let Some(entry) = entry_mut(cx.editor(), id) else {
        return;
    };
    entry.cwd_through = through;
    if entry.cwd.as_deref() == Some(cwd) {
        return;
    }
    entry.cwd = Some(cwd.to_path_buf());
    let s = &mut entry.session;
    if let Some(native) = s.cli_session_id() {
        s.resume = resume::spec(&s.kind, native, Some(cwd));
        list_buffer::changed(cx);
    }
}

pub fn report(cx: &mut Cx<'_>, report: StateReport) -> Result<(), CmdError> {
    report_request(cx, report, WaitFor::Input, None)
}

pub(crate) fn report_request(
    cx: &mut Cx<'_>,
    report: StateReport,
    wait_for: WaitFor,
    request_id: Option<Arc<str>>,
) -> Result<(), CmdError> {
    let view = View {
        request_id,
        state: report.state,
        wait_for: (report.state == AgentState::Blocked).then_some(wait_for),
        reason: report.reason,
        at: cx.services().clock.now(),
        visible_blocker: false,
    };
    report_view(cx, report.session, report.source, view)
}

pub(crate) fn report_view(
    cx: &mut Cx<'_>,
    id: SessionId,
    source: StateSource,
    view: View,
) -> Result<(), CmdError> {
    let entry = entry_mut(cx.editor(), id).ok_or_else(gone)?;
    if entry.views.get(StateSource::Process).is_some() {
        return Err(gone());
    }
    let disputes = entry.views.disputes_blocker(source, view.state);
    entry.views.set(source, view);
    if source == StateSource::Screen {
        entry.awaiting_screen = false;
    } else if let Some(b) = entry.session.surface.buffer() {
        // Wait for a fresh screen read so a stale hook cannot briefly clear a visible dialog.
        if detect::recheck(cx, b) && disputes {
            if let Some(entry) = entry_mut(cx.editor(), id) {
                entry.awaiting_screen = true;
            }
            return Ok(());
        }
    }
    settle(cx, id);
    Ok(())
}

/// A fresh read lets the arbiter decide a pending report even if the dialog is still visible.
pub(crate) fn screen_read(cx: &mut Cx<'_>, id: SessionId, blocker_in_sight: bool) {
    let Some(entry) = entry_mut(cx.editor(), id) else {
        return;
    };
    let gone = !blocker_in_sight && entry.views.blocker_gone();
    let waited = std::mem::take(&mut entry.awaiting_screen);
    if gone || waited {
        settle(cx, id);
    }
}

/// In terminals the foreground process determines when the session ends.
/// An ACP session ends with its connection.
pub fn end(cx: &mut Cx<'_>, id: SessionId) {
    match surface_of(cx.editor(), id) {
        Some(Surface::Terminal(b)) => {
            detect::recheck(cx, b);
        }
        Some(Surface::External) => ended(cx, id, None),
        Some(Surface::Acp(_)) | None => {}
    }
}

pub(crate) fn clear_view(cx: &mut Cx<'_>, id: SessionId, source: StateSource) {
    if let Some(entry) = entry_mut(cx.editor(), id) {
        entry.views.clear(source);
    }
}

/// With no sources left, keep the current state.
pub(crate) fn withdraw(cx: &mut Cx<'_>, id: SessionId, source: StateSource) {
    clear_view(cx, id, source);
    settle(cx, id);
}

pub(crate) fn checkpoint_root(ed: &Editor, id: SessionId, at: &CheckpointRef) -> Option<PathBuf> {
    hub(ed)?
        .sessions
        .get(id)?
        .checkpoint_roots
        .get(&at.worktree)
        .cloned()
}

/// Pop the project first. It may be inside one of the remembered worktrees.
pub(crate) fn checkpoint_roots(ed: &Editor, id: SessionId, picking: bool) -> Option<Vec<PathBuf>> {
    let entry = hub(ed)?.sessions.get(id)?;
    let project = entry.session.project.as_ref();
    // A prompt can run in a linked checkout while the terminal keeps its original project.
    if !picking && entry.lookup_review_base {
        let root = match &entry.review_base {
            Some(at) => entry.checkpoint_roots.get(&at.worktree),
            None => entry.cwd.as_ref().or(project),
        };
        return Some(root.into_iter().cloned().collect());
    }
    let others = entry
        .checkpoint_roots
        .values()
        .filter(|root| Some(*root) != project);
    Some(others.chain(project).cloned().collect())
}

/// A capture or history lookup can finish after its terminal switched conversations.
fn checkpoint_entry<'a>(ed: &'a mut Editor, id: SessionId, at: &CheckpointRef) -> Option<&'a mut Entry> {
    let entry = entry_mut(ed, id)?;
    if matches!(entry.session.surface, Surface::Terminal(_))
        && let Some(native) = &entry.session.native_id
        && native != &at.session
        && entry.checkpoint_key.get() != Some(&at.session)
    {
        return None;
    }
    Some(entry)
}

pub(crate) fn remember_worktree(ed: &mut Editor, id: SessionId, at: &CheckpointRef, root: &Path) {
    if let Some(entry) = checkpoint_entry(ed, id, at) {
        entry
            .checkpoint_roots
            .insert(at.worktree.clone(), root.to_owned());
    }
}

/// Queued prompts can run back to back without a change of session state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReviewTurn {
    turn: u64,
    prompt: u64,
}

pub(crate) fn review_turn(ed: &Editor, id: SessionId) -> Option<ReviewTurn> {
    let entry = hub(ed)?.sessions.get(id)?;
    Some(ReviewTurn {
        turn: entry.session.turn,
        prompt: entry.prompt,
    })
}

/// Cancel an unfinished capture before the next turn starts one.
pub(crate) fn begin_prompt(ed: &mut Editor, id: SessionId, cancel: CancelToken) {
    if let Some(entry) = entry_mut(ed, id) {
        entry.prompt += 1;
        if let Some(earlier) = entry.awaiting_checkpoint.replace(cancel) {
            earlier.cancel();
        }
    }
}

/// A reopened conversation can have older checkpoints even after another prompt.
pub(crate) fn needs_review_base(ed: &Editor, id: SessionId) -> bool {
    hub(ed)
        .and_then(|h| h.sessions.get(id))
        .is_some_and(|entry| entry.lookup_review_base)
}

/// Includes provisional bases that pruning must protect while history is unresolved.
pub(crate) fn review_bases(ed: &Editor) -> impl Iterator<Item = CheckpointRef> {
    hub(ed)
        .into_iter()
        .flat_map(|h| h.sessions.values())
        .filter_map(|entry| entry.review_base.clone())
}

/// The default for `agents.review` survives later turns, including a failed capture.
pub(crate) fn review_base(ed: &Editor, id: SessionId) -> Result<CheckpointRef, CmdError> {
    let entry = hub(ed).and_then(|h| h.sessions.get(id)).ok_or_else(gone)?;
    entry.review_base.clone().ok_or_else(|| {
        let name = entry.session.name(ed);
        if entry.awaiting_checkpoint.is_some() {
            CmdError::user(format!("{name} has no checkpoint for this turn"))
        } else {
            CmdError::user(format!("{name} has no checkpoint yet"))
        }
    })
}

pub(crate) fn set_review_base(cx: &mut Cx<'_>, id: SessionId, at: &CheckpointRef) {
    if let Some(entry) = checkpoint_entry(cx.editor(), id, at) {
        entry.lookup_review_base = false;
        entry.review_base = Some(at.clone());
        acp::sessions::remember_review_base(cx, id, at);
    }
}

/// Returning to an earlier tree moves its checkpoint to the end.
pub fn record_checkpoint(cx: &mut Cx<'_>, id: SessionId, checkpoint: CheckpointRef) {
    if let Some(entry) = checkpoint_entry(cx.editor(), id, &checkpoint) {
        entry.awaiting_checkpoint = None;
        let checkpoints = &mut entry.session.checkpoints;
        if checkpoints.last() == Some(&checkpoint) {
            return;
        }
        checkpoints.retain(|c| *c != checkpoint);
        checkpoints.push(checkpoint.clone());
        if entry.review_base.is_none() {
            if entry.lookup_review_base {
                entry.review_base = Some(checkpoint);
            } else {
                set_review_base(cx, id, &checkpoint);
            }
        }
        list_buffer::changed(cx);
    }
}

pub(crate) fn set_pid(cx: &mut Cx<'_>, id: SessionId, pid: u32) {
    let roles = identity::roles(cx.editor());
    let Some(entry) = entry_mut(cx.editor(), id) else {
        return;
    };
    let previous = entry.pid.replace(pid);
    if let Some(roles) = roles {
        if let Some(old) = previous.filter(|old| *old != pid) {
            roles.forget(old);
        }
        roles.register_agent(pid, id);
    }
}

/// Release the PID even when keeping the terminal so PID reuse cannot confer the agent's role.
pub(crate) fn process_exited(cx: &mut Cx<'_>, id: SessionId, b: BufferId, exit: ExitInfo) {
    let Some(entry) = entry_mut(cx.editor(), id) else {
        return;
    };
    if entry.killed {
        ended(cx, id, Some(exit));
        return;
    }
    let (state, reason) = if exit.success() && entry.session.state == AgentState::Error {
        (AgentState::Error, entry.session.reason.clone())
    } else {
        let state = if exit.success() {
            AgentState::Done
        } else {
            AgentState::Error
        };
        (state, Some(Arc::from(ned_term::lifecycle::how_it_ended(&exit))))
    };
    record_end(cx, id, state, reason);
    if manager::closing(cx.editor(), b) {
        ended(cx, id, Some(exit));
    } else if let Some(s) = session(cx.editor(), id) {
        emit_exit(cx, &s, Some(exit));
        let name = s.name(cx.editor());
        first_prompt::ended(cx, id, &name);
    }
}

pub(crate) fn ended(cx: &mut Cx<'_>, id: SessionId, exit: Option<ExitInfo>) {
    let ed = cx.editor();
    let Some(hub) = ed.ext.get_mut::<Hub>() else {
        return;
    };
    let Some(mut entry) = hub.sessions.remove(id) else {
        return;
    };
    if let Some(link) = entry.acp.take() {
        acp::session::shut_down(cx, id, *link);
    }
    let ed = cx.editor();
    let Some(hub) = ed.ext.get_mut::<Hub>() else {
        return;
    };
    if let Some(b) = entry.session.surface.buffer()
        && hub.by_buffer.get(&b) == Some(&id)
    {
        hub.by_buffer.remove(&b);
        if let Some(buffer) = ed.buffers.get_mut(b) {
            buffer.ext.remove::<ned_core::buffer::lifecycle::SessionJob>();
            // Killing a restored conversation leaves the thread for retry,
            // but ends its membership in Live just like a fresh conversation.
            if entry.killed {
                buffer.ext.remove::<ned_core::session::restore::RestoredProcess>();
            }
        }
        if let Some(buffer) = ed.buffers.get_mut(b)
            && let Some(before) = buffer.ext.remove::<BeforeAgent>()
            && buffer.props.kind.as_ref() == ned_core::buffer::kind::AGENT
        {
            buffer.props.kind = before.0;
        }
    }
    if let Some(name) = &entry.session.external_name {
        ed.buffers.release_external(name);
    }
    let name = entry.session.name(ed);
    if let Some(work) = entry.cancelling {
        work.finish(cx, &format!("{} exited", name));
    }
    let ed = cx.editor();
    if let Some(timer) = entry.seen_timer {
        ed.timers.cancel(timer);
    }
    if let (Some(pid), Some(roles)) = (entry.pid, identity::roles(ed)) {
        roles.forget(pid);
    }
    hub_mut(ed).changes.notify_waiters();
    list::forget(ed, id);
    if exit.is_some() || entry.views.get(StateSource::Process).is_none() {
        emit_exit(cx, &entry.session, exit);
    }
    notify::ended(cx, &entry.session, exit.filter(|_| !entry.killed));
    // Last, so the echo area keeps what never reached the agent.
    first_prompt::ended(cx, id, &name);
    list_buffer::changed(cx);
}

fn settle(cx: &mut Cx<'_>, id: SessionId) {
    apply_verdict(cx, id);
    first_prompt::settled(cx, id);
}

fn apply_verdict(cx: &mut Cx<'_>, id: SessionId) {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let Some(surface) = surface_of(ed, id) else {
        return;
    };
    let looking = surface.buffer().is_some_and(|b| looking_at(ed, b));
    let Some(entry) = entry_mut(ed, id) else {
        return;
    };
    let Some(verdict) = arbiter::decide(&entry.views) else {
        return;
    };
    let previous = entry.session.state;
    let request = entry.session.request;
    if !arbiter::update(&mut entry.session, verdict, now, looking) {
        return;
    }
    if entry.session.state == AgentState::Error {
        entry.cancelling = None;
    }
    let session = entry.session.clone();
    let transition = previous != session.state || request != session.request;
    if transition && let Some(timer) = entry.seen_timer.take() {
        cx.editor().timers.cancel(timer);
    }
    let cancelled = matches!(session.state, AgentState::Done | AgentState::Idle)
        .then(|| entry_mut(cx.editor(), id).and_then(|entry| entry.cancelling.take()))
        .flatten();
    announce(cx, &session, previous);
    if let Some(work) = cancelled {
        let name = session.name(cx.editor());
        let outcome = session.stop_reason().unwrap_or("turn ended");
        work.finish(cx, &format!("{name}: {outcome}"));
    }
}

fn announce(cx: &mut Cx<'_>, session: &AgentSession, previous: AgentState) {
    hub_mut(cx.editor()).changes.notify_waiters();
    emit(cx, STATE_CHANGED, session, Some(previous));
    crate::context::queued(cx, session);
    list_buffer::changed(cx);
    if previous == session.state {
        if session.state == AgentState::Blocked {
            notify::reason_changed(cx, session);
        }
        ned_core::buffer::state::state_changed(cx);
        return;
    }
    if !session
        .surface
        .buffer()
        .is_some_and(|b| manager::closing(cx.editor(), b))
    {
        notify::state_changed(cx, session, previous);
    }
}

fn emit(cx: &mut Cx<'_>, name: &str, session: &AgentSession, previous: Option<AgentState>) {
    let mut fields = session_fields(session, cx.services().clock.now(), cx.editor());
    if let Some(previous) = previous {
        fields.insert(Arc::from("previous"), Value::Str(Arc::from(previous.name())));
    }
    cx.emit(
        EventKind::Feature(Arc::from(name)),
        None,
        vec![Value::Map(Rc::new(fields))],
    );
}

fn emit_exit(cx: &mut Cx<'_>, session: &AgentSession, exit: Option<ExitInfo>) {
    let mut fields = session_fields(session, cx.services().clock.now(), cx.editor());
    if let Some(ExitInfo {
        status: ExitStatus::Code(code),
        ..
    }) = exit
    {
        fields.insert(Arc::from("exit"), Value::Int(i64::from(code)));
    }
    cx.emit(
        EventKind::Feature(Arc::from(EXITED)),
        None,
        vec![Value::Map(Rc::new(fields))],
    );
}

pub(crate) fn wire(id: SessionId) -> i64 {
    i64::try_from(id.to_wire()).unwrap_or_default()
}

/// Leave the buffer unset so global subscribers receive events even for terminal agents.
fn session_fields(session: &AgentSession, now: std::time::Instant, ed: &Editor) -> BTreeMap<Arc<str>, Value> {
    let mut fields = BTreeMap::new();
    let mut put = |key: &str, value: Value| {
        fields.insert(Arc::from(key), value);
    };
    put("session", Value::Int(wire(session.id)));
    put("kind", Value::Str(Arc::clone(&session.kind)));
    put("name", Value::Str(Arc::from(session.name(ed))));
    put("state", Value::Str(Arc::from(session.state.name())));
    put(
        "turn",
        Value::Int(i64::try_from(session.turn).unwrap_or(i64::MAX)),
    );
    put(
        "request",
        Value::Int(i64::try_from(session.request).unwrap_or(i64::MAX)),
    );
    put("seen", Value::Bool(session.seen));
    put(
        "since_ms",
        Value::Int(
            i64::try_from(now.saturating_duration_since(session.since).as_millis()).unwrap_or(i64::MAX),
        ),
    );
    if let Some(wait) = session.wait_for {
        put("wait_for", Value::Str(Arc::from(wait.name())));
    }
    if let Some(reason) = &session.reason {
        put("reason", Value::Str(Arc::clone(reason)));
    }
    if let Some(source) = session.source {
        put("source", Value::Str(Arc::from(source.name())));
    }
    if let Some(native) = &session.native_id {
        put("native_id", Value::Str(Arc::clone(native)));
    }
    if let Some(b) = session.surface.buffer() {
        put("buffer", Value::Handle(Handle::Buffer(b)));
    }
    fields
}

pub(crate) fn selected_buffer(ed: &Editor) -> Option<BufferId> {
    let frame = ed.focused_frame()?;
    if !ed.frames.get(frame)?.focused {
        return None;
    }
    let view = ned_core::view::ops::selected(ed, frame)?;
    ed.views.get(view).map(|v| v.buffer)
}

/// A prompt can preview a buffer in the selected window without visiting it.
fn looked_at(ed: &Editor) -> Option<BufferId> {
    let frame = ed.focused_frame()?;
    if ed.focused_view(frame) != ned_core::view::ops::selected(ed, frame) {
        return None;
    }
    selected_buffer(ed)
}

pub(crate) fn looking_at(ed: &Editor, b: BufferId) -> bool {
    looked_at(ed) == Some(b)
}

/// A visit acknowledges completion immediately. Looking away resets the timer for waits and errors.
fn notice(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let focused = looked_at(ed);
    crate::send_target::focused(ed, focused);
    let in_view = focused.and_then(|b| session_in(ed, b));
    drop_seen_timers(ed, in_view);
    let Some(id) = in_view else {
        return;
    };
    if state_of(ed, id) == Some(AgentState::Done) {
        mark_seen(cx, id);
        return;
    }
    notify::acknowledge(ed, id);
    let Some(entry) = touch_entry(ed, id) else {
        return;
    };
    if entry.seen_timer.is_some() || entry.session.seen || !entry.session.state.wants_attention() {
        return;
    }
    let due = cx.services().clock.now() + SEEN_AFTER;
    let fire = Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
        seen_due(cx, id);
        Ok(Value::Nil)
    }));
    let timer = cx.editor().timers.add(due, None, fire);
    if let Some(entry) = entry_mut(cx.editor(), id) {
        entry.seen_timer = Some(timer);
    }
}

fn drop_seen_timers(ed: &mut Editor, keep: Option<SessionId>) {
    let Some(hub) = ed.ext.get_mut::<Hub>() else {
        return;
    };
    let timers: Vec<TimerId> = hub
        .sessions
        .iter_mut()
        .filter(|(id, _)| Some(*id) != keep)
        .filter_map(|(_, entry)| entry.seen_timer.take())
        .collect();
    for timer in timers {
        ed.timers.cancel(timer);
    }
}

fn seen_due(cx: &mut Cx<'_>, id: SessionId) {
    let ed = cx.editor();
    let looking = surface_of(ed, id)
        .and_then(Surface::buffer)
        .is_some_and(|b| looking_at(ed, b));
    if let Some(entry) = entry_mut(ed, id) {
        entry.seen_timer = None;
    }
    if looking {
        mark_seen(cx, id);
    }
}

/// Acknowledge the current request or result without changing its verdict or transition time.
pub(crate) fn mark_seen(cx: &mut Cx<'_>, id: SessionId) {
    notify::acknowledge(cx.editor(), id);
    let Some(entry) = touch_entry(cx.editor(), id) else {
        return;
    };
    if entry.session.seen {
        return;
    }
    entry.session.seen = true;
    list_buffer::changed(cx);
    ned_core::buffer::state::state_changed(cx);
}

/// The session at point overrides `agents.select`. Prefer this tab over other project matches.
pub(crate) fn current(ed: &mut Editor, view: ViewId, buffer: BufferId) -> Option<SessionId> {
    resolve(ed, view, buffer).ok().flatten()
}

/// A saved row must never fall through to another session, even for a banner answer.
pub(crate) fn row_session(
    ed: &Editor,
    view: ViewId,
    buffer: BufferId,
) -> Result<Option<SessionId>, CmdError> {
    if list_buffer::saved_at(ed, view, buffer).is_some() || crate::live_actions::saved_at(ed, view) {
        return Err(not_connected());
    }
    Ok(list_buffer::target_at(ed, view, buffer).map(|row| row.session))
}

/// Project commands can use a disconnected conversation's own directory.
/// A saved list row has no such fallback in the list buffer.
pub(crate) fn project_target(
    ed: &mut Editor,
    view: ViewId,
    buffer: BufferId,
) -> Result<Option<SessionId>, CmdError> {
    ed.flush(buffer);
    let row = row_session(ed, view, buffer)?;
    if ed
        .buffers
        .get(buffer)
        .is_some_and(ned_core::session::restore::is_placeholder)
    {
        crate::live_rows::reject_saved(ed, buffer)?;
    }
    Ok(row
        .or_else(|| session_in(ed, buffer))
        .or_else(|| login_in(ed, buffer)))
}

/// An agent row or conversation takes precedence over every automatic choice of agent.
pub(crate) fn target_at(
    ed: &mut Editor,
    view: ViewId,
    buffer: BufferId,
) -> Result<Option<SessionId>, CmdError> {
    let id = project_target(ed, view, buffer)?;
    // A disconnected conversation is still an explicit target.
    if id.is_none() && acp::buffer::thread(ed, buffer).is_some() {
        return Err(acp::session::disconnected());
    }
    Ok(id)
}

fn resolve(ed: &mut Editor, view: ViewId, buffer: BufferId) -> Result<Option<SessionId>, CmdError> {
    Ok(target_at(ed, view, buffer)?.or_else(|| automatic(ed, view, buffer)))
}

pub(crate) fn automatic(ed: &Editor, view: ViewId, buffer: BufferId) -> Option<SessionId> {
    if acp::buffer::thread(ed, buffer).is_some() {
        return None;
    }
    if let Some(id) = crate::context::selected(ed) {
        return Some(id);
    }
    let hub = hub(ed)?;
    let shown: Vec<BufferId> = ed
        .focused_frame()
        .and_then(|f| ed.frames.get(f))
        .and_then(|f| f.tab())
        .map(|tab| {
            tab.root
                .views()
                .into_iter()
                .filter_map(|v| ed.views.get(v).map(|v| v.buffer))
                .collect()
        })
        .unwrap_or_default();
    let recent = |keep: &dyn Fn(&Entry) -> bool| {
        hub.sessions
            .iter()
            .filter(|(_, e)| keep(e))
            .max_by_key(|(_, e)| e.used)
            .map(|(id, _)| id)
    };
    let project = ned_core::view::directory_of(ed, view, buffer).and_then(|dir| project_of(ed, dir));
    recent(&|e| e.session.surface.buffer().is_some_and(|b| shown.contains(&b)))
        .or_else(|| recent(&|e| project.is_some() && e.session.project == project))
        .or_else(|| (hub.sessions.len() == 1).then(|| recent(&|_| true)).flatten())
}

pub(crate) async fn target(core: &AsyncCx, inv: &Invocation) -> Result<SessionId, CmdError> {
    if let Some(id) = core.update(|cx| resolve(cx.editor(), inv.view, inv.buffer))?? {
        return Ok(id);
    }
    crate::send_target::pick_session(core, inv, "Agent: ").await
}

pub(crate) fn placement_named(name: &str) -> Option<Placement> {
    Some(match name {
        "window" => Placement::Window,
        "popup" => Placement::Popup,
        "tab" => Placement::Tab,
        "hidden" => Placement::Hidden,
        _ => return None,
    })
}

fn placement(ed: &Editor, buffer: BufferId, view: ned_base::ViewId) -> Placement {
    placement_named(&ned_core::option::opt(ed, PLACEMENT, buffer, view)).unwrap_or(Placement::Window)
}

/// `spec_for` fills in missing settings from the selected window.
#[derive(Clone, Debug)]
pub(crate) struct Request {
    pub(crate) kind: Option<Arc<str>>,
    pub(crate) argv: Vec<OsString>,
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) project: Option<PathBuf>,
    pub(crate) placement: Option<Placement>,
}

pub(crate) fn spec_for(ed: &Editor, request: Request) -> Result<AgentSpec, CmdError> {
    let shown = ed
        .focused_frame()
        .and_then(|f| ed.focused_view(f))
        .and_then(|v| ed.views.get(v).map(|view| (view.buffer, v)));
    let kind = request
        .kind
        .or_else(|| shown.map(|(b, v)| ned_core::option::opt(ed, DEFAULT_KIND, b, v)))
        .unwrap_or_else(|| Arc::from("claude"));
    let cwd = request
        .cwd
        .or_else(|| shown.map(|(_, v)| ned_core::view::buffer_dir(ed, v)))
        .unwrap_or_default();
    if !cwd.is_absolute() {
        return Err(CmdError::user("An agent's directory must be absolute"));
    }
    let placement = request
        .placement
        .unwrap_or_else(|| shown.map_or(Placement::Window, |(b, v)| placement(ed, b, v)));
    Ok(AgentSpec {
        kind,
        argv: request.argv,
        cwd,
        project: request.project,
        placement,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum At {
    Here,
    Project,
}

/// Use the source edit's directory and settings even when Live or its picker owns the invocation.
pub(crate) async fn command_spec(
    core: &AsyncCx,
    inv: &Invocation,
    buffer: BufferId,
    view: ViewId,
    at: At,
) -> Result<(AgentSpec, Option<acp::launch::Choice>), CmdError> {
    let (dir, place) = core.read(|r| {
        let ed = r.editor();
        (
            ned_core::view::directory_of(ed, view, buffer).map(Path::to_path_buf),
            Place::now(ed),
        )
    })?;
    let dir = dir
        .filter(|dir| ned_platform::fs::ssh::is_absolute(dir))
        .ok_or_else(|| CmdError::user("This buffer has no folder to start an agent in"))?;
    let (dir, project) = match at {
        At::Here => (dir, None),
        At::Project => match find_root(core, &dir).await? {
            Some(root) => (root.dir.clone(), Some(root.dir)),
            None => return Err(CmdError::user("Not in a project")),
        },
    };
    let question = AgentQuestion::read(core, inv, buffer, view, &dir).await?;
    question.ask(core, inv, dir, project, place).await
}

/// Check for installed agents ahead of other questions to avoid a pause at the picker.
pub(crate) struct AgentQuestion {
    buffer: BufferId,
    view: ViewId,
    default: AgentChoice,
    program: Arc<str>,
    offered: Option<Vec<AgentChoice>>,
    use_acp: Vec<Arc<str>>,
}

impl AgentQuestion {
    pub(crate) async fn read(
        core: &AsyncCx,
        inv: &Invocation,
        buffer: BufferId,
        view: ViewId,
        dir: &Path,
    ) -> Result<Self, CmdError> {
        let (default, program, choose, use_acp) = core.read(|r| {
            let ed = r.editor();
            let kind = ned_core::option::opt(ed, DEFAULT_KIND, buffer, view);
            let program = ned_core::option::opt(ed, PROGRAM, buffer, view);
            let choose = ned_core::option::opt(ed, CHOOSE, buffer, view);
            let use_acp = ned_core::option::opt(ed, acp::launch::USE_ACP, buffer, view);
            (kind, program, choose, use_acp)
        })?;
        let terminal = !program.trim().is_empty() || !acp::launch::listed(&use_acp, &default, dir);
        let default = AgentChoice::new(default, terminal);
        let offered = if choose || inv.prefix != Prefix::None {
            let program = if inv.prefix == Prefix::None { &*program } else { "" };
            Some(crate::composer::offered_agents(core, inv, dir, &default.kind, &use_acp, program).await?)
        } else {
            None
        };
        Ok(Self {
            buffer,
            view,
            default,
            program,
            offered,
            use_acp,
        })
    }

    /// The target directory may not exist yet.
    pub(crate) async fn ask(
        self,
        core: &AsyncCx,
        inv: &Invocation,
        dir: PathBuf,
        project: Option<PathBuf>,
        mut place: Place,
    ) -> Result<(AgentSpec, Option<acp::launch::Choice>), CmdError> {
        let default = Arc::clone(&self.default.kind);
        let may_install = self.offered.is_some();
        let choice = match self.offered {
            Some(offered) => {
                let label = core.read(|r| prompt::directory_label(r.editor(), &dir))?;
                let question = crate::composer::choose_agent(core, inv, &label, offered);
                place.questions.ask(core, question).await?
            }
            None => self.default,
        };
        let kind = choice.kind;
        if choice.terminal {
            core.read(|r| known_kind(r.editor(), &kind))??;
        }
        // A terminal choice supplies its program explicitly, just like agents.program.
        let mut argv = if choice.terminal && kind == default && inv.prefix == Prefix::None {
            ned_core::shell::words("agents.program", &self.program)?
        } else {
            Vec::new()
        };
        if argv.is_empty() && choice.terminal {
            argv = default_argv(&kind);
        }
        inv.cancel.check()?;
        let mut spec = AgentSpec {
            kind,
            argv,
            cwd: dir,
            project,
            placement: core.read(|r| placement(r.editor(), self.buffer, self.view))?,
        };
        let adapter = core.read(|r| acp::launch::route(r.editor(), &spec, &self.use_acp))??;
        let adapter = match adapter {
            Some(adapter) => {
                acp::launch::for_start(
                    core,
                    &spec.kind,
                    &spec.cwd,
                    adapter,
                    &inv.cancel,
                    may_install,
                    place,
                )
                .await?
            }
            None => None,
        };
        if adapter.is_none() && !core.read(|r| place.undisturbed(r.editor()))? {
            spec.placement = Placement::Hidden;
        }
        Ok((spec, adapter))
    }
}

async fn new_agent(core: AsyncCx, inv: Invocation, at: At) -> CmdResult {
    // Live output can move an intact region or replace its contents while the picker is open.
    let selected_output = |ed: &Editor| {
        let sels = &ed.views.get(inv.view)?.sels;
        if sels.region.is_active() && list_buffer::list_id(ed) == Some(inv.buffer) {
            return match context::gather(ed, inv.view, inv.buffer, None, false).ok()? {
                context::Context::Unsaved { text, .. } | context::Context::Text { text, .. } => Some(text),
                _ => None,
            };
        }
        let range = ned_core::select::ops::active_region(sels, sels.primary())?;
        if manager::terminal(ed, inv.buffer).is_some() {
            return context::terminal_region(ed, inv.buffer, range).ok();
        }
        acp::buffer::thread(ed, inv.buffer)?;
        if sels.rect {
            return context::rectangle_text(ed, inv.view, inv.buffer, range).ok();
        }
        if range.len() > context::MAX_BLOCK {
            return None;
        }
        prompt::region_text(ed, inv.view)
    };
    if core.read(|r| ned_core::option::opt(r.editor(), NEW_SENDS_REGION, inv.buffer, inv.view))? {
        ned_term::copy::prepare_selection(&core, inv.buffer, inv.view, &inv.cancel).await?;
    }
    let selection = |ed: &Editor| {
        let rectangle = ed
            .views
            .get(inv.view)
            .is_some_and(|v| v.sels.rect && v.sels.region.is_active());
        (rectangle, selected_output(ed))
    };
    let (origin, selected, target) = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(inv.buffer);
        (
            Place::source(ed, &inv),
            selection(ed),
            crate::send_target::PendingTarget::new(ed, inv.buffer),
        )
    })?;
    let (mut spec, adapter) = command_spec(&core, &inv, inv.buffer, inv.view, at).await?;
    let region = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(inv.buffer);
        if origin.is_none() || Place::source(ed, &inv) != origin {
            spec.placement = Placement::Hidden;
            return Ok(None);
        }
        if !ned_core::option::opt(ed, NEW_SENDS_REGION, inv.buffer, inv.view) || selection(ed) != selected {
            return Ok(None);
        }
        context::gather_region(ed, inv.view, inv.buffer, &spec.cwd, adapter.is_some())
    })??;
    let connection = if let Some(adapter) = adapter {
        let Some(connection) =
            acp::session::prepare(&core, Asker::of(&inv), adapter, &spec.kind, &spec.cwd).await?
        else {
            return Ok(());
        };
        Some(connection)
    } else if let Some(ctx) = &region {
        return core.update(|cx| context::start_with_context(cx, spec, inv.view, target, ctx))?;
    } else {
        None
    };
    let id = core.update(|cx| {
        if origin.is_none() || Place::source(cx.editor(), &inv) != origin {
            spec.placement = Placement::Hidden;
        }
        start_chosen(cx, &inv, spec, connection, inv.view, inv.buffer)
    })??;
    if let Some(ctx) = region {
        acp::images::attach(&core, id, ctx, &inv.cancel).await?;
    }
    Ok(())
}

/// Placement can replace the source window. Capture its selection before either surface opens.
pub(crate) fn start_chosen(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    mut spec: AgentSpec,
    connection: Option<acp::session::Prepared>,
    view: ViewId,
    source: BufferId,
) -> Result<SessionId, CmdError> {
    if connection
        .as_ref()
        .is_some_and(|ready| !ready.place.undisturbed(cx.editor()))
    {
        spec.placement = Placement::Hidden;
    }
    let back = if spec.placement == Placement::Hidden {
        None
    } else {
        crate::send_target::select_origin(cx, inv, view)?;
        Some(context::start_origin(cx.editor(), view, source)?)
    };
    let id = match connection {
        Some(connection) => acp::session::start(cx, spec, connection)?,
        None => start(cx, spec)?,
    };
    if let Some(origin) = back {
        crate::live_actions::close_picker(cx, view);
        crate::live::remember_start(cx.editor(), origin);
    }
    Ok(id)
}

/// Prefer cancellable work at point. An idle row still leaves the installer reachable.
async fn cancel_command(core: AsyncCx, inv: Invocation) -> CmdResult {
    let explicit = core.update(|cx| {
        let ed = cx.editor();
        if let Some(id) = crate::composer::pending_start(ed, inv.buffer) {
            return Some(id);
        }
        // A disconnected thread can be installing its adapter. If there is no
        // installation, target() below still rejects that thread or saved row.
        let id = target_at(ed, inv.view, inv.buffer).ok()??;
        let entry = hub(ed)?.sessions.get(id)?;
        let busy = match entry.session.surface {
            Surface::Acp(_) => acp::sessions::busy(ed, id),
            _ => active_turn(entry),
        };
        (busy && !entry.killed).then_some(id)
    })?;
    if let Some(id) = explicit {
        return core.update(|cx| cancel(cx, id))?;
    }
    if core.read(|r| acp::installer::cancel(r.editor()))? {
        return Ok(());
    }
    let id = target(&core, &inv).await?;
    core.update(|cx| cancel(cx, id))??;
    Ok(())
}

pub fn cancel(cx: &mut Cx<'_>, id: SessionId) -> Result<(), CmdError> {
    let ed = cx.editor();
    let (surface, label) = surface_of(ed, id).zip(name_of(ed, id)).ok_or_else(gone)?;
    let b = match surface {
        Surface::Terminal(b) => {
            if first_prompt::starting(ed, id) && first_prompt::take_back(cx, id) {
                return Ok(());
            }
            b
        }
        Surface::Acp(_) => return acp::session::cancel(cx, id),
        Surface::External => {
            return Err(CmdError::user(format!(
                "{label} runs outside ned: cancel it there"
            )));
        }
    };
    if matches!(
        state_of(cx.editor(), id),
        Some(AgentState::Idle | AgentState::Done | AgentState::Error)
    ) {
        cx.editor().message_literal(format!("{label}: no active turn"));
        return Ok(());
    }
    // Asked again while the first is pending, Escape goes again: the agent may have missed it.
    let escape = KeyInput::try_spec("ESC")
        .ok()
        .and_then(|keys| keys.into_iter().next())
        .ok_or_else(|| CmdError::user("Cannot encode Escape"))?;
    manager::send(cx, b, TermInput::Key(escape))?;
    cancelling(cx, id, &label);
    detect::recheck(cx, b);
    Ok(())
}

pub(crate) fn kill_question(name: &str) -> String {
    format!("Kill agent {name}? ")
}

async fn kill_command(core: AsyncCx, inv: Invocation) -> CmdResult {
    let id = target(&core, &inv).await?;
    let session = core.read(|r| session(r.editor(), id))?.ok_or_else(gone)?;
    let asker = Asker::of(&inv);
    let answer = if let Some(b) = session.surface.buffer() {
        prompt::ask_about_buffer(&core, asker, b, kill_question).await?
    } else {
        let label = core.read(|r| session.name(r.editor()))?;
        let spec = ArgSpec::YesNo {
            prompt: kill_question(&label).into(),
        };
        prompt::ask(&core, asker, &spec, None).await?
    };
    if answer != ArgValue::Bool(true) {
        return Ok(());
    }
    core.update(|cx| kill(cx, id))??;
    Ok(())
}

/// End a dedicated terminal's job through its kill policy. In a shell, target only the
/// agent's foreground group so the shell survives.
/// Ending an ACP session leaves its thread buffer open.
pub fn kill(cx: &mut Cx<'_>, id: SessionId) -> Result<(), CmdError> {
    let ed = cx.editor();
    let entry = hub(ed).and_then(|h| h.sessions.get(id)).ok_or_else(gone)?;
    let label = entry.session.name(ed);
    if matches!(entry.session.surface, Surface::Acp(_)) {
        acp::session::kill(cx, id);
        cx.editor().message_literal(format!("→ {label}: killed"));
        return Ok(());
    }
    let pid = entry.pid;
    let own = entry
        .own_terminal
        .then(|| entry.session.surface.buffer())
        .flatten();
    if !own.is_some_and(|b| manager::end(cx.editor(), b)) {
        let pid = pid.ok_or_else(|| CmdError::user(format!("ned knows no process of {label}")))?;
        let group = Group::led_by(pid)
            .and_then(|group| group.signal(GroupSignal::Terminate).map(|()| group))
            .map_err(|err| CmdError::user(format!("{label}: {err}")))?;
        escalate(cx, group);
    }
    if let Some(entry) = entry_mut(cx.editor(), id) {
        entry.killed = true;
    }
    cx.editor().message_literal(format!("→ {label}: killed"));
    Ok(())
}

fn escalate(cx: &mut Cx<'_>, group: Group) {
    let due = cx.services().clock.now() + KILL_GRACE;
    cx.spawn(TaskScope::Detached, "agents.kill", move |core| {
        Box::pin(async move {
            core.sleep_until(due).await;
            if group.exists()
                && let Err(err) = group.signal(GroupSignal::Kill)
            {
                tracing::debug!(target: "ned_agents", "the kill of group {}: {err}", group.id());
            }
        })
    });
}

fn on_focus(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    notice(cx);
    Ok(Value::Nil)
}

/// A Lua caller can show a different buffer without a command or a change of window focus.
fn on_buffer_shown(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::View(view))) = args.get(1) {
        let ed = cx.editor();
        if ed.focused_frame().and_then(|f| ed.focused_view(f)) == Some(*view) {
            notice(cx);
        }
    }
    Ok(Value::Nil)
}

/// Avoid a `command.post` subscription on every outermost command.
struct Notice;

impl PostInvocationHook for Notice {
    fn after(&self, cx: &mut Cx<'_>, _ended: &CommandEnd<'_>) {
        notice(cx);
    }
}

fn on_killed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::Buffer(b))) = args.first() {
        buffer_killed(cx, *b);
    }
    Ok(Value::Nil)
}

pub(crate) fn buffer_killed(cx: &mut Cx<'_>, b: BufferId) {
    if let Some(id) = session_in(cx.editor(), b) {
        ended(cx, id, None);
    } else if let Some(id) = login_in(cx.editor(), b) {
        acp::session::login_ended(cx, id, b, Err("its terminal was closed".to_owned()));
    }
}

fn login_in(ed: &Editor, b: BufferId) -> Option<SessionId> {
    hub(ed)?
        .sessions
        .iter()
        .find(|(_, entry)| {
            entry
                .acp
                .as_ref()
                .is_some_and(|link| link.phase == Phase::LoginTerminal(b))
        })
        .map(|(id, _)| id)
}

fn active_turn(entry: &Entry) -> bool {
    match entry.session.surface {
        Surface::External => false,
        Surface::Acp(_) => entry
            .acp
            .as_ref()
            .is_some_and(|link| link.phase != Phase::Ended && link.turn.is_some()),
        Surface::Terminal(_) => matches!(entry.session.state, AgentState::Working | AgentState::Blocked),
    }
}

/// Only turns a restart would interrupt. External agents outlive the editor.
pub fn active_turns(ed: &Editor) -> Vec<(SessionId, u64, String)> {
    hub(ed)
        .into_iter()
        .flat_map(|hub| hub.sessions.values())
        .filter(|entry| active_turn(entry))
        .map(|entry| (entry.session.id, entry.session.turn, entry.session.name(ed)))
        .collect()
}

pub(crate) fn running_acp(ed: &Editor) -> (Vec<SessionId>, Vec<String>) {
    hub(ed)
        .into_iter()
        .flat_map(|hub| hub.sessions.values())
        .filter(|entry| entry.acp.as_ref().is_some_and(|link| link.phase != Phase::Ended))
        .map(|entry| (entry.session.id, entry.session.name(ed)))
        .unzip()
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.extension(Hub::default());
    reg.extension(AgentProject(Rc::new(|ed, session| {
        session_ref(ed, session?)?.project.clone()
    })));
    reg.extension(identity::SessionNames(name_of));
    reg.post_invocation(Rc::new(Notice));
    crate::subscribe_global(reg, EventKind::FocusChanged, BufferKinds::all(), on_focus);
    crate::subscribe_global(
        reg,
        EventKind::ViewBufferChanged,
        BufferKinds::all(),
        on_buffer_shown,
    );
    crate::subscribe_global(reg, EventKind::BufferKilled, BufferKinds::all(), on_killed);
    let commands: [(&str, &str, Handler); 4] = [
        (
            "agents.new_here",
            "Start and focus an agent in this directory. A prefix always asks which agent to start. For agents in `agents.use_acp`, ned lists the conversation before the terminal. With `agents.new_sends_region` on, the active region waits in the agent's input for your question.",
            Handler::Async(|core, inv, _| Box::pin(new_agent(core, inv, At::Here))),
        ),
        (
            "agents.new_project",
            "Start and focus an agent at the project root. A prefix always asks which agent to start. For agents in `agents.use_acp`, ned lists the conversation before the terminal. With `agents.new_sends_region` on, the active region waits in the agent's input for your question.",
            Handler::Async(|core, inv, _| Box::pin(new_agent(core, inv, At::Project))),
        ),
        (
            "agents.cancel",
            "Stop an adapter installation, startup, login, a setting change or the current turn. Dismiss pending ACP questions. Queued drafts and their attachments return to an empty prompt or to prompt history.",
            Handler::Async(|core, inv, _| Box::pin(cancel_command(core, inv))),
        ),
        (
            "agents.kill",
            "End the current agent after asking; the terminal ned started it in goes with it, an ACP thread stays.",
            Handler::Async(|core, inv, _| Box::pin(kill_command(core, inv))),
        ),
    ];
    for (name, doc, handler) in commands {
        reg.command(CommandDef::anywhere(name, doc, handler))?;
    }
    Ok(())
}

#[cfg(test)]
mod checkpoint_tests {

    use super::*;

    #[test]
    fn a_process_local_acp_id_cannot_recover_an_earlier_checkpoint() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let b = cx.editor().buffers.by_name("scratch").expect("scratch");
            let keys = [0, 1].map(|_| {
                let id = start_acp(cx, b, "demo".into(), None, PathBuf::new());
                acp_opened(cx, id, "fake-session-1", false);
                assert!(!needs_review_base(cx.editor(), id));
                let key = checkpoint_key(cx.editor(), id).expect("key");
                ended(cx, id, None);
                key
            });
            assert_ne!(keys[0], keys[1]);
        });
    }

    #[test]
    fn pruning_keeps_the_reused_first_checkpoint_until_review() {
        use ned_app::headless::{Harness, HarnessOpts, ext::git};
        use ned_git::checkpoint::Retention;

        let mut h = Harness::new(HarnessOpts {
            services: git::services(),
            ..HarnessOpts::default()
        })
        .expect("editor");
        let service = h.update(crate::review::checkpoint::git_service);
        let project = h.fixture();
        git::fixture_step(&h, project.dir(), &["init", "-q"]).expect("repository");
        let repo = git::block_on(&h, service.open(project.dir())).unwrap().unwrap();
        let checkpoints = repo.checkpoints();
        let capture = || {
            git::block_on(&h, checkpoints.create("turns", "prompt", CancelToken::detached()))
                .unwrap()
                .unwrap()
                .at
        };
        project.write("a", "before").unwrap();
        let first = capture();
        let resumed = capture();
        assert_eq!(first, resumed);
        project.write("a", "after").unwrap();
        let next = capture();
        let id = h.update(|cx| {
            let b = cx.editor().buffers.by_name("scratch").unwrap();
            let id = attach(cx, b, "claude".into());
            restore_review_base(cx.editor(), id, None);
            link_native(cx, id, "turns");
            record_checkpoint(cx, id, resumed);
            record_checkpoint(cx, id, next.clone());
            assert!(needs_review_base(cx.editor(), id));
            id
        });
        let retention = Retention {
            keep: 1,
            max_age: Duration::ZERO,
        };
        let prune = |h: &Harness| {
            let held = h.core().read(|r| review_bases(r.editor()).collect()).unwrap();
            git::block_on(h, checkpoints.prune(retention, || Ok(held)))
                .unwrap()
                .unwrap()
        };
        assert_eq!(prune(&h), 0);
        h.update(|cx| set_review_base(cx, id, &next));
        assert_eq!(prune(&h), 1);
    }

    #[test]
    fn a_queued_prompt_invalidates_a_review_even_if_capture_fails() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let id = insert(cx, Arc::from("demo"), Surface::External, None, None, None);
            begin_prompt(cx.editor(), id, CancelToken::detached());
            let at = CheckpointRef {
                worktree: "demo".into(),
                session: "demo".into(),
                n: 1,
            };
            record_checkpoint(cx, id, at.clone());
            let first = review_turn(cx.editor(), id).expect("first prompt");
            begin_prompt(cx.editor(), id, CancelToken::detached());
            let next = review_turn(cx.editor(), id).expect("queued prompt");
            assert_eq!(first.turn, next.turn);
            assert_ne!(first, next);
            assert_eq!(review_base(cx.editor(), id).expect("first checkpoint"), at);
        });
    }

    #[test]
    fn reusing_a_session_slot_after_restart_keeps_checkpoint_histories_apart() {
        use crate::review::checkpoint::{owns, session_key};

        let start_agent = || {
            let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
            let id = h.update(|cx| {
                let b = cx.editor().buffers.by_name("scratch").expect("scratch");
                attach(cx, b, "codex".into())
            });
            (h, id)
        };
        let (mut h, id) = start_agent();
        let at = CheckpointRef {
            worktree: "demo".into(),
            session: h.update(|cx| session_key(cx.editor(), id).expect("first key")),
            n: 1,
        };
        let saved = at.refname();
        drop(h);

        let (mut h, next) = start_agent();
        assert_eq!(id, next);
        h.update(|cx| {
            let at = CheckpointRef::parse(&saved).expect("saved checkpoint");
            let key = session_key(cx.editor(), next).expect("new key");
            assert_ne!(key, at.session);
            assert!(!owns(cx.editor(), next, &at));
            assert_eq!(session_key(cx.editor(), next).expect("same session"), key);

            ended(cx, next, None);
            let numeric = CheckpointRef {
                session: next.to_wire().to_string().into(),
                ..at
            };
            assert!(session_key(cx.editor(), next).is_err());
            assert!(!owns(cx.editor(), next, &numeric));
        });
    }

    #[test]
    fn changing_conversations_in_one_terminal_retires_the_previous_turn() {
        use AgentState::{Blocked, Done, Error, Idle, Unknown, Working};

        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let b = cx.editor().buffers.by_name("scratch").expect("scratch");
            for state in [Working, Blocked, Error, Done] {
                let id = attach(cx, b, "claude".into());
                let old = StateReport {
                    session: id,
                    source: StateSource::Hooks,
                    state,
                    reason: Some("old turn".into()),
                };
                report(cx, old).expect("previous turn");
                list::note_prompt(cx, id, "old task");
                link_native(cx, id, "first");
                link_native(cx, id, "first");
                assert_eq!(state_of(cx.editor(), id), Some(state));
                assert_eq!(list::prompted(cx.editor(), id).as_deref(), Some("old task"));
                let turn = session_ref(cx.editor(), id).expect("session").turn;

                link_native(cx, id, "second");
                let new = session_ref(cx.editor(), id).expect("new conversation");
                assert_eq!(new.state, Unknown);
                assert_eq!(new.turn, turn);
                assert!(new.seen && new.reason.is_none() && new.wait_for.is_none());
                assert!(list::prompted(cx.editor(), id).is_none());
                let prompt = StateReport {
                    session: id,
                    source: StateSource::Screen,
                    state: Idle,
                    reason: None,
                };
                report(cx, prompt.clone()).expect("ready");
                assert_eq!(state_of(cx.editor(), id), Some(Idle));
                report(
                    cx,
                    StateReport {
                        state: Working,
                        ..prompt.clone()
                    },
                )
                .expect("new turn");
                report(cx, prompt).expect("finished");
                let new = session_ref(cx.editor(), id).expect("new conversation");
                assert_eq!(new.state, Done);
                assert_eq!(new.turn, turn + 1);
                ended(cx, id, None);
            }
        });
    }

    #[test]
    fn learning_the_native_id_keeps_the_first_checkpoint_namespace() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let id = insert(cx, Arc::from("demo"), Surface::External, None, None, None);
            let first = checkpoint_key(cx.editor(), id).expect("checkpoint key");
            link_native(cx, id, "permanent-id");
            assert_eq!(checkpoint_key(cx.editor(), id), Some(first));
        });
    }

    #[test]
    fn sessions_with_similar_ids_own_only_their_own_checkpoints() {
        use crate::review::checkpoint::owns;

        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let ids = ["a:b", "a_b"];
            let agents = ids.map(|native| register_external(cx, "demo", native, None));
            let stored = ids.map(|session| {
                let at = CheckpointRef {
                    worktree: Arc::from("demo"),
                    session: Arc::from(session),
                    n: 1,
                };
                CheckpointRef::parse(&at.refname()).expect("a checkpoint ref")
            });
            for (i, agent) in agents.into_iter().enumerate() {
                for (j, at) in stored.iter().enumerate() {
                    assert_eq!(owns(cx.editor(), agent, at), i == j, "{} and {at:?}", ids[i]);
                }
            }
            // An explicit checkpoint record takes precedence over the session name in the ref.
            record_checkpoint(cx, agents[0], stored[1].clone());
            assert!(owns(cx.editor(), agents[0], &stored[1]));

            let b = cx.editor().buffers.by_name("scratch").expect("scratch");
            let acp = start_acp(cx, b, "demo".into(), None, PathBuf::new());
            acp_opened(cx, acp, ids[0], false);
            assert!(!owns(cx.editor(), acp, &stored[0]));
            acp_opened(cx, acp, "adapter-only", false);
            assert_eq!(find_native(cx.editor(), "demo", "adapter-only"), None);
        });
    }

    #[test]
    fn projectless_session_remembers_the_directory_of_each_checkpoint() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let id = insert(cx, Arc::from("demo"), Surface::External, None, None, None);
            let at = |worktree| CheckpointRef {
                worktree: Arc::from(worktree),
                session: Arc::from("demo"),
                n: 1,
            };
            for dir in ["one", "two"] {
                remember_worktree(cx.editor(), id, &at(dir), Path::new(dir));
                record_checkpoint(cx, id, at(dir));
            }
            assert_eq!(
                checkpoint_root(cx.editor(), id, &at("one")),
                Some(PathBuf::from("one"))
            );
        });
    }
}
