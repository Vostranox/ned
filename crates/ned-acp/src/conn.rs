// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Apply updates in wire order so the core sees the last reply chunk before the turn ends.
//! Serve commands first so a slow core or a blocked pipe cannot delay cancellation or close.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::future::poll_fn;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker, ready};
use std::time::Duration;

use agent_client_protocol_schema::v1::{
    AGENT_METHOD_NAMES, AgentCapabilities, AuthMethod, AuthMethodId, AuthState, AuthStatusUpdateNotification,
    AuthenticateRequest, AvailableCommand, CLIENT_METHOD_NAMES, CancelNotification, CloseSessionRequest,
    ContentBlock, Implementation, InitializeRequest, ListSessionsRequest, ListSessionsResponse,
    LoadSessionRequest, McpServer, NewSessionRequest, PermissionOptionId, PromptRequest, ReadTextFileRequest,
    RequestPermissionOutcome, RequestPermissionResponse, ResumeSessionRequest, SelectedPermissionOutcome,
    SessionConfigId, SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory,
    SessionConfigOptionValue, SessionConfigValueId, SessionId, SessionInfo, SessionInfoUpdate, SessionModeId,
    SessionModeState, SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, SetSessionModeRequest,
    SetSessionModeResponse, UsageUpdate, WriteTextFileRequest,
};
use futures_util::future::{self, BoxFuture};
use futures_util::stream::Stream;
use ned_base::{BatchLimits, BatchSink, CancelToken, Closed, ErrorKind, Merge, Role, TryPushError, trace};
use ned_rpc::error::code;
use ned_rpc::peer::{Pending, Response};
use ned_rpc::{
    CloseReason, Dialect, FrameError, FrameWrite, Id, Incoming, Notification, Offload, Peer, PeerConfig,
    PeerError, RawJson, Reply, Request, RpcError,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use tokio_util::bytes::Bytes;

use crate::client::{AcpClient, ClientCaps, PermissionAsk, PermissionKey, Withdrawn};
use crate::decode::{self, PermissionRequest, Stop, Update};
use crate::intake::{self, Capacity, IntakeReceiver, IntakeSender};
use crate::limits::{ACP_LIMITS, PROTOCOL_VERSION};
use crate::log::TrafficLog;
use crate::sessions::{Continuation, Open, Pages, Reopening};
use crate::thread::{self, Entry, EntryId, Mirror, Thread};
use crate::transport::{LoggedWriter, logged};

pub const COMMANDS: usize = 16;

pub const DELTA_LIMITS: BatchLimits = BatchLimits {
    in_flight: 2,
    max_weight: 4 << 20,
};

/// Count both queued messages and requests awaiting replies.
const OUTBOUND: usize = 32;

/// Permission requests bypass intake limits. Bound their parameters here, allowing one oversized request.
const QUEUED_QUESTIONS: usize = 64;
const QUEUED_QUESTION_BYTES: usize = 16 << 20;

/// Unlike a file edit a form only carries questions. Bound it before JSON expansion.
/// The RPC peer also limits the number awaiting answers to ACP_LIMITS.max_in_flight.
const FORM_BYTES: usize = 64 << 10;

/// Codex may start a turn itself after receiving a late answer. Never leave a
/// window for an unrelated future status report to start work on ned's behalf.
const CONTINUATION_WAIT: Duration = Duration::from_secs(5);
const CODEX_ADAPTER: &str = "@agentclientprotocol/codex-acp";

const CLOSE_WAIT: Duration = Duration::from_secs(1);

/// After this delay the user can close the connection even if the turn is still running.
const CANCEL_WAIT: Duration = Duration::from_secs(5);

/// A setting can change permissions. Never resume prompting on an unconfirmed connection.
const SETTING_WAIT: Duration = Duration::from_secs(30);

/// Allow time after EOF for the process to report its exit status.
const EXIT_WAIT: Duration = Duration::from_secs(2);

const AUTH_REQUIRED: i64 = -32000;
const RESOURCE_NOT_FOUND: i64 = -32002;

const OPEN_WAIT: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
pub struct ConnConfig {
    pub name: String,
    pub client_info: Implementation,
    pub caps: ClientCaps,
    pub open: Open,
    /// Must be absolute.
    pub cwd: PathBuf,
    pub mcp_servers: Vec<McpServer>,
    pub offload: Offload,
}

impl ConnConfig {
    pub fn new(name: impl Into<String>, client_info: Implementation, cwd: impl Into<PathBuf>) -> Self {
        Self {
            name: name.into(),
            client_info,
            caps: ClientCaps::default(),
            open: Open::New,
            cwd: cwd.into(),
            mcp_servers: Vec::new(),
            offload: Offload::inline(),
        }
    }

    #[must_use]
    pub fn with_caps(mut self, caps: ClientCaps) -> Self {
        self.caps = caps;
        self
    }

    #[must_use]
    pub fn with_open(mut self, open: Open) -> Self {
        self.open = open;
        self
    }

    #[must_use]
    pub fn with_mcp_servers(mut self, servers: Vec<McpServer>) -> Self {
        self.mcp_servers = servers;
        self
    }

    #[must_use]
    pub fn with_offload(mut self, offload: Offload) -> Self {
        self.offload = offload;
        self
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Prompt {
        blocks: Vec<ContentBlock>,
        /// Shown in the thread.
        label: String,
    },
    /// During startup this ends the connection.
    Cancel,
    /// Only agent login methods use this command. Terminal login runs separately.
    Authenticate(AuthMethodId),
    SetMode(SessionModeId),
    SetOption {
        config_id: SessionConfigId,
        value: SessionConfigOptionValue,
    },
    Close,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Started {
    pub agent: Option<Implementation>,
    pub capabilities: AgentCapabilities,
    pub auth: Vec<AuthChoice>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthChoice {
    Agent {
        id: AuthMethodId,
        name: String,
        description: Option<String>,
    },
    /// Run the agent's own program for terminal login.
    Terminal {
        id: AuthMethodId,
        name: String,
        description: Option<String>,
        args: Vec<String>,
        /// Standard terminal methods append arguments. Qwen's metadata replaces the ACP flag.
        append: bool,
        env: BTreeMap<String, String>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Ready {
    pub session_id: SessionId,
    pub modes: Option<SessionModeState>,
    pub config_options: Option<Vec<SessionConfigOption>>,
    /// Opening reports disagreed. A requested initial mode needs explicit confirmation.
    pub mode_conflict: bool,
    /// Subsequent thread deltas apply to this replay.
    pub history: Option<Mirror>,
}

/// Some agents omit the category but use familiar option ids.
pub fn option_category(option: &SessionConfigOption) -> Option<SessionConfigOptionCategory> {
    option.category.clone().or_else(|| category_for_id(&option.id.0))
}

/// Infer a missing category from the option id, including ids saved by older clients.
pub fn category_for_id(id: &str) -> Option<SessionConfigOptionCategory> {
    let key: String = id.chars().filter(char::is_ascii_alphanumeric).collect();
    match key.to_ascii_lowercase().as_str() {
        "model" | "modelid" => Some(SessionConfigOptionCategory::Model),
        "effort" | "reasoningeffort" | "thoughtlevel" | "thinkinglevel" => {
            Some(SessionConfigOptionCategory::ThoughtLevel)
        }
        "mode" | "sessionmode" | "permissionmode" | "approvalmode" => Some(SessionConfigOptionCategory::Mode),
        _ => None,
    }
}

/// Only one selector can mirror the legacy mode. Other mode settings have independent choices.
pub fn mode_option(options: &[SessionConfigOption]) -> Option<&SessionConfigOption> {
    options.get(mode_index(options)?)
}

fn mode_index(options: &[SessionConfigOption]) -> Option<usize> {
    let selectors = options
        .iter()
        .enumerate()
        .filter(|(_, option)| matches!(option.kind, SessionConfigKind::Select(_)));
    // The canonical id wins even when an approval selector also declares itself a mode.
    let mode = Some(SessionConfigOptionCategory::Mode);
    if let Some((index, _)) = selectors
        .clone()
        .find(|(_, option)| &*option.id.0 == "mode" && option_category(option) == mode)
    {
        return Some(index);
    }
    // Only infer from aliases if the agent did not declare a mode selector.
    let mut declared = selectors.clone().filter(|(_, option)| option.category == mode);
    if let Some((index, _)) = declared.next() {
        return declared.next().is_none().then_some(index);
    }
    let mut inferred = selectors.filter(|(_, option)| option_category(option) == mode);
    let (index, _) = inferred.next()?;
    inferred.next().is_none().then_some(index)
}

fn config_mode(options: &[SessionConfigOption]) -> Option<SessionModeId> {
    let option = mode_option(options)?;
    let SessionConfigKind::Select(select) = &option.kind else {
        return None;
    };
    Some(SessionModeId::new(Arc::clone(&select.current_value.0)))
}

impl Ready {
    /// Keep the legacy and configuration forms of a mode in sync.
    pub fn set_mode(&mut self, mode: SessionModeId) {
        if let Some(modes) = &mut self.modes {
            modes.current_mode_id = mode.clone();
        }
        if let Some(options) = &mut self.config_options
            && let Some(index) = mode_index(options)
            && let SessionConfigKind::Select(select) = &mut options[index].kind
        {
            select.current_value = SessionConfigValueId::new(Arc::clone(&mode.0));
        }
    }
}

// The schema silently drops malformed optional fields. Validate them before a queued prompt can run.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Reopened {
    modes: Option<SessionModeState>,
    #[serde(default, deserialize_with = "reopened_options")]
    config_options: Option<Vec<SessionConfigOption>>,
}

impl Reopened {
    fn decode(raw: &RawJson, method: &str) -> Result<Self, EndReason> {
        match raw.as_bytes().trim_ascii() {
            b"null" => Ok(Self::default()),
            [b'{', ..] => raw
                .decode()
                .map_err(|err| EndReason::Refused(format!("the answer to {method}: {err}"))),
            _ => Err(EndReason::Refused(format!("expected an object from {method}"))),
        }
    }
}

// Skip future option kinds without accepting malformed settings of a kind we understand.
fn reopened_options<'de, D>(d: D) -> Result<Option<Vec<SessionConfigOption>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;

    #[derive(Deserialize)]
    struct Kind {
        r#type: String,
    }

    let Some(options) = Option::<Vec<&serde_json::value::RawValue>>::deserialize(d)? else {
        return Ok(None);
    };
    let mut known = Vec::with_capacity(options.len());
    for option in options {
        let kind: Kind = serde_json::from_str(option.get()).map_err(D::Error::custom)?;
        if matches!(kind.r#type.as_str(), "select" | "boolean") {
            known.push(serde_json::from_str(option.get()).map_err(D::Error::custom)?);
        }
    }
    Ok(Some(known))
}

#[derive(Default)]
struct Opening {
    early: Vec<(decode::SessionUpdate, usize)>,
    bytes: usize,
    mode: Option<SessionModeId>,
    options: Option<Vec<SessionConfigOption>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnEnd {
    Stopped(Stop),
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exit {
    pub status: String,
    pub stderr: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EndReason {
    /// A completed listing also closes the connection.
    Closed,
    /// The agent supports neither load nor resume.
    CannotReopen,
    Refused(String),
    SettingTimedOut,
    /// Only an explicit report from the agent proves the session is missing.
    MissingSession,
    /// A protocol error takes precedence over a later process exit.
    Lost(CloseReason),
    Exited(Exit),
}

impl fmt::Display for EndReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EndReason::Closed => f.write_str("the session was closed"),
            EndReason::CannotReopen => f.write_str("the agent cannot open a saved session"),
            EndReason::Refused(why) => f.write_str(why),
            EndReason::SettingTimedOut => f.write_str("the agent did not confirm the setting in time"),
            EndReason::MissingSession => f.write_str("the saved conversation is unavailable"),
            EndReason::Lost(reason) => write!(f, "the connection was lost: {reason}"),
            EndReason::Exited(exit) => {
                write!(f, "the agent {}", exit.status)?;
                for line in &exit.stderr {
                    write!(f, "\n  {line}")?;
                }
                Ok(())
            }
        }
    }
}

/// The core must apply these in order.
#[derive(Clone, Debug, PartialEq)]
pub enum Delta {
    Started(Box<Started>),
    AuthRequired {
        message: String,
        choices: Vec<AuthChoice>,
    },
    Ready(Ready),
    Sessions(Vec<SessionInfo>),
    MoreSessions(Arc<Continuation>),
    Thread(thread::Delta),
    TurnStarted {
        label: String,
        /// A reply to an asynchronous question started this turn, with no new draft.
        continuation: bool,
    },
    /// Each started turn ends once, even on disconnect.
    TurnEnded(TurnEnd),
    /// The agent has not answered the cancelled prompt. The turn is still active.
    CancelTimedOut,
    Commands(Vec<AvailableCommand>),
    Mode(SessionModeId),
    /// Replaces the entire list.
    ConfigOptions(Vec<SessionConfigOption>),
    /// A setting request succeeded. Mode and option updates alone can be unsolicited.
    SettingApplied,
    Info(SessionInfoUpdate),
    Usage(UsageUpdate),
    /// The connection rejected the command before sending it.
    Refused(String),
    Failed(String),
    Ended(EndReason),
}

/// Weight batches by message size so a slow core puts backpressure on the adapter.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Deltas {
    items: Vec<Delta>,
    bytes: usize,
}

impl Deltas {
    pub fn take_history(&mut self) -> Option<Mirror> {
        self.items.iter_mut().find_map(|delta| match delta {
            Delta::Ready(ready) if ready.history.as_ref().is_some_and(|h| !h.is_empty()) => {
                ready.history.take()
            }
            _ => None,
        })
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, delta: Delta, bytes: usize) {
        self.bytes = self
            .bytes
            .saturating_add(std::mem::size_of::<Delta>())
            .saturating_add(bytes);
        self.items.push(delta);
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

impl Merge for Deltas {
    fn merge(&mut self, later: Self) {
        self.items.extend(later.items);
        self.bytes = self.bytes.saturating_add(later.bytes);
    }

    fn weight(&self) -> usize {
        self.bytes
    }
}

impl IntoIterator for Deltas {
    type Item = Delta;
    type IntoIter = std::vec::IntoIter<Delta>;

    fn into_iter(self) -> Self::IntoIter {
        self.items.into_iter()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CommandError {
    #[error("the agent's connection is busy")]
    Busy,
    #[error("the agent's connection ended")]
    Ended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AnswerError {
    #[error("the agent no longer asks this")]
    NotAsked,
    #[error("the agent did not offer this option")]
    NotOffered,
}

/// Dropping the last handle closes the connection.
#[derive(Clone, Debug)]
pub struct AcpHandle {
    commands: mpsc::Sender<Command>,
    shared: Arc<Shared>,
}

impl AcpHandle {
    /// Sends `command` without waiting.
    ///
    /// # Errors
    ///
    /// [`CommandError::Busy`] if the queue is full or [`CommandError::Ended`] if the connection closed.
    pub fn send(&self, command: Command) -> Result<(), CommandError> {
        self.commands.try_send(command).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => CommandError::Busy,
            mpsc::error::TrySendError::Closed(_) => CommandError::Ended,
        })
    }

    /// Only the revision shown to the user can be answered. A withdrawal invalidates its key.
    ///
    /// # Errors
    ///
    /// [`AnswerError::NotAsked`] for a stale question or [`AnswerError::NotOffered`] for an unknown option.
    pub fn answer(&self, key: &PermissionKey, option: &PermissionOptionId) -> Result<(), AnswerError> {
        self.shared.questions.lock().answer(key, option)
    }

    pub fn log(&self) -> &Arc<TrafficLog> {
        &self.shared.log
    }

    pub fn is_ended(&self) -> bool {
        *self.shared.ended.borrow()
    }

    /// Unlike a handle, this watch lets the connection close.
    pub(crate) fn end_watch(&self) -> watch::Receiver<bool> {
        self.shared.ended.subscribe()
    }

    /// The last deltas may still be waiting for the core when this returns.
    pub async fn ended(&self) {
        let mut ended = self.shared.ended.subscribe();
        // The sender lives in `shared`, as long as `self`.
        let _ = ended.wait_for(|ended| *ended).await;
    }
}

pub struct Transport<R, W> {
    pub reader: R,
    pub writer: W,
    pub log: Arc<TrafficLog>,
    /// The exit status explains EOF. The reader must still drain the adapter's output.
    pub exit: Option<BoxFuture<'static, Exit>>,
}

/// Run on the services runtime. The connection sends `initialize` without waiting for a command.
pub fn start<R, W>(
    rt: &Handle,
    config: ConnConfig,
    transport: Transport<R, W>,
    client: Arc<dyn AcpClient>,
    sink: BatchSink<Deltas>,
) -> AcpHandle
where
    R: Stream<Item = Result<Bytes, FrameError>> + Send + 'static,
    W: FrameWrite + 'static,
{
    let (events, intake) = intake::channel(Capacity::CONNECTION);
    let shared = Arc::new(Shared {
        questions: Mutex::default(),
        calls: Calls::default(),
        log: Arc::clone(&transport.log),
        ended: watch::Sender::new(false),
    });
    let handler = Handler {
        events: events.clone(),
        shared: Arc::clone(&shared),
        caps: config.caps,
        client: Arc::clone(&client),
    };
    let peer_config = PeerConfig::new(format!("acp:{}", config.name), Dialect::ACP, ACP_LIMITS)
        .with_offload(config.offload.clone());
    let peer = Peer::start(
        rt,
        peer_config,
        logged(transport.reader, Arc::clone(&transport.log)),
        LoggedWriter::new(transport.writer, Arc::clone(&transport.log)),
        handler,
    );
    let (commands, command_rx) = mpsc::channel(COMMANDS);
    let conn = Conn {
        peer,
        intake,
        events,
        commands: command_rx,
        client,
        sink,
        shared: Arc::clone(&shared),
        config,
        thread: Thread::new(),
        phase: Phase::Initializing,
        turn: None,
        turns: 0,
        codex: false,
        follow_up: None,
        async_forms: CancelToken::detached(),
        session: None,
        opening: Opening::default(),
        pending_mode: None,
        waiting: None,
        pages: Pages::default(),
        agent: AgentCapabilities::default(),
        auth: Vec::new(),
        out: Deltas::new(),
        delivering: None,
        asking: None,
        ended: None,
        outbox: VecDeque::new(),
        sending: None,
        close_by: None,
        changing: false,
    };
    rt.spawn(conn.run(transport.exit));
    AcpHandle { commands, shared }
}

struct Shared {
    questions: Mutex<Questions>,
    calls: Calls,
    log: Arc<TrafficLog>,
    ended: watch::Sender<bool>,
}

impl fmt::Debug for Shared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Shared")
            .field("questions", &self.questions.lock().open.len())
            .finish_non_exhaustive()
    }
}

type Answered = Result<RequestPermissionOutcome, RpcError>;

#[derive(Default)]
struct Questions {
    next: u64,
    open: BTreeMap<u64, Question>,
    /// Count unread events even if their questions have been withdrawn.
    queued: usize,
    queued_bytes: usize,
}

struct Question {
    key: PermissionKey,
    /// The peer cancels this on withdrawal or disconnect.
    cancel: CancelToken,
    answer: oneshot::Sender<Answered>,
    state: State,
}

enum State {
    Queued(RawJson),
    /// The task has the parameters but has yet to ask the client.
    Reading,
    // A later request may reuse this entry for a different command.
    Asked(EntryId, Arc<PermissionRequest>, Box<thread::ToolCall>),
    Withdrawn(Withdrawn),
}

impl Questions {
    fn register(
        &mut self,
        request: Id,
        cancel: CancelToken,
        answer: oneshot::Sender<Answered>,
        params: RawJson,
    ) -> Option<u64> {
        let weight = params.len();
        let crowded = self.queued >= QUEUED_QUESTIONS
            || (self.queued_bytes > 0 && self.queued_bytes.saturating_add(weight) > QUEUED_QUESTION_BYTES);
        if crowded {
            return None;
        }
        self.next += 1;
        self.queued += 1;
        self.queued_bytes += weight;
        self.open.insert(
            self.next,
            Question {
                key: PermissionKey::new(self.next, request),
                cancel,
                answer,
                state: State::Queued(params),
            },
        );
        Some(self.next)
    }

    fn take_params(&mut self, serial: u64) -> Option<RawJson> {
        self.queued -= 1;
        let question = self.open.get_mut(&serial)?;
        let State::Queued(params) = std::mem::replace(&mut question.state, State::Reading) else {
            return None;
        };
        self.queued_bytes -= params.len();
        Some(params)
    }

    fn remove(&mut self, serial: u64) -> Option<Question> {
        let question = self.open.remove(&serial)?;
        if let State::Queued(params) = &question.state {
            self.queued_bytes -= params.len();
        }
        Some(question)
    }

    fn answer(&mut self, key: &PermissionKey, option: &PermissionOptionId) -> Result<(), AnswerError> {
        let serial = key.serial();
        let question = self.open.get(&serial).ok_or(AnswerError::NotAsked)?;
        let State::Asked(_, request, _) = &question.state else {
            return Err(AnswerError::NotAsked);
        };
        if question.key != *key || question.cancel.is_cancelled() {
            return Err(AnswerError::NotAsked);
        }
        if !request.options.iter().any(|choice| choice.id == *option) {
            return Err(AnswerError::NotOffered);
        }
        let outcome = RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(option.clone()));
        self.remove(serial)
            .and_then(|question| question.answer.send(Ok(outcome)).ok())
            .ok_or(AnswerError::NotAsked)
    }

    fn asked(
        &mut self,
        serial: u64,
        entry: EntryId,
        request: Arc<PermissionRequest>,
        call: Box<thread::ToolCall>,
    ) -> Option<PermissionKey> {
        let question = self.open.get_mut(&serial)?;
        if question.cancel.is_cancelled() {
            // The handler removes a cancelled request.
            return None;
        }
        question.state = State::Asked(entry, request, call);
        Some(question.key.clone())
    }

    /// A partial update belongs to the newest open request for this entry.
    /// Compare with that request even when the shared transcript already has the new value.
    fn revise(&mut self, entry: EntryId, change: &thread::CallChange) -> Option<PermissionAsk> {
        let (key, request, call) = self.open.values_mut().rev().find_map(|q| {
            let State::Asked(id, request, call) = &mut q.state else {
                return None;
            };
            (*id == entry && !q.cancel.is_cancelled()).then_some((&mut q.key, request, call))
        })?;
        let changed = change.kind.is_some_and(|v| v != call.kind)
            || change.title.as_ref().is_some_and(|v| v != &call.title)
            || change
                .name
                .as_ref()
                .is_some_and(|v| Some(v) != call.name.as_ref())
            || change
                .raw_input
                .as_ref()
                .is_some_and(|v| Some(v) != call.raw_input.as_ref())
            || change.locations.as_ref().is_some_and(|v| v != &call.locations)
            || change.content.as_ref().is_some_and(|v| v != &call.content);
        call.apply(change);
        if !changed || !call.status.is_open() {
            return None;
        }
        key.revision += 1;
        Some(PermissionAsk {
            key: key.clone(),
            entry,
            request: Arc::clone(request),
            call: call.clone(),
        })
    }

    fn gone(&mut self, serial: u64) -> Option<(PermissionKey, Withdrawn)> {
        let State::Withdrawn(why) = self.open.get(&serial)?.state else {
            return None;
        };
        let question = self.remove(serial)?;
        Some((question.key, why))
    }

    fn settle(&mut self, serial: u64, answered: Answered) {
        if let Some(question) = self.remove(serial) {
            let _ = question.answer.send(answered);
        }
    }

    fn retire_tool(&mut self, entry: EntryId) -> Vec<PermissionKey> {
        // Withdraw queued questions before the visible one can reveal them.
        let keys: Vec<_> = self
            .open
            .iter()
            .rev()
            .filter(|(_, question)| matches!(question.state, State::Asked(id, ..) if id == entry))
            .map(|(_, question)| question.key.clone())
            .collect();
        for key in &keys {
            self.settle(key.serial(), Ok(RequestPermissionOutcome::Cancelled));
        }
        keys
    }

    fn retire(&mut self, why: Withdrawn, answer: bool) -> Vec<(PermissionKey, Withdrawn)> {
        self.queued_bytes = 0;
        std::mem::take(&mut self.open)
            .into_values()
            .filter_map(|question| {
                if answer {
                    let _ = question.answer.send(Ok(RequestPermissionOutcome::Cancelled));
                }
                let why = match question.state {
                    State::Asked(..) => why,
                    State::Withdrawn(earlier) => earlier,
                    State::Queued(_) | State::Reading => return None,
                };
                Some((question.key, why))
            })
            .collect()
    }
}

#[derive(Clone, Debug)]
enum CallKind {
    Initialize,
    Authenticate,
    NewSession,
    Reopen(Reopening),
    List,
    Prompt,
    SetMode(SessionModeId),
    SetOption,
    Close,
}

impl CallKind {
    fn is_setting(&self) -> bool {
        matches!(self, Self::SetMode(_) | Self::SetOption)
    }
}

/// The reader queues ready replies before the next request or update. The connection task
/// collects any replies after the last message.
#[derive(Default)]
struct Calls(Mutex<CallList>);

#[derive(Default)]
struct CallList {
    waiting: Vec<Call>,
    /// Cleared as soon as the reply enters the intake, even if the core is behind.
    setting_by: Option<Instant>,
    /// Both tasks poll with the connection task's waker so the last reply wakes it.
    waker: Option<Waker>,
}

struct Call {
    kind: CallKind,
    answer: BoxFuture<'static, Result<Response, PeerError>>,
}

impl CallList {
    fn keep_waker(&mut self, waker: &Waker) {
        if !self.waker.as_ref().is_some_and(|kept| kept.will_wake(waker)) {
            self.waker = Some(waker.clone());
        }
    }

    fn add(&mut self, kind: CallKind, pending: Pending) {
        // Exhausting the Tokio budget must not hide a ready reply behind a later message.
        let answer = tokio::task::unconstrained(async move {
            let never = CancelToken::never();
            pending.receive(&never).await
        });
        self.waiting.push(Call {
            kind,
            answer: Box::pin(answer),
        });
    }

    fn answered(
        &mut self,
        kind: CallKind,
        answer: Result<Response, PeerError>,
        events: &IntakeSender<Event>,
    ) {
        if kind.is_setting() {
            self.setting_by = None;
        }
        // Bounded by ned's own requests ([`OUTBOUND`]).
        let _ = events.push_now(Event::Answered(kind, answer), 0);
    }
}

impl Calls {
    /// Hold the lock through registration so the reader cannot miss an immediate reply.
    fn poll_send(
        &self,
        sending: &mut Option<Sending>,
        events: &IntakeSender<Event>,
        log: &TrafficLog,
        cx: &mut Context<'_>,
    ) -> Poll<()> {
        let Some(message) = sending else {
            return Poll::Pending;
        };
        let mut list = self.0.lock();
        list.keep_waker(cx.waker());
        let sent = ready!(message.sent.as_mut().poll(cx));
        *sending = None;
        match sent {
            Sent::Request(kind, Ok(pending)) => {
                // The reader takes this same lock before queuing the agent's requests and replies.
                match &kind {
                    CallKind::Prompt => {
                        let _ = events.push_now(Event::PromptSent, 0);
                    }
                    CallKind::SetMode(mode) => {
                        let _ = events.push_now(Event::ModeSent(mode.clone()), 0);
                    }
                    _ => {}
                }
                list.add(kind, pending);
            }
            Sent::Request(kind, Err(error)) => list.answered(kind, Err(error), events),
            Sent::Notification(Ok(())) => {}
            Sent::Notification(Err(_)) => log.event("the cancel was not sent"),
        }
        Poll::Ready(())
    }

    /// Keep the update or request next to the replies that preceded it. A send
    /// on the connection task must not insert a new turn or mode between them.
    fn incoming(&self, events: &IntakeSender<Event>, event: Event, weight: usize) -> bool {
        let mut list = self.0.lock();
        list.arrived(events);
        events.push_now(event, weight).is_ok()
    }

    fn arrived(&self, waker: &Waker, events: &IntakeSender<Event>) -> bool {
        let mut list = self.0.lock();
        list.keep_waker(waker);
        list.arrived(events)
    }

    fn len(&self) -> usize {
        self.0.lock().waiting.len()
    }
}

impl CallList {
    fn arrived(&mut self, events: &IntakeSender<Event>) -> bool {
        // The first send installs the waker.
        let Some(waker) = self.waker.clone() else {
            return false;
        };
        let mut cx = Context::from_waker(&waker);
        let mut moved = false;
        let mut at = 0;
        while at < self.waiting.len() {
            match self.waiting[at].answer.as_mut().poll(&mut cx) {
                Poll::Ready(answer) => {
                    let call = self.waiting.remove(at);
                    self.answered(call.kind, answer, events);
                    moved = true;
                }
                Poll::Pending => at += 1,
            }
        }
        moved
    }
}

enum Event {
    /// Earlier updates and requests still belong to the previous turn.
    PromptSent,
    /// Only later reports can contradict the requested mode.
    ModeSent(SessionModeId),
    Update(RawJson),
    AuthStatus(RawJson),
    AsyncAnswer {
        prompt: u64,
        by: Instant,
    },
    Permission(u64),
    PermissionGone(u64),
    Scope(oneshot::Sender<RequestScope>),
    Answered(CallKind, Result<Response, PeerError>),
}

struct RequestScope {
    session: SessionId,
    turn: Option<CancelToken>,
    async_forms: CancelToken,
    /// Which explicit prompt could still be continued by an accepted answer.
    prompt: Option<u64>,
}

struct Handler {
    events: IntakeSender<Event>,
    shared: Arc<Shared>,
    caps: ClientCaps,
    client: Arc<dyn AcpClient>,
}

impl Incoming for Handler {
    fn request(&self, peer: &Peer, request: Request, cancel: CancelToken) -> BoxFuture<'static, Reply> {
        let method = request.method.as_str();
        if method == CLIENT_METHOD_NAMES.session_request_permission {
            return self.permission(peer, request, cancel);
        }
        let read = method == CLIENT_METHOD_NAMES.fs_read_text_file && self.caps.read_text_file;
        let write = method == CLIENT_METHOD_NAMES.fs_write_text_file && self.caps.write_text_file;
        let form = method == CLIENT_METHOD_NAMES.elicitation_create && self.caps.form_elicitation;
        if !read && !write && !form {
            return Box::pin(future::ready(Err(RpcError::method_not_found(method))));
        }
        if form
            && request
                .params
                .as_ref()
                .is_some_and(|params| params.len() > FORM_BYTES)
        {
            return Box::pin(future::ready(Err(RpcError::invalid_params("form too large"))));
        }
        // Tie the request to its turn before decoding can outlast the turn.
        let (send, scope) = oneshot::channel();
        self.shared.calls.incoming(&self.events, Event::Scope(send), 0);
        let offload = peer.offload().clone();
        let client = Arc::clone(&self.client);
        let answering = form.then(|| (Arc::clone(&self.shared), self.events.clone()));
        Box::pin(async move {
            let scope = scope.await.map_err(|_| RpcError::invalid_params("no session"))?;
            if let Some((shared, events)) = answering {
                let form = offload.params(request.params, &cancel).await?;
                return scope
                    .elicit(client.as_ref(), form, cancel, &shared.calls, &events)
                    .await;
            }
            // ACP reserves -32000 for authentication. Preserve the file error's kind in data.
            let file_error = |mut err: RpcError| {
                if err.code == code::APPLICATION_ERROR {
                    err.code = code::INTERNAL_ERROR;
                }
                err
            };
            if read {
                let read: ReadTextFileRequest = offload.params(request.params, &cancel).await?;
                if read.session_id != scope.session {
                    return Err(RpcError::invalid_params("another session"));
                }
                encode(&client.read_text_file(read).await.map_err(file_error)?)
            } else {
                let write: WriteTextFileRequest = offload.params(request.params, &cancel).await?;
                if write.session_id != scope.session {
                    return Err(RpcError::invalid_params("another session"));
                }
                let over = scope
                    .turn
                    .filter(|turn| !turn.is_cancelled())
                    .ok_or_else(RpcError::cancelled)?;
                encode(
                    &client
                        .write_text_file(write, over.child())
                        .await
                        .map_err(file_error)?,
                )
            }
        })
    }

    fn notification(&self, _peer: &Peer, notification: Notification) -> BoxFuture<'static, ()> {
        let auth =
            self.caps.form_elicitation && notification.method == CLIENT_METHOD_NAMES.auth_status_update;
        if !auth && notification.method != CLIENT_METHOD_NAMES.session_update {
            return Box::pin(future::ready(()));
        }
        // The reader awaits each notification before reading the next one.
        // Queue the one message already in hand so a new send cannot overtake it.
        let params = notification.params.unwrap_or_else(RawJson::null);
        let weight = params.len();
        let event = if auth {
            Event::AuthStatus(params)
        } else {
            Event::Update(params)
        };
        self.shared.calls.incoming(&self.events, event, weight);
        let events = self.events.clone();
        Box::pin(async move { events.wait_for_room().await })
    }
}

impl RequestScope {
    async fn elicit(
        &self,
        client: &dyn AcpClient,
        form: serde_json::Value,
        cancel: CancelToken,
        calls: &Calls,
        events: &IntakeSender<Event>,
    ) -> Reply {
        if form["sessionId"].as_str() != Some(&*self.session.0) || !form["requestId"].is_null() {
            return Err(RpcError::invalid_params("expected a form for this session"));
        }
        if form["mode"] != "form"
            || !form["url"].is_null()
            || !form["message"].is_string()
            || form["requestedSchema"]["type"] != "object"
        {
            return Err(RpcError::invalid_params("expected a form"));
        }
        let asynchronous = crate::client::async_question(&form);
        let over = if asynchronous {
            self.async_forms.clone()
        } else {
            self.turn.clone().ok_or_else(RpcError::cancelled)?
        };
        if cancel.is_cancelled() || over.is_cancelled() {
            return Err(RpcError::cancelled());
        }
        // The RPC peer cancels the parent token on withdrawal or disconnect. Closing a
        // turn must also dismiss a pending form, without cancelling the RPC reply.
        let dismiss = cancel.child();
        let response = tokio::select! {
            biased;
            () = over.cancelled() => {
                dismiss.cancel();
                return encode(&serde_json::json!({"action": "cancel"}));
            }
            response = client.elicit(form, dismiss.clone()) => response?,
        };
        let reply = encode(&response)?;
        if asynchronous
            && let Some(prompt) = self.prompt
            && !cancel.is_cancelled()
            && response["action"] == "accept"
            && response["content"].as_object().is_some_and(|fields| {
                fields.values().any(|v| {
                    v.is_boolean()
                        || v.as_str()
                            .is_some_and(|s| !s.trim().is_empty() && s != "None of the above")
                })
            })
        {
            // Order the answer after any preceding prompt result and before the
            // adapter can react to our reply. Do not retain the user's input.
            calls.incoming(
                events,
                Event::AsyncAnswer {
                    prompt,
                    by: Instant::now() + CONTINUATION_WAIT,
                },
                0,
            );
        }
        Ok(reply)
    }
}

impl Handler {
    fn permission(&self, peer: &Peer, request: Request, cancel: CancelToken) -> BoxFuture<'static, Reply> {
        let (answer, answered) = oneshot::channel();
        let params = request.params.unwrap_or_else(RawJson::null);
        let registered = self
            .shared
            .questions
            .lock()
            .register(request.id, cancel.clone(), answer, params);
        let Some(serial) = registered else {
            return Box::pin(future::ready(Err(RpcError::with_code(
                code::INTERNAL_ERROR,
                ErrorKind::Busy,
                "too many permission requests wait for ned",
            ))));
        };
        let waiting = Waiting {
            serial,
            shared: Arc::clone(&self.shared),
            events: self.events.clone(),
            peer: peer.clone(),
            cancel,
            answered,
            settled: false,
        };
        if !self
            .shared
            .calls
            .incoming(&self.events, Event::Permission(serial), 0)
        {
            // The intake will never count this event down. Dropping `waiting` removes the question.
            self.shared.questions.lock().queued -= 1;
            return Box::pin(future::ready(Err(RpcError::new(
                ErrorKind::Cancelled,
                "the connection is closing",
            ))));
        }
        Box::pin(waiting.wait())
    }
}

/// Dropping an unanswered handler withdraws its question. Only the connection task notifies the client.
struct Waiting {
    serial: u64,
    shared: Arc<Shared>,
    events: IntakeSender<Event>,
    peer: Peer,
    cancel: CancelToken,
    /// Keep the receiver alive until withdrawal so an accepted answer always reaches the handler.
    answered: oneshot::Receiver<Answered>,
    settled: bool,
}

impl Waiting {
    async fn wait(mut self) -> Reply {
        // An answer given before the withdrawal was read wins.
        let answered = tokio::select! {
            biased;
            answered = &mut self.answered => Some(answered),
            () = self.cancel.cancelled() => None,
        };
        let answered = match answered {
            Some(answered) => {
                self.settled = true;
                // A question retired with the connection has no answer.
                answered.unwrap_or_else(|_| Err(RpcError::cancelled()))
            }
            None => self.withdraw().unwrap_or_else(|| Err(RpcError::cancelled())),
        };
        answered.and_then(|outcome| encode(&RequestPermissionResponse::new(outcome)))
    }

    fn withdraw(&mut self) -> Option<Answered> {
        self.settled = true;
        let mut questions = self.shared.questions.lock();
        let Some(question) = questions.open.get_mut(&self.serial) else {
            // The handler may have received an answer while waiting for the lock.
            return self.answered.try_recv().ok();
        };
        let unread = match question.state {
            State::Asked(..) => {
                let why = if self.peer.is_closed() {
                    Withdrawn::ConnectionLost
                } else {
                    Withdrawn::ByAgent
                };
                question.state = State::Withdrawn(why);
                let _ = self.events.push_now(Event::PermissionGone(self.serial), 0);
                false
            }
            State::Queued(_) | State::Reading => true,
            State::Withdrawn(_) => false,
        };
        if unread {
            questions.remove(self.serial);
        }
        None
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if !self.settled {
            let _ = self.withdraw();
        }
    }
}

fn encode<T: Serialize>(value: &T) -> Reply {
    RawJson::encode(value).map_err(RpcError::internal)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Initializing,
    Opening,
    Loading,
    AwaitingAuth,
    Authenticating,
    Ready,
    Closing,
}

#[derive(Debug)]
struct Turn {
    serial: u64,
    continuation: bool,
    /// Reserve the turn for cancellation but publish it only when the intake reaches `PromptSent`.
    pending: Option<PendingPrompt>,
    over: CancelToken,
    cancel_by: Option<Instant>,
}

struct FollowUp {
    /// A new prompt invalidates answers still in transit from a previous one.
    prompt: u64,
    /// Set only by an accepted answer while idle. Consumed by the first active report.
    by: Option<Instant>,
}

#[derive(Debug)]
struct PendingPrompt {
    blocks: Vec<ContentBlock>,
    label: String,
    bytes: usize,
}

enum Outgoing {
    Request {
        method: &'static str,
        params: RawJson,
        kind: CallKind,
    },
    /// The wire notification names only the session. A late cancel could stop the next turn.
    Cancel { turn: u64, note: CancelNotification },
}

struct Sending {
    cancels: Option<u64>,
    sent: BoxFuture<'static, Sent>,
}

enum Sent {
    Request(CallKind, Result<Pending, PeerError>),
    Notification(Result<(), PeerError>),
}

struct Asking {
    serial: u64,
    request: PermissionRequest,
    entry: EntryId,
}

struct Conn {
    peer: Peer,
    intake: IntakeReceiver<Event>,
    events: IntakeSender<Event>,
    commands: mpsc::Receiver<Command>,
    client: Arc<dyn AcpClient>,
    sink: BatchSink<Deltas>,
    shared: Arc<Shared>,
    config: ConnConfig,
    thread: Thread,
    phase: Phase,
    turn: Option<Turn>,
    turns: u64,
    codex: bool,
    follow_up: Option<FollowUp>,
    /// Async forms outlive a successful turn, including while their RPCs are
    /// still decoding. A stop must invalidate those requests before they appear.
    async_forms: CancelToken,
    /// A saved session has an id before it opens.
    session: Option<SessionId>,
    opening: Opening,
    /// A conflicting notification invalidates even a subsequent successful acknowledgement.
    pending_mode: Option<SessionModeId>,
    waiting: Option<(Instant, &'static str)>,
    pages: Pages,
    agent: AgentCapabilities,
    auth: Vec<AuthChoice>,
    out: Deltas,
    /// A full sink pauses intake while commands can still run.
    delivering: Option<BoxFuture<'static, Result<(), Closed>>>,
    asking: Option<Asking>,
    ended: Option<EndReason>,
    outbox: VecDeque<Outgoing>,
    sending: Option<Sending>,
    close_by: Option<Instant>,
    /// Holds prompts until the setting reply has been applied in order.
    changing: bool,
}

impl Conn {
    async fn run(mut self, exit: Option<BoxFuture<'static, Exit>>) {
        let request = InitializeRequest::new(PROTOCOL_VERSION)
            .client_capabilities(self.config.caps.to_wire())
            .client_info(self.config.client_info.clone());
        self.request(AGENT_METHOD_NAMES.initialize, &request, CallKind::Initialize);
        let watched = exit.is_some();
        let peer = self.peer.clone();
        let mut closed = pin!(async move { peer.closed().await });
        let mut exit = pin!(async move {
            match exit {
                Some(exit) => exit.await,
                None => future::pending().await,
            }
        });
        let mut close_reason = None;
        let mut exited = None;
        let mut exit_by: Option<Instant> = None;
        let reason = loop {
            self.start_sending();
            self.deliver();
            if let Some(reason) = self.ended.take() {
                break reason;
            }
            if let Some(reason) = &close_reason
                && self.drained()
            {
                if matches!(
                    reason,
                    CloseReason::TooLarge { .. } | CloseReason::Protocol(_) | CloseReason::Stalled
                ) {
                    break EndReason::Lost(reason.clone());
                }
                if exited.is_some() || !watched || exit_by.is_none() {
                    break match exited.take() {
                        Some(exit) => EndReason::Exited(exit),
                        None => EndReason::Lost(reason.clone()),
                    };
                }
            }
            let shared = &self.shared;
            let cancel_by = self.turn.as_ref().and_then(|turn| turn.cancel_by);
            let setting_by = self.setting_deadline();
            let deadline = self.waiting.map(|(at, _)| at);
            tokio::select! {
                biased;
                command = self.commands.recv() => match command {
                    Some(command) => self.on_command(command),
                    None => self.end(EndReason::Closed),
                },
                () = sleep_until(deadline), if deadline.is_some() => {
                    if let Some((_, method)) = self.waiting {
                        self.end(EndReason::Refused(format!("{method} timed out")));
                    }
                }
                () = sleep_until(self.close_by), if self.close_by.is_some() => {
                    self.shared.log.event("the agent did not answer session/close in time");
                    self.end(EndReason::Closed);
                }
                () = sleep_until(cancel_by), if cancel_by.is_some() => {
                    if let Some(turn) = &mut self.turn {
                        turn.cancel_by = None;
                        self.emit(Delta::CancelTimedOut);
                    }
                }
                () = poll_fn(|cx| {
                    shared.calls.poll_send(&mut self.sending, &self.events, &shared.log, cx)
                }) => {}
                () = poll_fn(|cx| {
                    if shared.calls.arrived(cx.waker(), &self.events) {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                }) => {}
                () = sleep_until(setting_by), if setting_by.is_some() => {
                    // The reader may have collected the reply since the timer was armed.
                    if self.setting_deadline().is_some() {
                        self.end(EndReason::SettingTimedOut);
                    }
                }
                reason = &mut closed, if close_reason.is_none() => {
                    close_reason = Some(reason);
                    exit_by = Some(Instant::now() + EXIT_WAIT);
                }
                // After process exit the reader may still have output waiting for a slow core.
                report = &mut exit, if exited.is_none() => exited = Some(report),
                () = sleep_until(exit_by), if exit_by.is_some() => exit_by = None,
                delivered = poll_fn(|cx| match &mut self.delivering {
                    Some(delivering) => delivering.as_mut().poll(cx),
                    None => Poll::Pending,
                }) => {
                    self.delivering = None;
                    if delivered.is_err() {
                        self.end(EndReason::Closed);
                    }
                }
                event = self.intake.recv(), if self.delivering.is_none() => self.on_event(event).await,
            }
        };
        self.finish(reason).await;
    }

    fn drained(&self) -> bool {
        self.delivering.is_none()
            && self.sending.is_none()
            && self.outbox.is_empty()
            && self.shared.calls.len() == 0
            && self.intake.is_empty()
    }

    fn request<P: Serialize>(&mut self, method: &'static str, params: &P, kind: CallKind) {
        if matches!(kind, CallKind::Reopen(_) | CallKind::List)
            || matches!(kind, CallKind::Initialize) && self.config.open != Open::New
        {
            self.waiting = Some((Instant::now() + OPEN_WAIT, method));
        }
        match RawJson::encode(params) {
            Ok(params) => self.outbox.push_back(Outgoing::Request { method, params, kind }),
            Err(error) => {
                let mut calls = self.shared.calls.0.lock();
                calls.answered(kind, Err(error), &self.events);
            }
        }
    }

    fn outbound_full(&self) -> bool {
        self.outbox.len() + usize::from(self.sending.is_some()) + self.shared.calls.len() >= OUTBOUND
    }

    fn start_sending(&mut self) {
        if self.sending.is_some() {
            return;
        }
        let Some(next) = self.outbox.pop_front() else {
            return;
        };
        let peer = self.peer.clone();
        self.sending = Some(match next {
            Outgoing::Request { method, params, kind } => Sending {
                cancels: None,
                sent: Box::pin(async move {
                    let never = CancelToken::never();
                    Sent::Request(kind, peer.enqueue_request(method, Some(params), &never).await)
                }),
            },
            Outgoing::Cancel { turn, note } => Sending {
                cancels: Some(turn),
                sent: Box::pin(async move {
                    Sent::Notification(peer.notify(AGENT_METHOD_NAMES.session_cancel, &note).await)
                }),
            },
        });
    }

    fn end(&mut self, reason: EndReason) {
        if self.ended.is_none() {
            self.ended = Some(reason);
        }
        self.peer.close();
    }

    /// Queue the tool call first. The core receives permission requests on a separate channel.
    fn deliver(&mut self) {
        if self.delivering.is_some() {
            return;
        }
        if !self.out.is_empty() {
            match self.sink.try_push(std::mem::take(&mut self.out)) {
                Ok(()) => {}
                Err(TryPushError::Full(out)) => {
                    let sink = self.sink.clone();
                    self.delivering = Some(Box::pin(async move { sink.push(out).await }));
                    return;
                }
                Err(TryPushError::Closed(_)) => return self.end(EndReason::Closed),
            }
        }
        if let Some(asking) = self.asking.take() {
            self.ask(asking);
        }
    }

    fn ask(&self, asking: Asking) {
        let Asking {
            serial,
            request,
            entry,
        } = asking;
        let Some(Entry::ToolCall(call)) = self.thread.entry(entry) else {
            return self.settle(serial, Err(RpcError::internal("the tool call is gone")));
        };
        if !call.status.is_open() {
            return self.settle(serial, Ok(RequestPermissionOutcome::Cancelled));
        }
        let request = Arc::new(request);
        let key = self
            .shared
            .questions
            .lock()
            .asked(serial, entry, Arc::clone(&request), call.clone());
        if let Some(key) = key {
            self.present(PermissionAsk {
                key,
                request,
                entry,
                call: call.clone(),
            });
        }
    }

    fn present(&self, ask: PermissionAsk) {
        let serial = ask.key.serial();
        if !self.tell_client(|client| client.permission(ask)) {
            // The client may have failed before showing the question.
            self.settle(serial, Err(RpcError::internal("ned could not ask the user")));
        }
    }

    fn tell_client(&self, call: impl FnOnce(&dyn AcpClient)) -> bool {
        let Err(panic) = trace::catch(|| call(&*self.client)) else {
            return true;
        };
        self.shared.log.event("ned's client panicked");
        ned_base::thread::report_contained(Role::Service, &panic);
        false
    }

    fn emit(&mut self, delta: Delta) {
        self.out.push(delta, 0);
    }

    fn thread_delta(&mut self, delta: thread::Delta, bytes: usize) {
        if let thread::Delta::CallChanged(entry, change) = &delta
            && change.status.is_some_and(|status| !status.is_open())
        {
            let keys = self.shared.questions.lock().retire_tool(*entry);
            for key in keys {
                self.tell_client(|client| client.permission_withdrawn(&key, Withdrawn::ToolEnded));
            }
        }
        self.out.push(Delta::Thread(delta), bytes);
    }

    fn thread_deltas(&mut self, deltas: Vec<thread::Delta>, bytes: usize) {
        let mut bytes = Some(bytes);
        for delta in deltas {
            self.thread_delta(delta, bytes.take().unwrap_or_default());
        }
    }

    async fn on_event(&mut self, event: Event) {
        match event {
            Event::PromptSent => self.prompt_sent(),
            Event::ModeSent(mode) => self.pending_mode = Some(mode),
            Event::Update(params) => self.on_update(params).await,
            Event::AuthStatus(params) => {
                if self.codex
                    && self
                        .config
                        .offload
                        .decode::<AuthStatusUpdateNotification>(params, &CancelToken::never())
                        .await
                        .is_ok_and(|update| update.state == AuthState::Unauthenticated)
                {
                    self.lost_follow_up("Codex signed out");
                }
            }
            Event::AsyncAnswer { prompt, by } => {
                if let Some(follow_up) = &mut self.follow_up
                    && prompt == follow_up.prompt
                    && self.turn.is_none()
                {
                    follow_up.by = Some(by);
                }
            }
            Event::Permission(serial) => self.on_permission(serial).await,
            Event::PermissionGone(serial) => self.on_permission_gone(serial),
            Event::Scope(send) => {
                if let Some(session) = &self.session {
                    let _ = send.send(RequestScope {
                        session: session.clone(),
                        turn: self.active_turn().cloned(),
                        async_forms: self.async_forms.clone(),
                        prompt: self.follow_up.as_ref().map(|follow| follow.prompt),
                    });
                }
            }
            Event::Answered(kind, answer) => {
                let raw = match answer {
                    Ok(response) => response.raw(&CancelToken::never()).await,
                    Err(error) => Err(error),
                };
                self.on_answer(kind, raw).await;
            }
        }
    }

    async fn on_answer(&mut self, kind: CallKind, answer: Result<RawJson, PeerError>) {
        if kind.is_setting() {
            self.changing = false;
        }
        self.waiting = None;
        match kind {
            CallKind::Initialize => self.on_initialized(answer),
            CallKind::NewSession => self.on_session(answer),
            CallKind::Reopen(how) => self.on_reopened(how, answer).await,
            CallKind::List => self.on_page(answer).await,
            CallKind::Authenticate => match answer {
                Ok(_) => self.open(),
                Err(PeerError::Closed(_)) => {}
                Err(error) => {
                    self.phase = Phase::AwaitingAuth;
                    self.emit(Delta::Failed(format!("the login failed: {}", message(&error))));
                }
            },
            CallKind::Prompt => self.on_prompt_answer(answer),
            CallKind::SetMode(mode) => {
                let confirmed = self.pending_mode.take().as_ref() == Some(&mode);
                let result = answer.map_err(|error| message(&error)).and_then(|raw| {
                    raw.decode::<SetSessionModeResponse>()
                        .map_err(|error| error.to_string())
                });
                match result {
                    Ok(_) if confirmed => {
                        self.emit(Delta::Mode(mode));
                        self.emit(Delta::SettingApplied);
                    }
                    Ok(_) => self.emit(Delta::Failed("the agent reported a different mode".into())),
                    Err(why) => self.emit(Delta::Failed(format!("the mode {mode} could not be set: {why}"))),
                }
            }
            CallKind::SetOption => {
                let options = answer.map_err(|error| message(&error)).and_then(|raw| {
                    raw.decode::<SetSessionConfigOptionResponse>()
                        .map_err(|error| error.to_string())
                });
                match options {
                    Ok(response) => {
                        self.emit(Delta::ConfigOptions(response.config_options));
                        self.emit(Delta::SettingApplied);
                    }
                    Err(why) => self.emit(Delta::Failed(format!("the option could not be set: {why}"))),
                }
            }
            CallKind::Close => self.end(EndReason::Closed),
        }
    }

    async fn on_update(&mut self, params: RawJson) {
        if !matches!(self.phase, Phase::Opening | Phase::Loading | Phase::Ready)
            || matches!(self.config.open, Open::List | Open::ListFrom(_))
        {
            return;
        }
        let len = params.len();
        let read = self
            .config
            .offload
            .run(len, &CancelToken::never(), move || {
                decode::session_update(params.as_bytes())
            })
            .await;
        let read = match read {
            Ok(Ok(read)) => read,
            Ok(Err(_)) => {
                self.shared.log.event("skipped an unrecognized session update");
                return;
            }
            Err(_) => return,
        };
        if self.session.is_none() {
            self.opening.bytes = self.opening.bytes.saturating_add(len);
            if self.opening.bytes > DELTA_LIMITS.max_weight {
                return self.end(EndReason::Refused("too much output before session/new".into()));
            }
            self.opening.early.push((read, len));
            return;
        }
        self.apply_update(read, len);
    }

    fn reported_mode(&mut self, mode: &SessionModeId) {
        if self.phase == Phase::Ready {
            self.pending_mode.take_if(|asked| *asked != *mode);
        } else {
            self.opening.mode = Some(mode.clone());
        }
    }

    fn apply_update(&mut self, read: decode::SessionUpdate, len: usize) {
        if self.session.as_ref() != Some(&read.session_id) {
            self.shared.log.event("skipped an update of another session");
            return;
        }
        let delta = match read.update {
            Update::Commands(commands) => Delta::Commands(commands),
            Update::Mode(mode) => {
                self.reported_mode(&mode);
                if self.phase != Phase::Ready {
                    return;
                }
                Delta::Mode(mode)
            }
            Update::ConfigOptions(options) => {
                if let Some(mode) = config_mode(&options) {
                    self.reported_mode(&mode);
                }
                if self.phase != Phase::Ready {
                    self.opening.options = Some(options);
                    return;
                }
                Delta::ConfigOptions(options)
            }
            Update::Info(info) => {
                self.codex_status(&info);
                if info.title.is_undefined() && info.updated_at.is_undefined() {
                    return;
                }
                Delta::Info(info)
            }
            Update::Usage(usage) => Delta::Usage(usage),
            Update::Unused(kind) => {
                return self
                    .shared
                    .log
                    .event(&format!("ignored an update of kind {kind}"));
            }
            update => {
                if self.phase == Phase::Loading {
                    self.opening.bytes = self.opening.bytes.saturating_add(len);
                    if self.opening.bytes > ACP_LIMITS.max_message {
                        return self.end(EndReason::Refused(
                            "session/load exceeded the replay limit".into(),
                        ));
                    }
                    let deltas = self.thread.apply(update);
                    if !deltas.is_empty()
                        && let Some((at, _)) = &mut self.waiting
                    {
                        *at = Instant::now() + OPEN_WAIT;
                    }
                    return;
                }
                let deltas = self.thread.apply(update);
                for delta in &deltas {
                    if let thread::Delta::CallChanged(entry, change) = delta {
                        let revised = self.shared.questions.lock().revise(*entry, change);
                        if let Some(ask) = revised {
                            self.present(ask);
                        }
                    }
                }
                self.thread_deltas(deltas, len);
                return;
            }
        };
        self.out.push(delta, len);
    }

    /// Codex v1 can start a new turn internally when a user answers an async
    /// question after the prompt has ended. There is no session/prompt RPC in
    /// this case. Only this turn uses threadStatus to determine when it ends.
    fn codex_status(&mut self, info: &SessionInfoUpdate) {
        let Some(codex) = info.meta.as_ref().and_then(|meta| meta.get("codex")) else {
            return;
        };
        if !self.codex || self.phase != Phase::Ready {
            return;
        }
        let status = &codex["threadStatus"];
        if codex["closed"] == true || codex["archived"] == true {
            return self.lost_follow_up("Codex closed the session");
        }
        match status["type"].as_str() {
            Some("active") if status["activeFlags"].is_array() && self.turn.is_none() && !self.changing => {
                let Some(by) = self.follow_up.as_mut().and_then(|follow| follow.by.take()) else {
                    return;
                };
                if Instant::now() >= by {
                    return;
                }
                self.turns += 1;
                self.turn = Some(Turn {
                    serial: self.turns,
                    continuation: true,
                    pending: None,
                    over: CancelToken::detached(),
                    cancel_by: None,
                });
                self.thread.begin_continuation();
                self.emit(Delta::TurnStarted {
                    label: String::new(),
                    continuation: true,
                });
            }
            Some("idle") => {
                if let Some(turn) = &self.turn
                    && turn.continuation
                {
                    let stop = if turn.over.is_cancelled() {
                        Stop::Cancelled
                    } else {
                        Stop::EndTurn
                    };
                    self.end_turn(TurnEnd::Stopped(stop));
                }
            }
            Some("notLoaded" | "systemError") => self.lost_follow_up("Codex could not continue the session"),
            _ => {}
        }
    }

    fn lost_follow_up(&mut self, reason: &str) {
        self.follow_up = None;
        self.async_forms.cancel();
        if self.turn.as_ref().is_some_and(|turn| turn.continuation) {
            self.end_turn(TurnEnd::Failed(reason.into()));
        }
    }

    /// Only a sent prompt or a confirmed continuation can admit writes and permission requests.
    fn active_turn(&self) -> Option<&CancelToken> {
        self.turn
            .as_ref()
            .filter(|turn| turn.pending.is_none() && !turn.over.is_cancelled())
            .map(|turn| &turn.over)
    }

    async fn on_permission(&mut self, serial: u64) {
        let Some(params) = self.shared.questions.lock().take_params(serial) else {
            // The agent can withdraw the request or the turn can end before the task reads it.
            return;
        };
        if self.active_turn().is_none() {
            self.shared
                .log
                .event("answered a permission request outside a running turn: cancelled");
            return self.settle(serial, Ok(RequestPermissionOutcome::Cancelled));
        }
        let len = params.len();
        let read = self
            .config
            .offload
            .run(len, &CancelToken::never(), move || {
                decode::permission_request(params.as_bytes())
            })
            .await;
        let request = match read {
            Ok(Ok(request))
                if self
                    .session
                    .as_ref()
                    .is_some_and(|session| *session != request.session_id) =>
            {
                return self.refuse_permission(serial, &RpcError::invalid_params("another session"));
            }
            Ok(Ok(request)) if request.options.is_empty() => {
                return self.settle(serial, Ok(RequestPermissionOutcome::Cancelled));
            }
            Ok(Ok(request)) => request,
            Ok(Err(skipped)) => {
                return self.refuse_permission(serial, &RpcError::invalid_params(skipped));
            }
            Err(cancelled) => return self.refuse_permission(serial, &RpcError::internal(cancelled)),
        };
        // A delayed request can carry an earlier, pending status.
        if self
            .thread
            .call(&request.tool_call.id)
            .is_some_and(|(_, call)| !call.status.is_open())
        {
            return self.settle(serial, Ok(RequestPermissionOutcome::Cancelled));
        }
        let (entry, delta) = self.thread.upsert_call(request.tool_call.clone());
        self.thread_delta(delta, len);
        self.asking = Some(Asking {
            serial,
            request,
            entry,
        });
    }

    fn refuse_permission(&self, serial: u64, error: &RpcError) {
        self.shared.log.event("refused a permission request");
        self.settle(serial, Err(error.clone()));
    }

    fn settle(&self, serial: u64, answered: Answered) {
        self.shared.questions.lock().settle(serial, answered);
    }

    fn on_permission_gone(&self, serial: u64) {
        let gone = self.shared.questions.lock().gone(serial);
        if let Some((key, why)) = gone {
            self.tell_client(|client| client.permission_withdrawn(&key, why));
        }
    }

    fn retire_questions(&self, why: Withdrawn, answer: bool) {
        let told = self.shared.questions.lock().retire(why, answer);
        for (key, why) in told {
            self.tell_client(|client| client.permission_withdrawn(&key, why));
        }
    }

    fn on_initialized(&mut self, answer: Result<RawJson, PeerError>) {
        let raw = match answer {
            Ok(raw) => raw,
            // The end of the connection says why.
            Err(PeerError::Closed(_)) => return,
            Err(error) => {
                return self.end(EndReason::Refused(format!(
                    "initialize failed: {}",
                    message(&error)
                )));
            }
        };
        let response = match decode::initialize_response(raw.as_bytes()) {
            Ok(response) => response,
            Err(error) => return self.end(EndReason::Refused(error.to_string())),
        };
        self.auth = response.auth_methods.iter().filter_map(auth_choice).collect();
        self.codex = self.config.caps.form_elicitation
            && response
                .agent_info
                .as_ref()
                .is_some_and(|info| info.name == CODEX_ADAPTER);
        self.agent = response.agent_capabilities.clone();
        self.shared.log.event("initialized");
        self.emit(Delta::Started(Box::new(Started {
            agent: response.agent_info,
            capabilities: response.agent_capabilities,
            auth: self.auth.clone(),
        })));
        self.open();
    }

    fn open(&mut self) {
        match self.config.open.clone() {
            Open::New => self.new_session(),
            Open::Saved(id) if !crate::sessions::valid_id(&id.0) => {
                self.end(EndReason::Refused("invalid saved session id".into()))
            }
            Open::Saved(id) => match Reopening::of(&self.agent) {
                Some(how) => self.reopen(how, id),
                None => self.end(EndReason::CannotReopen),
            },
            Open::List | Open::ListFrom(_)
                if self.agent.session_capabilities.list.is_none()
                    || !crate::sessions::can_reopen(&self.agent) =>
            {
                self.end(EndReason::Closed)
            }
            Open::List => self.next_page(None),
            Open::ListFrom(next) => {
                let cursor = self.pages.resume(&next);
                self.next_page(Some(cursor));
            }
        }
    }

    fn new_session(&mut self) {
        self.phase = Phase::Opening;
        self.opening = Opening::default();
        let request =
            NewSessionRequest::new(self.config.cwd.clone()).mcp_servers(self.config.mcp_servers.clone());
        self.request(AGENT_METHOD_NAMES.session_new, &request, CallKind::NewSession);
    }

    fn on_session(&mut self, answer: Result<RawJson, PeerError>) {
        let raw = match answer {
            Ok(raw) => raw,
            Err(error) => return self.not_opened(AGENT_METHOD_NAMES.session_new, error),
        };
        let response = match decode::new_session_response(raw.as_bytes()) {
            Ok(response) => response,
            Err(skipped) => return self.end(EndReason::Refused(skipped.to_string())),
        };
        if !crate::sessions::valid_id(&response.session_id.0) {
            return self.end(EndReason::Refused("invalid session id from session/new".into()));
        }
        self.shared.log.event("session created");
        self.session = Some(response.session_id.clone());
        for (update, len) in std::mem::take(&mut self.opening.early) {
            self.apply_update(update, len);
        }
        self.ready(
            response.session_id,
            response.modes,
            response.config_options,
            None,
            raw.len(),
        );
    }

    /// Set the session id before replay so updates for other sessions are ignored.
    fn reopen(&mut self, how: Reopening, id: SessionId) {
        self.opening = Opening::default();
        self.thread = Thread::new();
        self.session = Some(id.clone());
        let (cwd, servers) = (self.config.cwd.clone(), self.config.mcp_servers.clone());
        match how {
            Reopening::Load => {
                self.phase = Phase::Loading;
                let request = LoadSessionRequest::new(id, cwd).mcp_servers(servers);
                self.request(how.method(), &request, CallKind::Reopen(how));
            }
            Reopening::Resume => {
                self.phase = Phase::Opening;
                let request = ResumeSessionRequest::new(id, cwd).mcp_servers(servers);
                self.request(how.method(), &request, CallKind::Reopen(how));
            }
        }
    }

    async fn on_reopened(&mut self, how: Reopening, answer: Result<RawJson, PeerError>) {
        let Some(session_id) = self.session.clone() else {
            return;
        };
        let raw = match answer {
            Ok(raw) => raw,
            // Some agents advertise load but implement only resume.
            Err(PeerError::Remote(error))
                if how == Reopening::Load
                    && error.code == code::METHOD_NOT_FOUND
                    && Reopening::resumes(&self.agent) =>
            {
                return self.reopen(Reopening::Resume, session_id);
            }
            Err(PeerError::Remote(error))
                if error.code == RESOURCE_NOT_FOUND
                    && error.data.as_ref().and_then(|v| v["sessionId"].as_str()) == Some(&*session_id.0) =>
            {
                return self.end(EndReason::MissingSession);
            }
            Err(error) => return self.not_opened(how.method(), error),
        };
        let answer = match Reopened::decode(&raw, how.method()) {
            Ok(answer) => answer,
            Err(reason) => return self.end(reason),
        };
        let history = match how {
            Reopening::Load => {
                let Some(history) = self.history().await else {
                    return self.end(EndReason::Refused("could not prepare session/load".into()));
                };
                Some(history)
            }
            Reopening::Resume => None,
        };
        self.ready(
            session_id,
            answer.modes,
            answer.config_options,
            history,
            raw.len().saturating_add(self.opening.bytes),
        );
    }

    /// Count the replay and its reply together against the delivery limit.
    fn ready(
        &mut self,
        session_id: SessionId,
        modes: Option<SessionModeState>,
        config_options: Option<Vec<SessionConfigOption>>,
        history: Option<Mirror>,
        bytes: usize,
    ) {
        // The response is newer than replay notifications, even across the two mode formats.
        let notified = self.opening.mode.take();
        let legacy = modes.as_ref().map(|m| m.current_mode_id.clone());
        let mode = config_options
            .as_deref()
            .and_then(config_mode)
            .or_else(|| legacy.clone());
        let mode_conflict = mode
            .as_ref()
            .is_some_and(|current| legacy.iter().chain(&notified).any(|other| other != current));
        let mut ready = Ready {
            session_id,
            modes,
            config_options: config_options.or(self.opening.options.take()),
            mode_conflict,
            history,
        };
        if let Some(mode) = mode.or(notified) {
            ready.set_mode(mode);
        }
        self.phase = Phase::Ready;
        self.out.push(Delta::Ready(ready), bytes);
    }

    async fn history(&mut self) -> Option<Mirror> {
        let mut thread = std::mem::take(&mut self.thread);
        let copied = self
            .config
            .offload
            .run(self.opening.bytes, &CancelToken::never(), move || {
                thread.end_turn(&Stop::EndTurn);
                (thread.mirror(), thread)
            })
            .await;
        // The pool drops its jobs only when ned exits.
        let (history, thread) = copied.ok()?;
        self.thread = thread;
        Some(history)
    }

    /// A login request suspends opening. Any other failure ends the connection.
    fn not_opened(&mut self, method: &str, error: PeerError) {
        match error {
            PeerError::Closed(_) => {}
            PeerError::Remote(error) if error.code == AUTH_REQUIRED => {
                self.phase = Phase::AwaitingAuth;
                self.shared.log.event("the agent asks the user to log in");
                self.emit(Delta::AuthRequired {
                    message: remote_message(&error.message),
                    choices: self.auth.clone(),
                });
            }
            error => {
                let why = message(&error);
                self.end(EndReason::Refused(format!("{method} failed: {why}")));
            }
        }
    }

    fn next_page(&mut self, cursor: Option<String>) {
        self.phase = Phase::Opening;
        let request = ListSessionsRequest::new().cursor(cursor);
        self.request(AGENT_METHOD_NAMES.session_list, &request, CallKind::List);
    }

    async fn on_page(&mut self, answer: Result<RawJson, PeerError>) {
        let method = AGENT_METHOD_NAMES.session_list;
        let raw = match answer {
            Ok(raw) => raw,
            Err(error) => return self.not_opened(method, error),
        };
        let bytes = raw.len();
        let page = match self
            .config
            .offload
            .decode::<ListSessionsResponse>(raw, &CancelToken::never())
            .await
        {
            Ok(page) => page,
            Err(error) => {
                let why = format!("the answer to {method}: {error}");
                return self.end(EndReason::Refused(why));
            }
        };
        let (sessions, next) = self.pages.take(page);
        if !sessions.is_empty() {
            self.out.push(Delta::Sessions(sessions), bytes);
        }
        match next {
            Some(cursor) if self.pages.full() => {
                let next = self.pages.pause(cursor);
                self.emit(Delta::MoreSessions(next));
                self.end(EndReason::Closed);
            }
            Some(cursor) => self.next_page(Some(cursor)),
            None => self.end(EndReason::Closed),
        }
    }

    fn on_prompt_answer(&mut self, answer: Result<RawJson, PeerError>) {
        let end = match answer {
            Ok(raw) => TurnEnd::Stopped(decode::prompt_stop(raw.as_bytes())),
            Err(PeerError::Closed(_)) => return,
            Err(error) => TurnEnd::Failed(message(&error)),
        };
        self.end_turn(end);
    }

    /// Withdraw questions before reporting the turn's end.
    fn end_turn(&mut self, end: TurnEnd) {
        let Some(turn) = self.turn.take() else {
            return;
        };
        if !matches!(end, TurnEnd::Stopped(Stop::EndTurn)) {
            self.follow_up = None;
            self.async_forms.cancel();
        }
        turn.over.cancel();
        self.outbox
            .retain(|outgoing| !matches!(outgoing, Outgoing::Cancel { turn: of, .. } if *of == turn.serial));
        if self
            .sending
            .as_ref()
            .is_some_and(|sending| sending.cancels == Some(turn.serial))
        {
            self.sending = None;
        }
        if turn.pending.is_some() {
            // The core can recover the draft until it sees TurnStarted.
            if let TurnEnd::Failed(why) = end {
                self.emit(Delta::Refused(format!("the prompt could not be sent: {why}")));
            }
            return;
        }
        self.retire_questions(Withdrawn::TurnEnded, true);
        let deltas = match &end {
            TurnEnd::Stopped(stop) => self.thread.end_turn(stop),
            TurnEnd::Failed(why) => self.thread.fail_turn(why),
        };
        self.thread_deltas(deltas, 0);
        self.emit(Delta::TurnEnded(end));
    }

    fn on_command(&mut self, command: Command) {
        self.follow_up = None;
        match command {
            Command::Prompt { blocks, label } => self.prompt(blocks, label),
            Command::Cancel => self.cancel(),
            Command::Authenticate(id) => self.authenticate(id),
            Command::SetMode(mode) => {
                let Some(session) = self.begin_setting("the mode") else {
                    return;
                };
                let request = SetSessionModeRequest::new(session, mode.clone());
                self.request(
                    AGENT_METHOD_NAMES.session_set_mode,
                    &request,
                    CallKind::SetMode(mode),
                );
            }
            Command::SetOption { config_id, value } => {
                let Some(session) = self.begin_setting("an option") else {
                    return;
                };
                let request = SetSessionConfigOptionRequest::new(session, config_id, value);
                self.request(
                    AGENT_METHOD_NAMES.session_set_config_option,
                    &request,
                    CallKind::SetOption,
                );
            }
            Command::Close => self.close(),
        }
    }

    fn is_open(&self) -> bool {
        matches!(self.phase, Phase::Ready | Phase::Closing)
    }

    // A serial adapter may wait for the user's permission answer before reading a setting.
    fn idle_session(&mut self) -> Option<SessionId> {
        let why = match (self.phase, &self.session) {
            _ if self.turn.is_some() => "the agent is still working on the last prompt",
            _ if self.changing => "the agent is still changing a setting",
            (Phase::Ready, Some(session)) => return Some(session.clone()),
            (Phase::Closing, _) => "the session is closing",
            _ => "the session has not started yet",
        };
        self.emit(Delta::Refused(why.into()));
        None
    }

    fn begin_setting(&mut self, what: &str) -> Option<SessionId> {
        let session = self.idle_session()?;
        if self.outbound_full() {
            self.emit(Delta::Refused(format!(
                "{what} cannot be set now: the agent is not taking requests"
            )));
            return None;
        }
        self.changing = true;
        let wait = if self.turns == 0 && matches!(self.config.open, Open::Saved(_)) {
            OPEN_WAIT
        } else {
            SETTING_WAIT
        };
        self.shared.calls.0.lock().setting_by = Some(Instant::now() + wait);
        Some(session)
    }

    fn setting_deadline(&self) -> Option<Instant> {
        if self.changing {
            self.shared.calls.0.lock().setting_by
        } else {
            None
        }
    }

    fn prompt(&mut self, blocks: Vec<ContentBlock>, label: String) {
        let Some(session) = self.idle_session() else {
            return;
        };
        let request = PromptRequest::new(session, blocks);
        let params = match RawJson::encode(&request) {
            Ok(params) => params,
            Err(error) => return self.emit(Delta::Failed(format!("the prompt cannot be sent: {error}"))),
        };
        self.turns += 1;
        self.turn = Some(Turn {
            serial: self.turns,
            continuation: false,
            pending: Some(PendingPrompt {
                blocks: request.prompt,
                label,
                bytes: params.len(),
            }),
            over: CancelToken::detached(),
            cancel_by: None,
        });
        self.outbox.push_back(Outgoing::Request {
            method: AGENT_METHOD_NAMES.session_prompt,
            params,
            kind: CallKind::Prompt,
        });
    }

    fn prompt_sent(&mut self) {
        let Some(prompt) = self.turn.as_mut().and_then(|turn| turn.pending.take()) else {
            return;
        };
        let deltas = self.thread.begin_turn(prompt.blocks);
        self.thread_deltas(deltas, prompt.bytes);
        if self.active_turn().is_some() {
            if self.async_forms.is_cancelled() {
                self.async_forms = CancelToken::detached();
            }
            if self.codex {
                self.follow_up = Some(FollowUp {
                    prompt: self.turns,
                    by: None,
                });
            }
        }
        self.emit(Delta::TurnStarted {
            label: prompt.label,
            continuation: false,
        });
    }

    fn cancel(&mut self) {
        self.async_forms.cancel();
        match &self.turn {
            Some(turn) => {
                if turn.over.is_cancelled() && self.outbound_full() {
                    return;
                }
                if let Some(session) = &self.session {
                    self.outbox.push_back(Outgoing::Cancel {
                        turn: turn.serial,
                        note: CancelNotification::new(session.clone()),
                    });
                }
                self.shared.log.event("cancel");
                self.stop_turn();
            }
            None if !self.is_open() => self.end(EndReason::Closed),
            _ => {}
        }
    }

    /// Cancellation leaves the turn active until the agent answers the prompt.
    fn stop_turn(&mut self) {
        let Some(turn) = &mut self.turn else {
            return;
        };
        if turn.over.is_cancelled() {
            return;
        }
        turn.over.cancel();
        turn.cancel_by = Some(Instant::now() + CANCEL_WAIT);
        let started = turn.pending.is_none();
        self.retire_questions(Withdrawn::TurnCancelled, true);
        if started {
            let deltas = self.thread.cancel();
            self.thread_deltas(deltas, 0);
        }
    }

    fn authenticate(&mut self, id: AuthMethodId) {
        if self.phase != Phase::AwaitingAuth {
            return self.emit(Delta::Refused("the agent does not ask for a login now".into()));
        }
        match self.auth.iter().find(|choice| auth_id(choice) == &id) {
            Some(AuthChoice::Agent { .. }) => {
                self.phase = Phase::Authenticating;
                self.request(
                    AGENT_METHOD_NAMES.authenticate,
                    &AuthenticateRequest::new(id),
                    CallKind::Authenticate,
                );
            }
            Some(AuthChoice::Terminal { name, .. }) => {
                let why = format!("{name} logs in in a terminal, outside this connection");
                self.emit(Delta::Refused(why));
            }
            None => self.emit(Delta::Refused(format!("the agent offers no login method {id}"))),
        }
    }

    fn close(&mut self) {
        self.async_forms.cancel();
        self.waiting = None;
        let advertised = self.agent.session_capabilities.close.is_some();
        match &self.session {
            Some(session) if advertised && self.phase == Phase::Ready => {
                let request = CloseSessionRequest::new(session.clone());
                self.phase = Phase::Closing;
                self.request(AGENT_METHOD_NAMES.session_close, &request, CallKind::Close);
                // Start the timeout here in case the agent never reads the close request.
                self.close_by = Some(Instant::now() + CLOSE_WAIT);
                self.stop_turn();
            }
            _ => self.end(EndReason::Closed),
        }
    }

    async fn finish(mut self, reason: EndReason) {
        self.peer.close();
        self.retire_questions(Withdrawn::ConnectionLost, false);
        // An explicit close can overtake an enqueued prompt when the core stops reading.
        if self.turn.as_ref().is_some_and(|turn| turn.pending.is_some())
            && std::iter::from_fn(|| self.intake.try_recv()).any(|event| matches!(event, Event::PromptSent))
        {
            self.prompt_sent();
        }
        self.end_turn(TurnEnd::Failed(reason.to_string()));
        self.shared.log.ended(&reason);
        self.emit(Delta::Ended(reason));
        let Conn {
            sink,
            delivering,
            out,
            commands,
            intake,
            shared,
            ..
        } = self;
        drop((commands, intake));
        // Let the process exit without waiting for the core to accept the last deltas.
        shared.ended.send_replace(true);
        if let Some(delivering) = delivering {
            let _ = delivering.await;
        }
        let _ = sink.push(out).await;
        sink.close();
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => future::pending().await,
    }
}

fn message(error: &PeerError) -> String {
    match error {
        PeerError::Remote(error) => remote_message(&error.message),
        other => other.to_string(),
    }
}

fn remote_message(text: &str) -> String {
    let mut text = std::borrow::Cow::Borrowed(text);
    for _ in 0..2 {
        if !text.trim_start().starts_with('{') {
            break;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            break;
        };
        let Some(reason) = ["/error/message", "/message", "/error"]
            .into_iter()
            .filter_map(|path| value.pointer(path)?.as_str())
            .find(|s| !s.trim().is_empty())
        else {
            break;
        };
        text = std::borrow::Cow::Owned(reason.to_owned());
    }
    if let Some((end, _)) = text.char_indices().nth(500) {
        return format!("{}…", &text[..end]);
    }
    text.into_owned()
}

fn auth_choice(method: &AuthMethod) -> Option<AuthChoice> {
    match method {
        AuthMethod::Agent(agent) => {
            // Qwen puts terminal arguments in _meta. Never take a program from metadata.
            if let Some(meta) = &agent.meta
                && meta.get("type").and_then(serde_json::Value::as_str) == Some("terminal")
            {
                let args = serde_json::from_value::<Vec<String>>(meta.get("args")?.clone()).ok()?;
                return Some(AuthChoice::Terminal {
                    id: agent.id.clone(),
                    name: agent.name.clone(),
                    description: agent.description.clone(),
                    args,
                    append: false,
                    env: BTreeMap::new(),
                });
            }
            Some(AuthChoice::Agent {
                id: agent.id.clone(),
                name: agent.name.clone(),
                description: agent.description.clone(),
            })
        }
        AuthMethod::Terminal(terminal) => Some(AuthChoice::Terminal {
            id: terminal.id.clone(),
            name: terminal.name.clone(),
            description: terminal.description.clone(),
            args: terminal.args.clone(),
            append: true,
            env: terminal
                .env
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
        }),
        _ => None,
    }
}

fn auth_id(choice: &AuthChoice) -> &AuthMethodId {
    match choice {
        AuthChoice::Agent { id, .. } | AuthChoice::Terminal { id, .. } => id,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    use agent_client_protocol_schema::v1::{ReadTextFileResponse, WriteTextFileResponse};
    use ned_base::{BatchReader, CpuPool, PoolConfig, batch_reader};
    use ned_rpc::framing::ndjson;
    use rustc_hash::{FxHashMap, FxHashSet};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf};

    use super::*;
    use crate::thread::{Block, CallStatus, Entry};

    const PATIENCE: Duration = Duration::from_secs(10);

    #[test]
    fn reopening_accepts_null_and_skips_only_unknown_options() {
        let empty = Reopened::decode(&RawJson::null(), "session/load").expect("no settings");
        assert!(empty.modes.is_none() && empty.config_options.is_none());
        let mut reply = json!({"configOptions": [
            {"type": "slider"},
            {"type": "boolean", "id": "fast", "name": "Fast", "currentValue": false}
        ]});
        let decode =
            |value: &Value| Reopened::decode(&RawJson::encode(value).expect("reply"), "session/resume");
        assert!(decode(&json!([])).is_err());
        let result = decode(&reply).expect("one supported option");
        assert_eq!(result.config_options.expect("settings").len(), 1);
        for bad in [json!({"type": "boolean"}), json!({"type": "select"}), json!({})] {
            reply["configOptions"][0] = bad;
            assert!(decode(&reply).is_err());
        }
    }

    #[test]
    fn remote_errors_show_the_reason_and_limit_long_messages() {
        let nested = json!({"message": json!({"error": {"message": "try later"}}).to_string()});
        assert_eq!(remote_message(&nested.to_string()), "try later");
        assert_eq!(remote_message(r#"{"error":"denied"}"#), "denied");
        assert_eq!(remote_message("plain error"), "plain error");
        assert_eq!(
            remote_message(&"文".repeat(501)),
            format!("{}…", "文".repeat(500))
        );
    }

    struct Agent {
        lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
        out: WriteHalf<DuplexStream>,
    }

    impl Agent {
        async fn recv(&mut self) -> Value {
            let line = tokio::time::timeout(PATIENCE, self.lines.next_line())
                .await
                .expect("a message in time")
                .expect("the stream reads")
                .expect("a message before the end");
            serde_json::from_str(&line).expect("JSON")
        }

        async fn send(&mut self, message: &Value) {
            self.out
                .write_all(format!("{message}\n").as_bytes())
                .await
                .unwrap();
            self.out.flush().await.unwrap();
        }

        async fn request(&mut self, method: &str) -> (Value, Value) {
            let message = self.recv().await;
            assert_eq!(message["method"], method, "{message}");
            (message["id"].clone(), message["params"].clone())
        }

        async fn reply(&mut self, id: &Value, result: Value) {
            self.send(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
                .await;
        }

        async fn fail(&mut self, id: &Value, code: i64, message: &str) {
            self.send(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}))
                .await;
        }

        async fn update(&mut self, update: Value) {
            let params = json!({"sessionId": "s1", "update": update});
            self.send(&json!({"jsonrpc": "2.0", "method": "session/update", "params": params}))
                .await;
        }

        async fn ask(&mut self, id: i64, method: &str, params: Value) {
            self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
                .await;
        }

        async fn answer_to(&mut self, id: i64) -> Value {
            let message = self.recv().await;
            assert_eq!(message["id"], id, "{message}");
            message
        }

        /// Synchronize with the reader even when the connection task cannot drain the intake.
        async fn sync_reader(&mut self) {
            self.ask(99, "ned_test/unknown", json!({})).await;
            assert_eq!(self.answer_to(99).await["error"]["code"], -32601);
        }

        async fn start(&mut self, capabilities: Value) {
            self.start_as("fake", capabilities).await;
        }

        async fn start_as(&mut self, name: &str, capabilities: Value) {
            let (id, _) = self.request("initialize").await;
            let result = json!({
                "protocolVersion": 1,
                "agentInfo": {"name": name, "version": "1.0"},
                "agentCapabilities": capabilities
            });
            self.reply(&id, result).await;
            let (id, _) = self.request("session/new").await;
            self.reply(&id, json!({"sessionId": "s1"})).await;
        }
    }

    struct Form {
        request: Value,
        dismiss: CancelToken,
        answer: oneshot::Sender<Value>,
    }

    #[derive(Default)]
    struct Recorder {
        asks: Mutex<Vec<PermissionAsk>>,
        withdrawn: Mutex<Vec<(PermissionKey, Withdrawn)>>,
        form: Mutex<Option<oneshot::Sender<Form>>>,
        files: Mutex<FxHashMap<PathBuf, String>>,
        /// Blocks the connection task inside the permission callback.
        held: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        panics: AtomicBool,
    }

    impl AcpClient for Recorder {
        fn permission(&self, ask: PermissionAsk) {
            assert!(!self.panics.load(Ordering::SeqCst), "the client breaks");
            self.asks.lock().push(ask);
            let held = self.held.lock().take();
            if let Some(held) = held {
                let _ = tokio::task::block_in_place(|| held.recv_timeout(PATIENCE));
            }
        }

        fn permission_withdrawn(&self, key: &PermissionKey, why: Withdrawn) {
            assert!(!self.panics.load(Ordering::SeqCst), "the client breaks");
            self.withdrawn.lock().push((key.clone(), why));
        }

        fn elicit(
            &self,
            request: Value,
            dismiss: CancelToken,
        ) -> BoxFuture<'static, Result<Value, RpcError>> {
            let (answer, result) = oneshot::channel();
            let form = self.form.lock().take().expect("expected a form request");
            let _ = form.send(Form {
                request,
                dismiss,
                answer,
            });
            Box::pin(async move { result.await.map_err(|_| RpcError::cancelled()) })
        }

        fn read_text_file(
            &self,
            request: ReadTextFileRequest,
        ) -> BoxFuture<'static, Result<ReadTextFileResponse, RpcError>> {
            let text = self.files.lock().get(&request.path).cloned();
            Box::pin(async move {
                text.map(ReadTextFileResponse::new)
                    .ok_or_else(|| RpcError::new(ErrorKind::NotFound, "no such file"))
            })
        }

        fn write_text_file(
            &self,
            request: WriteTextFileRequest,
            _: CancelToken,
        ) -> BoxFuture<'static, Result<WriteTextFileResponse, RpcError>> {
            self.files.lock().insert(request.path, request.content);
            Box::pin(async { Ok(WriteTextFileResponse::new()) })
        }
    }

    struct Fixture {
        handle: AcpHandle,
        deltas: BatchReader<Deltas>,
        agent: Agent,
        client: Arc<Recorder>,
        seen: Vec<Delta>,
    }

    impl Fixture {
        fn new(caps: ClientCaps) -> Self {
            Self::with_buffer(caps, 1 << 20)
        }

        fn with_buffer(caps: ClientCaps, buffer: usize) -> Self {
            Self::build(caps, buffer, Offload::inline())
        }

        fn build(caps: ClientCaps, buffer: usize, offload: Offload) -> Self {
            Self::watched(caps, buffer, offload, None)
        }

        fn watched(
            caps: ClientCaps,
            buffer: usize,
            offload: Offload,
            exit: Option<BoxFuture<'static, Exit>>,
        ) -> Self {
            let (ours, theirs) = tokio::io::duplex(buffer);
            let (read, write) = tokio::io::split(ours);
            let (agent_read, agent_write) = tokio::io::split(theirs);
            let client = Arc::new(Recorder::default());
            let (sink, deltas) = batch_reader(DELTA_LIMITS);
            let config = ConnConfig::new(
                "test",
                Implementation::new("ned", "0.0.0"),
                Path::new("/work").to_path_buf(),
            )
            .with_caps(caps)
            .with_offload(offload);
            let transport = Transport {
                reader: ndjson::reader(read, &ACP_LIMITS),
                writer: ndjson::writer(write),
                log: Arc::new(TrafficLog::new()),
                exit,
            };
            let handle = start(&Handle::current(), config, transport, client.clone(), sink);
            Self {
                handle,
                deltas,
                agent: Agent {
                    lines: BufReader::new(agent_read).lines(),
                    out: agent_write,
                },
                client,
                seen: Vec::new(),
            }
        }

        async fn ready(caps: ClientCaps, capabilities: Value) -> Self {
            Self::new(caps).started(capabilities).await
        }

        async fn started(mut self, capabilities: Value) -> Self {
            self.agent.start(capabilities).await;
            self.until(|delta| matches!(delta, Delta::Ready(_))).await;
            self
        }

        /// Fill the delta stream to simulate a core that has stopped reading.
        async fn hold_back(&mut self, count: usize) {
            let chunk = "h".repeat(64 << 10);
            for _ in 0..count {
                self.agent.update(text_chunk(&chunk)).await;
            }
            self.agent.sync_reader().await;
        }

        async fn block_writer(&mut self) {
            // The agent stops reading while a file reply occupies the entire outgoing queue.
            self.client
                .files
                .lock()
                .insert("/big".into(), "x".repeat(ACP_LIMITS.queue_bytes));
            let read = json!({"sessionId": "s1", "path": "/big"});
            self.agent.ask(1, "fs/read_text_file", read).await;
            let deadline = Instant::now() + PATIENCE;
            while !self
                .handle
                .log()
                .after(0)
                .iter()
                .any(|e| e.text.starts_with("message ("))
            {
                assert!(Instant::now() < deadline, "the writer started the file reply");
                tokio::task::yield_now().await;
            }
        }

        async fn until(&mut self, test: impl Fn(&Delta) -> bool) -> Delta {
            let deadline = Instant::now() + PATIENCE;
            loop {
                if let Some(found) = self.seen.iter().position(&test) {
                    return self.seen.remove(found);
                }
                let batch = tokio::time::timeout_at(deadline, self.deltas.recv())
                    .await
                    .expect("the delta in time")
                    .expect("the delta before the end");
                self.seen.extend(batch);
            }
        }

        fn send(&self, command: Command) {
            self.handle
                .send(command)
                .expect("the connection takes the command");
        }

        async fn prompt(&mut self, text: &str) -> (Value, Value) {
            self.send(Command::Prompt {
                blocks: vec![ContentBlock::from(text)],
                label: text.into(),
            });
            self.agent.request("session/prompt").await
        }

        async fn ask_form(&mut self, id: i64, request: Value) -> Form {
            let (send, receive) = oneshot::channel();
            *self.client.form.lock() = Some(send);
            self.agent.ask(id, "elicitation/create", request.clone()).await;
            let form = tokio::time::timeout(PATIENCE, receive).await.unwrap().unwrap();
            assert_eq!(form.request, request);
            form
        }
    }

    fn text_chunk(text: &str) -> Value {
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}})
    }

    fn agent_text(deltas: &[Delta]) -> String {
        let mut agent = FxHashSet::default();
        let mut text = String::new();
        for delta in deltas {
            match delta {
                Delta::Thread(thread::Delta::Added(id, Entry::Message(message)))
                    if message.role == decode::Role::Agent =>
                {
                    agent.insert(*id);
                    for block in &message.blocks {
                        if let Block::Text(more) = block {
                            text.push_str(more);
                        }
                    }
                }
                Delta::Thread(thread::Delta::Appended { id, text: more }) if agent.contains(id) => {
                    text.push_str(more);
                }
                _ => {}
            }
        }
        text
    }

    fn caps() -> ClientCaps {
        ClientCaps {
            read_text_file: true,
            write_text_file: true,
            terminal_auth: true,
            form_elicitation: true,
            ..ClientCaps::default()
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_start_initializes_and_creates_the_session() {
        let mut fixture = Fixture::new(caps());
        let (id, params) = fixture.agent.request("initialize").await;
        assert_eq!(params["protocolVersion"], 1);
        assert_eq!(params["clientInfo"], json!({"name": "ned", "version": "0.0.0"}));
        assert_eq!(params["clientCapabilities"]["fs"]["readTextFile"], true);
        assert_eq!(params["clientCapabilities"]["terminal"], false);
        assert_eq!(params["clientCapabilities"]["auth"]["terminal"], true);
        fixture
            .agent
            .reply(
                &id,
                json!({"protocolVersion": 1, "agentInfo": {"name": "fake", "version": "2"}}),
            )
            .await;
        let (id, params) = fixture.agent.request("session/new").await;
        assert_eq!(params["cwd"], "/work");
        assert_eq!(params["mcpServers"], json!([]));
        fixture.agent.reply(&id, json!({"sessionId": "s1"})).await;
        let Delta::Started(started) = fixture.until(|delta| matches!(delta, Delta::Started(_))).await else {
            unreachable!()
        };
        assert_eq!(started.agent.map(|agent| agent.name).as_deref(), Some("fake"));
        let Delta::Ready(ready) = fixture.until(|delta| matches!(delta, Delta::Ready(_))).await else {
            unreachable!()
        };
        assert_eq!(ready.session_id, SessionId::new("s1"));
        assert!(fixture.handle.log().after(0).len() >= 4, "the traffic is logged");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn another_protocol_version_is_refused() {
        let mut fixture = Fixture::new(ClientCaps::default());
        let (id, _) = fixture.agent.request("initialize").await;
        fixture.agent.reply(&id, json!({"protocolVersion": 2})).await;
        let ended = fixture.until(|delta| matches!(delta, Delta::Ended(_))).await;
        assert_eq!(
            ended,
            Delta::Ended(EndReason::Refused(
                "the agent speaks ACP version 2; ned speaks version 1".into()
            ))
        );
        fixture.handle.ended().await;
        assert_eq!(fixture.handle.send(Command::Cancel), Err(CommandError::Ended));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_login_is_offered_then_the_session_is_created() {
        let mut fixture = Fixture::new(caps());
        let (id, _) = fixture.agent.request("initialize").await;
        let methods = json!([
            {"id": "browser", "name": "Log in with a browser"},
            {"type": "terminal", "id": "tui", "name": "Log in in a terminal", "args": ["--login", "now"]}
        ]);
        fixture
            .agent
            .reply(&id, json!({"protocolVersion": 1, "authMethods": methods}))
            .await;
        let (id, _) = fixture.agent.request("session/new").await;
        fixture.agent.fail(&id, -32000, "Authentication required").await;
        let Delta::AuthRequired {
            choices,
            message: why,
        } = fixture
            .until(|delta| matches!(delta, Delta::AuthRequired { .. }))
            .await
        else {
            unreachable!()
        };
        assert_eq!(why, "Authentication required");
        assert!(matches!(&choices[0], AuthChoice::Agent { name, .. } if name == "Log in with a browser"));
        assert!(
            matches!(&choices[1], AuthChoice::Terminal { args, .. } if *args == ["--login", "now"]),
            "the terminal method's arguments stay apart: {choices:?}"
        );
        fixture.send(Command::Authenticate(AuthMethodId::new("tui")));
        fixture.until(|delta| matches!(delta, Delta::Refused(_))).await;
        fixture.send(Command::Authenticate(AuthMethodId::new("browser")));
        let (id, params) = fixture.agent.request("authenticate").await;
        assert_eq!(params["methodId"], "browser");
        fixture.agent.reply(&id, json!({})).await;
        let (id, _) = fixture.agent.request("session/new").await;
        fixture.agent.reply(&id, json!({"sessionId": "s1"})).await;
        fixture.until(|delta| matches!(delta, Delta::Ready(_))).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_during_the_start_ends_the_connection() {
        let mut fixture = Fixture::new(ClientCaps::default());
        fixture.agent.request("initialize").await;
        fixture.send(Command::Cancel);
        let ended = fixture.until(|delta| matches!(delta, Delta::Ended(_))).await;
        assert_eq!(ended, Delta::Ended(EndReason::Closed));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_update_before_the_answer_comes_before_the_turn_ends() {
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        let (id, params) = fixture.prompt("hello").await;
        assert_eq!(params["sessionId"], "s1");
        assert_eq!(params["prompt"], json!([{"type": "text", "text": "hello"}]));
        for word in ["one ", "two ", "three"] {
            fixture.agent.update(text_chunk(word)).await;
        }
        // Force the last chunk onto the CPU pool just before the reply.
        let large = "x".repeat(200 << 10);
        fixture.agent.update(text_chunk(&large)).await;
        fixture.agent.reply(&id, json!({"stopReason": "end_turn"})).await;
        let ended = fixture.until(|delta| matches!(delta, Delta::TurnEnded(_))).await;
        assert_eq!(ended, Delta::TurnEnded(TurnEnd::Stopped(Stop::EndTurn)));
        assert_eq!(agent_text(&fixture.seen), format!("one two three{large}"));
        let started = fixture
            .seen
            .iter()
            .position(|delta| matches!(delta, Delta::TurnStarted { .. }))
            .unwrap();
        assert!(
            matches!(&fixture.seen[started - 1], Delta::Thread(thread::Delta::Added(_, Entry::Message(sent))) if sent.sent),
            "the prompt's message, then the turn's start: {:?}",
            &fixture.seen[..=started]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_prompt_still_waiting_for_queue_space_is_recoverable_on_disconnect() {
        let mut fixture = Fixture::with_buffer(caps(), 64 << 10).started(json!({})).await;
        fixture.block_writer().await;
        fixture.send(Command::Prompt {
            blocks: vec![ContentBlock::from("draft")],
            label: "draft".into(),
        });
        // The reserved turn already excludes a second command.
        fixture.send(Command::SetMode(SessionModeId::new("plan")));
        let refused = fixture.until(|delta| matches!(delta, Delta::Refused(_))).await;
        assert_eq!(
            refused,
            Delta::Refused("the agent is still working on the last prompt".into())
        );
        fixture.agent.out.shutdown().await.unwrap();
        fixture.until(|delta| matches!(delta, Delta::Ended(_))).await;
        assert!(
            fixture
                .seen
                .iter()
                .any(|delta| matches!(delta, Delta::Refused(_)))
        );
        assert!(!fixture.seen.iter().any(|delta| matches!(
            delta,
            Delta::TurnStarted { .. } | Delta::TurnEnded(_) | Delta::Thread(_)
        )));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_enqueued_prompt_is_still_delivered_if_close_overtakes_its_start() {
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        fixture.hold_back(80).await;
        fixture.prompt("go").await;
        fixture.send(Command::Close);
        tokio::time::timeout(PATIENCE, fixture.handle.ended())
            .await
            .unwrap();
        fixture.until(|delta| matches!(delta, Delta::Ended(_))).await;
        assert!(
            fixture
                .seen
                .iter()
                .any(|delta| matches!(delta, Delta::TurnStarted { label, .. } if label == "go"))
        );
        assert!(matches!(turn_ends(&fixture.seen)[..], [TurnEnd::Failed(_)]));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancel_right_after_a_prompt_reaches_the_agent_after_it() {
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        for _ in 0..20 {
            fixture.send(Command::Prompt {
                blocks: vec![ContentBlock::from("go")],
                label: "go".into(),
            });
            fixture.send(Command::Cancel);
            let (id, _) = fixture.agent.request("session/prompt").await;
            let cancel = fixture.agent.recv().await;
            assert_eq!(cancel["method"], "session/cancel");
            fixture.agent.reply(&id, json!({"stopReason": "cancelled"})).await;
            fixture.until(|delta| matches!(delta, Delta::TurnEnded(_))).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_prompt_while_one_runs_is_refused() {
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        fixture.prompt("first").await;
        fixture.send(Command::Prompt {
            blocks: vec![ContentBlock::from("second")],
            label: "second".into(),
        });
        let refused = fixture.until(|delta| matches!(delta, Delta::Refused(_))).await;
        assert_eq!(
            refused,
            Delta::Refused("the agent is still working on the last prompt".into())
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unknown_stop_reason_ends_the_turn() {
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        let (id, _) = fixture.prompt("go").await;
        fixture
            .agent
            .reply(&id, json!({"stopReason": "paused_for_lunch"}))
            .await;
        let ended = fixture.until(|delta| matches!(delta, Delta::TurnEnded(_))).await;
        assert_eq!(
            ended,
            Delta::TurnEnded(TurnEnd::Stopped(Stop::Other("paused_for_lunch".into())))
        );
    }

    fn form() -> Value {
        json!({
            "sessionId": "s1", "mode": "form", "message": "Choose a name",
            "requestedSchema": {"type": "object", "properties": {"name": {"type": "string"}}},
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forms_require_consent_a_matching_session_and_a_supported_scope() {
        let mut disabled = Fixture::ready(ClientCaps::default(), json!({})).await;
        disabled.agent.ask(1, "elicitation/create", form()).await;
        assert_eq!(disabled.agent.answer_to(1).await["error"]["code"], -32601);

        let mut fixture = Fixture::ready(caps(), json!({})).await;
        fixture.agent.ask(2, "elicitation/create", form()).await;
        assert_eq!(fixture.agent.answer_to(2).await["error"]["code"], -32800);
        fixture.prompt("go").await;
        for (key, value) in [
            ("sessionId", json!("other")),
            ("requestId", json!(3)),
            ("mode", json!("url")),
            ("message", json!("x".repeat(FORM_BYTES))),
        ] {
            let mut request = form();
            request[key] = value;
            fixture.agent.ask(3, "elicitation/create", request).await;
            assert_eq!(fixture.agent.answer_to(3).await["error"]["code"], -32602);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_the_async_form_survives_the_turn_and_can_be_answered_while_idle() {
        let mut fixture = Fixture::ready(caps(), json!({})).await;
        let (prompt, _) = fixture.prompt("go").await;
        let mut request = form();
        request["_meta"] = json!({"codex": {"delivery": "async"}});
        let ongoing = fixture.ask_form(3, request).await;
        let current = fixture.ask_form(4, form()).await;
        fixture
            .agent
            .reply(&prompt, json!({"stopReason": "end_turn"}))
            .await;
        fixture.until(|delta| matches!(delta, Delta::TurnEnded(_))).await;
        assert_eq!(
            fixture.agent.answer_to(4).await["result"],
            json!({"action": "cancel"})
        );
        assert!(current.dismiss.is_cancelled());
        assert!(!ongoing.dismiss.is_cancelled());
        let answer = json!({"action": "accept", "content": {"name": "ned"}});
        ongoing.answer.send(answer.clone()).unwrap();
        assert_eq!(fixture.agent.answer_to(3).await["result"], answer);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_aborted_turn_dismisses_async_forms_and_the_next_prompt_can_ask_again() {
        let mut fixture = Fixture::ready(caps(), json!({})).await;
        let (prompt, _) = fixture.prompt("go").await;
        let mut request = form();
        request["_meta"] = json!({"codex": {"delivery": "async"}});
        let first = fixture.ask_form(3, request.clone()).await;
        fixture
            .agent
            .reply(&prompt, json!({"stopReason":"cancelled"}))
            .await;
        fixture.until(|delta| matches!(delta, Delta::TurnEnded(_))).await;
        assert_eq!(
            fixture.agent.answer_to(3).await["result"],
            json!({"action":"cancel"})
        );
        assert!(first.dismiss.is_cancelled());

        let (prompt, _) = fixture.prompt("retry").await;
        let second = fixture.ask_form(4, request.clone()).await;
        assert!(!second.dismiss.is_cancelled());
        fixture.send(Command::Cancel);
        // The cancellation notification and the RPC reply use different tasks.
        let messages = [fixture.agent.recv().await, fixture.agent.recv().await];
        assert!(messages.iter().any(|m| m["method"] == "session/cancel"));
        assert!(
            messages
                .iter()
                .any(|m| m["id"] == 4 && m["result"]["action"] == "cancel")
        );
        assert!(second.dismiss.is_cancelled());
        fixture.agent.ask(5, "elicitation/create", request).await;
        assert_eq!(fixture.agent.answer_to(5).await["error"]["code"], -32800);
        fixture
            .agent
            .reply(&prompt, json!({"stopReason":"cancelled"}))
            .await;
        fixture.until(|delta| matches!(delta, Delta::TurnEnded(_))).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn signing_out_dismisses_an_unanswered_async_codex_form() {
        let mut fixture = Fixture::new(caps());
        fixture.agent.start_as(CODEX_ADAPTER, json!({})).await;
        fixture.until(|delta| matches!(delta, Delta::Ready(_))).await;
        let (prompt, _) = fixture.prompt("go").await;
        let mut request = form();
        request["_meta"] = json!({"codex": {"delivery": "async"}});
        let pending = fixture.ask_form(3, request).await;
        fixture
            .agent
            .reply(&prompt, json!({"stopReason":"end_turn"}))
            .await;
        fixture.until(|delta| matches!(delta, Delta::TurnEnded(_))).await;
        fixture
            .agent
            .send(&json!({
                "jsonrpc":"2.0", "method":"auth/status_update", "params":{"state":"unauthenticated"}
            }))
            .await;
        assert_eq!(
            fixture.agent.answer_to(3).await["result"],
            json!({"action":"cancel"})
        );
        assert!(pending.dismiss.is_cancelled());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_withdrawn_form_and_a_disconnected_form_are_dismissed() {
        let mut fixture = Fixture::ready(caps(), json!({})).await;
        let mut request = form();
        request["_meta"] = json!({"codex": {"delivery": "async"}});
        let first = fixture.ask_form(4, request.clone()).await;
        fixture
            .agent
            .send(&json!({
                "jsonrpc": "2.0", "method": "$/cancel_request", "params": {"requestId": 4}
            }))
            .await;
        assert_eq!(fixture.agent.answer_to(4).await["error"]["code"], -32800);
        assert!(first.dismiss.is_cancelled());
        let next = fixture.ask_form(4, request).await;
        assert!(first.answer.send(json!({"action": "decline"})).is_err());
        assert!(!next.dismiss.is_cancelled());
        fixture.send(Command::Close);
        fixture.until(|delta| matches!(delta, Delta::Ended(_))).await;
        assert!(next.dismiss.is_cancelled());
    }

    fn codex_status(kind: &str) -> Value {
        let mut status = json!({"type": kind});
        if kind == "active" {
            status["activeFlags"] = json!([]);
        }
        json!({"sessionUpdate": "session_info_update", "_meta": {"codex": {"threadStatus": status}}})
    }

    async fn answered_after_turn(name: &str, answer: Value) -> Fixture {
        let mut fixture = Fixture::new(caps());
        fixture.agent.start_as(name, json!({})).await;
        fixture.until(|delta| matches!(delta, Delta::Ready(_))).await;
        let (prompt, _) = fixture.prompt("go").await;
        let mut request = form();
        if answer["content"]["name"].is_boolean() {
            request["requestedSchema"]["properties"]["name"]["type"] = json!("boolean");
        }
        request["_meta"] = json!({"codex": {"delivery": "async"}});
        let ongoing = fixture.ask_form(3, request).await;
        fixture
            .agent
            .reply(&prompt, json!({"stopReason": "end_turn"}))
            .await;
        fixture.until(|delta| matches!(delta, Delta::TurnEnded(_))).await;
        fixture.seen.clear();
        ongoing.answer.send(answer.clone()).unwrap();
        assert_eq!(fixture.agent.answer_to(3).await["result"], answer);
        fixture
    }

    async fn cannot_act(fixture: &mut Fixture) {
        let write = json!({"sessionId": "s1", "path": "/b", "content": "new"});
        fixture.agent.ask(5, "fs/write_text_file", write).await;
        assert_eq!(fixture.agent.answer_to(5).await["error"]["code"], -32800);
        let request = permission("x", &[("yes", "allow_once")]);
        fixture.agent.ask(6, "session/request_permission", request).await;
        assert_eq!(
            fixture.agent.answer_to(6).await["result"]["outcome"]["outcome"],
            "cancelled"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_accepted_answer_can_continue_codex_once_without_a_second_prompt() {
        let answer = json!({"action":"accept", "content":{"name":"ned"}});
        let mut fixture = answered_after_turn(CODEX_ADAPTER, answer).await;
        fixture
            .agent
            .send(&json!({
                "jsonrpc":"2.0", "method":"session/update",
                "params":{"sessionId":"other", "update":codex_status("active")}
            }))
            .await;
        cannot_act(&mut fixture).await;
        fixture.agent.update(codex_status("active")).await;
        fixture.agent.update(codex_status("active")).await;
        fixture
            .until(|delta| {
                matches!(
                    delta,
                    Delta::TurnStarted {
                        continuation: true,
                        ..
                    }
                )
            })
            .await;
        let request = permission("y", &[("yes", "allow_once")]);
        fixture.agent.ask(7, "session/request_permission", request).await;
        let asks = asks(&fixture, 1).await;
        fixture
            .handle
            .answer(&asks[0].key, &PermissionOptionId::new("yes"))
            .unwrap();
        assert_eq!(
            fixture.agent.answer_to(7).await["result"]["outcome"]["optionId"],
            "yes"
        );
        fixture.agent.update(text_chunk("done")).await;
        fixture.agent.update(codex_status("idle")).await;
        assert_eq!(
            fixture.until(|delta| matches!(delta, Delta::TurnEnded(_))).await,
            Delta::TurnEnded(TurnEnd::Stopped(Stop::EndTurn))
        );
        assert_eq!(agent_text(&fixture.seen), "done");
        assert!(!fixture.seen.iter().any(|delta| matches!(delta, Delta::TurnStarted { .. })
            || matches!(delta, Delta::Thread(thread::Delta::Added(_, Entry::Message(m))) if m.role == decode::Role::User)));
        fixture.agent.update(codex_status("active")).await;
        cannot_act(&mut fixture).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_boolean_no_is_an_answer_that_can_continue_the_turn() {
        let answer = json!({"action":"accept", "content":{"name":false}});
        let mut fixture = answered_after_turn(CODEX_ADAPTER, answer).await;
        cannot_act(&mut fixture).await;
        fixture.agent.update(codex_status("active")).await;
        fixture
            .until(|delta| {
                matches!(
                    delta,
                    Delta::TurnStarted {
                        continuation: true,
                        ..
                    }
                )
            })
            .await;
        fixture.agent.update(codex_status("idle")).await;
        assert_eq!(
            fixture.until(|delta| matches!(delta, Delta::TurnEnded(_))).await,
            Delta::TurnEnded(TurnEnd::Stopped(Stop::EndTurn))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn unconfirmed_and_expired_continuations_never_admit_a_permission_or_write() {
        let answer = json!({"action":"accept", "content":{"name":"ned"}});
        for (name, reply) in [
            ("fake", answer.clone()),
            (CODEX_ADAPTER, json!({"action":"decline"})),
            (CODEX_ADAPTER, json!({"action":"cancel"})),
            (CODEX_ADAPTER, json!({"action":"accept", "content":{}})),
        ] {
            let mut fixture = answered_after_turn(name, reply).await;
            fixture.agent.update(codex_status("active")).await;
            cannot_act(&mut fixture).await;
        }
        let mut expired = answered_after_turn(CODEX_ADAPTER, answer.clone()).await;
        tokio::time::advance(CONTINUATION_WAIT).await;
        expired.agent.update(codex_status("active")).await;
        cannot_act(&mut expired).await;
        let mut cancelled = answered_after_turn(CODEX_ADAPTER, answer.clone()).await;
        cancelled.send(Command::Cancel);
        cancelled.agent.update(codex_status("active")).await;
        cannot_act(&mut cancelled).await;
        let mut logged_out = answered_after_turn(CODEX_ADAPTER, answer).await;
        logged_out
            .agent
            .send(&json!({
                "jsonrpc":"2.0", "method":"auth/status_update", "params":{"state":"unauthenticated"}
            }))
            .await;
        logged_out.agent.update(codex_status("active")).await;
        cannot_act(&mut logged_out).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_prompt_supersedes_the_answer_and_uses_its_own_stop_reason() {
        let answer = json!({"action":"accept", "content":{"name":"ned"}});
        let mut fixture = answered_after_turn(CODEX_ADAPTER, answer).await;
        let (prompt, _) = fixture.prompt("next").await;
        fixture.agent.update(codex_status("active")).await;
        fixture.agent.update(codex_status("idle")).await;
        fixture
            .agent
            .reply(&prompt, json!({"stopReason":"refusal"}))
            .await;
        assert_eq!(
            fixture.until(|delta| matches!(delta, Delta::TurnEnded(_))).await,
            Delta::TurnEnded(TurnEnd::Stopped(Stop::Refusal))
        );
        fixture.agent.update(codex_status("active")).await;
        cannot_act(&mut fixture).await;
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_a_codex_continuation_denies_further_requests_until_idle() {
        let answer = json!({"action":"accept", "content":{"name":"ned"}});
        let mut fixture = answered_after_turn(CODEX_ADAPTER, answer).await;
        fixture.agent.update(codex_status("active")).await;
        fixture
            .until(|delta| {
                matches!(
                    delta,
                    Delta::TurnStarted {
                        continuation: true,
                        ..
                    }
                )
            })
            .await;
        fixture.send(Command::Cancel);
        assert_eq!(fixture.agent.recv().await["method"], "session/cancel");
        cannot_act(&mut fixture).await;
        fixture.agent.update(codex_status("idle")).await;
        assert_eq!(
            fixture.until(|delta| matches!(delta, Delta::TurnEnded(_))).await,
            Delta::TurnEnded(TurnEnd::Stopped(Stop::Cancelled))
        );
    }

    fn permission(call: &str, options: &[(&str, &str)]) -> Value {
        let options: Vec<_> = options
            .iter()
            .map(|(id, kind)| json!({"optionId": id, "name": format!("{id} option"), "kind": kind}))
            .collect();
        json!({
            "sessionId": "s1",
            "toolCall": {"toolCallId": call, "title": format!("Edit {call}"), "status": "pending"},
            "options": options
        })
    }

    async fn asks(fixture: &Fixture, count: usize) -> Vec<PermissionAsk> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let asks = fixture.client.asks.lock().clone();
            if asks.len() >= count {
                return asks;
            }
            assert!(Instant::now() < deadline, "{count} questions in time");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn withdrawn(fixture: &Fixture, count: usize) -> Vec<(PermissionKey, Withdrawn)> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let withdrawn = fixture.client.withdrawn.lock().clone();
            if withdrawn.len() >= count {
                return withdrawn;
            }
            assert!(Instant::now() < deadline, "{count} withdrawals in time");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_late_permission_cannot_reopen_a_finished_tool() {
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        let (prompt, _) = fixture.prompt("edit").await;
        fixture.agent.update(json!({
            "sessionUpdate": "tool_call", "toolCallId": "t", "title": "Edit", "kind": "edit", "status": "completed"
        })).await;
        let request = permission("t", &[("yes", "allow_once")]);
        fixture
            .agent
            .ask(5, "session/request_permission", request.clone())
            .await;
        let answer = fixture.agent.answer_to(5).await;
        assert_eq!(answer["result"]["outcome"], json!({"outcome": "cancelled"}));
        fixture
            .agent
            .reply(&prompt, json!({"stopReason": "end_turn"}))
            .await;
        fixture.until(|delta| matches!(delta, Delta::TurnEnded(_))).await;
        assert!(fixture.client.asks.lock().is_empty());
        assert!(
            !fixture
                .seen
                .iter()
                .any(|delta| matches!(delta, Delta::Thread(thread::Delta::CallChanged(..))))
        );

        fixture.prompt("another edit").await;
        fixture.agent.ask(6, "session/request_permission", request).await;
        assert_eq!(asks(&fixture, 1).await.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn parallel_questions_are_kept_apart_by_their_request_id() {
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        fixture.prompt("edit both").await;
        let options = [("yes", "allow_once"), ("no", "reject_once")];
        fixture
            .agent
            .ask(5, "session/request_permission", permission("a", &options))
            .await;
        fixture
            .agent
            .ask(6, "session/request_permission", permission("b", &options))
            .await;
        let asks = asks(&fixture, 2).await;
        assert_eq!(asks[0].request.tool_call.id.0.as_ref(), "a");
        assert_eq!(asks[1].request.tool_call.id.0.as_ref(), "b");
        assert_eq!(
            fixture
                .handle
                .answer(&asks[1].key, &PermissionOptionId::new("maybe")),
            Err(AnswerError::NotOffered),
            "only offered options are sent"
        );
        fixture
            .handle
            .answer(&asks[1].key, &PermissionOptionId::new("no"))
            .unwrap();
        let answer = fixture.agent.answer_to(6).await;
        assert_eq!(
            answer["result"]["outcome"],
            json!({"outcome": "selected", "optionId": "no"})
        );
        fixture
            .handle
            .answer(&asks[0].key, &PermissionOptionId::new("yes"))
            .unwrap();
        let answer = fixture.agent.answer_to(5).await;
        assert_eq!(answer["result"]["outcome"]["optionId"], "yes");
        assert_eq!(
            fixture
                .handle
                .answer(&asks[0].key, &PermissionOptionId::new("yes")),
            Err(AnswerError::NotAsked)
        );
        let call = fixture
            .until(|delta| matches!(delta, Delta::Thread(thread::Delta::Added(_, Entry::ToolCall(_)))))
            .await;
        let Delta::Thread(thread::Delta::Added(entry, _)) = call else {
            unreachable!()
        };
        assert_eq!(entry, asks[0].entry, "the question names its tool call's entry");
        assert!(
            fixture.client.withdrawn.lock().is_empty(),
            "answered questions are not withdrawn"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_partial_update_after_withdrawal_keeps_the_surviving_command() {
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        fixture.prompt("check both").await;
        for (id, command) in [(5, "make install"), (6, "make lint")] {
            let mut request = permission("one", &[("yes", "allow_once")]);
            request["toolCall"]["rawInput"] = json!({"command": command});
            fixture.agent.ask(id, "session/request_permission", request).await;
        }
        let original = asks(&fixture, 2).await;
        fixture
            .agent
            .send(&json!({"jsonrpc": "2.0", "method": "$/cancel_request", "params": {"requestId": 6}}))
            .await;
        assert_eq!(fixture.agent.answer_to(6).await["error"]["code"], -32800);
        assert_eq!(
            withdrawn(&fixture, 1).await[0],
            (original[1].key.clone(), Withdrawn::ByAgent)
        );
        fixture
            .agent
            .update(json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "one", "title": "Run"
            }))
            .await;
        let revised = asks(&fixture, 3).await;
        assert!(revised[2].key.replaces(&original[0].key));
        assert_eq!(revised[2].call.title, "Run");
        assert_eq!(
            revised[2].call.raw_input,
            Some(json!({"command": "make install"}))
        );
        let yes = PermissionOptionId::new("yes");
        assert_eq!(
            fixture.handle.answer(&original[0].key, &yes),
            Err(AnswerError::NotAsked)
        );
        fixture.handle.answer(&revised[2].key, &yes).expect("still open");
        assert_eq!(
            fixture.agent.answer_to(5).await["result"]["outcome"]["optionId"],
            "yes"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_answers_open_questions_cancelled_and_late_updates_still_count() {
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        let (prompt, _) = fixture.prompt("go").await;
        fixture
            .agent
            .ask(
                9,
                "session/request_permission",
                permission("t1", &[("ok", "allow_once")]),
            )
            .await;
        asks(&fixture, 1).await;
        fixture.send(Command::Cancel);
        // The cancel notification and the answer, in either order.
        let mut cancelled = false;
        let mut answered = false;
        while !(cancelled && answered) {
            let message = fixture.agent.recv().await;
            if message["method"] == "session/cancel" {
                assert_eq!(message["params"]["sessionId"], "s1");
                cancelled = true;
            } else {
                assert_eq!(message["id"], 9);
                assert_eq!(message["result"]["outcome"], json!({"outcome": "cancelled"}));
                answered = true;
            }
        }
        assert_eq!(withdrawn(&fixture, 1).await[0].1, Withdrawn::TurnCancelled);
        let marked = fixture
            .until(|delta| {
                matches!(delta, Delta::Thread(thread::Delta::CallChanged(_, change))
                    if change.status == Some(CallStatus::Cancelled))
            })
            .await;
        assert!(matches!(marked, Delta::Thread(_)));
        fixture.agent.update(text_chunk("still talking")).await;
        fixture
            .agent
            .reply(&prompt, json!({"stopReason": "cancelled"}))
            .await;
        fixture
            .until(|delta| *delta == Delta::TurnEnded(TurnEnd::Stopped(Stop::Cancelled)))
            .await;
        assert_eq!(agent_text(&fixture.seen), "still talking");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_question_the_agent_cancels_is_withdrawn() {
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        fixture.prompt("go").await;
        fixture
            .agent
            .ask(
                4,
                "session/request_permission",
                permission("t1", &[("ok", "allow_once")]),
            )
            .await;
        let asks = asks(&fixture, 1).await;
        fixture
            .agent
            .send(&json!({"jsonrpc": "2.0", "method": "$/cancel_request", "params": {"requestId": 4}}))
            .await;
        let answer = fixture.agent.answer_to(4).await;
        assert_eq!(answer["error"]["code"], -32800);
        let withdrawn = withdrawn(&fixture, 1).await;
        assert_eq!(withdrawn[0], (asks[0].key.clone(), Withdrawn::ByAgent));
        assert_eq!(
            fixture
                .handle
                .answer(&asks[0].key, &PermissionOptionId::new("ok")),
            Err(AnswerError::NotAsked)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_advertised_methods_reach_the_client() {
        let mut fixture = Fixture::ready(caps(), json!({})).await;
        fixture
            .client
            .files
            .lock()
            .insert("/work/a.txt".into(), "text".into());
        fixture
            .agent
            .ask(
                1,
                "fs/read_text_file",
                json!({"sessionId": "s1", "path": "/work/a.txt"}),
            )
            .await;
        assert_eq!(
            fixture.agent.answer_to(1).await["result"],
            json!({"content": "text"})
        );
        fixture
            .agent
            .ask(
                2,
                "fs/read_text_file",
                json!({"sessionId": "s1", "path": "/work/none"}),
            )
            .await;
        assert_eq!(
            fixture.agent.answer_to(2).await["error"]["message"],
            "no such file"
        );
        let write = json!({"sessionId": "s1", "path": "/b", "content": "new"});
        fixture.agent.ask(7, "fs/write_text_file", write.clone()).await;
        assert!(fixture.agent.answer_to(7).await.get("error").is_some());
        fixture.prompt("write").await;
        for (id, method) in [(8, "fs/read_text_file"), (9, "fs/write_text_file")] {
            let params = json!({"sessionId": "other", "path": "/work/a.txt", "content": "other"});
            fixture.agent.ask(id, method, params).await;
            assert_eq!(fixture.agent.answer_to(id).await["error"]["code"], -32602);
        }
        fixture.agent.ask(3, "fs/write_text_file", write).await;
        assert_eq!(fixture.agent.answer_to(3).await["result"], json!({}));
        assert_eq!(
            fixture
                .client
                .files
                .lock()
                .get(Path::new("/b"))
                .map(String::as_str),
            Some("new")
        );
        for (id, method) in [(4, "terminal/create"), (5, "ned_test/unknown_thing")] {
            fixture.agent.ask(id, method, json!({})).await;
            assert_eq!(fixture.agent.answer_to(id).await["error"]["code"], -32601);
        }
        fixture
            .agent
            .send(&json!({"jsonrpc": "2.0", "method": "ned_test/unknown_note", "params": {}}))
            .await;
        fixture
            .agent
            .ask(6, "fs/read_text_file", json!({"path": 3}))
            .await;
        assert_eq!(fixture.agent.answer_to(6).await["error"]["code"], -32602);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn idle_writes_and_late_messages_cannot_join_a_prompt_that_overtakes_them() {
        let mut fixture = Fixture::ready(caps(), json!({})).await;
        let (id, _) = fixture.prompt("first").await;
        let mut chunk = text_chunk("first reply");
        chunk["messageId"] = json!("m1");
        fixture.agent.update(chunk).await;
        fixture.agent.reply(&id, json!({"stopReason": "end_turn"})).await;
        fixture.until(|delta| matches!(delta, Delta::TurnEnded(_))).await;
        fixture.hold_back(80).await;
        let mut late = text_chunk("tail");
        late["messageId"] = json!("m1");
        fixture.agent.update(late).await;
        let write = json!({"sessionId": "s1", "path": "/late", "content": "old"});
        fixture.agent.ask(1, "fs/write_text_file", write).await;
        fixture.agent.sync_reader().await;
        fixture.prompt("next").await;
        fixture
            .until(|delta| matches!(delta, Delta::TurnStarted { label, .. } if label == "next"))
            .await;
        assert_eq!(fixture.agent.answer_to(1).await["error"]["code"], -32800);
        assert!(fixture.client.files.lock().is_empty());
        assert!(
            fixture.seen.iter().any(|delta| matches!(
                delta, Delta::Thread(thread::Delta::Appended { text, .. }) if text == "tail"
            )),
            "the late chunk extends the first reply before the next prompt starts"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn files_are_not_served_unless_advertised() {
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        fixture
            .agent
            .ask(
                1,
                "fs/read_text_file",
                json!({"sessionId": "s1", "path": "/work/a.txt"}),
            )
            .await;
        assert_eq!(fixture.agent.answer_to(1).await["error"]["code"], -32601);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unknown_update_is_skipped_and_logged() {
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        let (id, _) = fixture.prompt("go").await;
        fixture.agent.update(text_chunk("before ")).await;
        fixture
            .agent
            .update(json!({"sessionUpdate": "brand_new_thing"}))
            .await;
        fixture.agent.update(text_chunk("after")).await;
        fixture.agent.reply(&id, json!({"stopReason": "end_turn"})).await;
        fixture.until(|delta| matches!(delta, Delta::TurnEnded(_))).await;
        assert_eq!(agent_text(&fixture.seen), "before after");
        let log = fixture.handle.log().after(0);
        assert!(
            log.iter().any(|entry| entry.text.starts_with("skipped")),
            "{log:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slow_core_holds_the_agent_back_and_nothing_is_lost() {
        const CHUNKS: usize = 10_000;
        // Together more than the delta stream holds.
        let words = |n: usize| format!("{n},{}", "w".repeat(1 << 10));
        let mut fixture = Fixture::with_buffer(ClientCaps::default(), 16 << 10);
        fixture.agent.start(json!({})).await;
        fixture.until(|delta| matches!(delta, Delta::Ready(_))).await;
        let (id, _) = fixture.prompt("flood").await;
        let mut out = std::mem::replace(&mut fixture.agent.out, tokio::io::split(tokio::io::duplex(1).0).1);
        let flood = tokio::spawn(async move {
            for n in 0..CHUNKS {
                let params = json!({"sessionId": "s1", "update": text_chunk(&words(n))});
                let line = format!(
                    "{}\n",
                    json!({"jsonrpc": "2.0", "method": "session/update", "params": params})
                );
                out.write_all(line.as_bytes()).await.unwrap();
            }
            let line = format!(
                "{}\n",
                json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}})
            );
            out.write_all(line.as_bytes()).await.unwrap();
            out.flush().await.unwrap();
            out
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            !flood.is_finished(),
            "with nobody reading the deltas, the agent's writes wait"
        );
        fixture.until(|delta| matches!(delta, Delta::TurnEnded(_))).await;
        flood.await.unwrap();
        let expected: String = (0..CHUNKS).map(words).collect();
        assert!(agent_text(&fixture.seen) == expected, "every chunk, in order");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lost_connection_ends_the_turn_and_withdraws_the_questions() {
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        fixture.prompt("go").await;
        fixture
            .agent
            .ask(
                3,
                "session/request_permission",
                permission("t1", &[("ok", "allow_once")]),
            )
            .await;
        asks(&fixture, 1).await;
        fixture.agent.out.shutdown().await.unwrap();
        let ended = fixture.until(|delta| matches!(delta, Delta::TurnEnded(_))).await;
        assert!(matches!(ended, Delta::TurnEnded(TurnEnd::Failed(_))), "{ended:?}");
        let ended = fixture.until(|delta| matches!(delta, Delta::Ended(_))).await;
        assert_eq!(ended, Delta::Ended(EndReason::Lost(CloseReason::Eof)));
        assert_eq!(
            fixture
                .client
                .withdrawn
                .lock()
                .clone()
                .last()
                .map(|(_, why)| *why),
            Some(Withdrawn::ConnectionLost)
        );
        assert!(fixture.deltas.recv().await.is_none(), "nothing follows the end");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn close_ends_the_session_first_when_the_agent_can() {
        let mut fixture = Fixture::ready(
            ClientCaps::default(),
            json!({"sessionCapabilities": {"close": {}}}),
        )
        .await;
        fixture.send(Command::Close);
        let (id, params) = fixture.agent.request("session/close").await;
        assert_eq!(params["sessionId"], "s1");
        fixture.agent.reply(&id, json!({})).await;
        let ended = fixture.until(|delta| matches!(delta, Delta::Ended(_))).await;
        assert_eq!(ended, Delta::Ended(EndReason::Closed));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_opening_answer_takes_precedence_but_a_conflicting_mode_needs_confirmation() {
        let mut fixture = Fixture::new(ClientCaps::default());
        let (id, _) = fixture.agent.request("initialize").await;
        fixture
            .agent
            .reply(&id, json!({"protocolVersion": 1, "agentCapabilities": {}}))
            .await;
        let (id, _) = fixture.agent.request("session/new").await;
        fixture
            .agent
            .update(json!({"sessionUpdate": "current_mode_update", "currentModeId": "code"}))
            .await;
        fixture
            .agent
            .reply(
                &id,
                json!({
                    "sessionId": "s1",
                    "modes": {
                        "currentModeId": "ask",
                        "availableModes": [{"id": "ask", "name": "Ask"}, {"id": "code", "name": "Code"}]
                    }
                }),
            )
            .await;
        let Delta::Ready(ready) = fixture.until(|delta| matches!(delta, Delta::Ready(_))).await else {
            unreachable!()
        };
        assert_eq!(
            ready.modes.expect("modes").current_mode_id,
            SessionModeId::new("ask")
        );
        assert!(ready.mode_conflict);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_session_mode_and_approval_mode_keep_their_own_values() {
        let mut fixture = Fixture::new(ClientCaps::default());
        let (id, _) = fixture.agent.request("initialize").await;
        fixture
            .agent
            .reply(&id, json!({"protocolVersion": 1, "agentCapabilities": {}}))
            .await;
        let (id, _) = fixture.agent.request("session/new").await;
        fixture
            .agent
            .reply(
                &id,
                json!({
                    "sessionId": "s1",
                    "configOptions": [
                        {"id": "approval_mode", "name": "Approval", "type": "select", "currentValue": "ask",
                         "options": [{"value": "ask", "name": "Ask"}, {"value": "auto", "name": "Auto"}]},
                        {"id": "mode", "name": "Mode", "type": "select", "currentValue": "plan",
                         "options": [{"value": "plan", "name": "Plan"}, {"value": "code", "name": "Code"}]}
                    ]
                }),
            )
            .await;
        let Delta::Ready(mut ready) = fixture.until(|delta| matches!(delta, Delta::Ready(_))).await else {
            unreachable!()
        };
        let options = ready.config_options.as_mut().unwrap();
        assert_eq!(config_mode(options), Some(SessionModeId::new("plan")));
        assert_eq!(config_mode(&options[..1]), Some(SessionModeId::new("ask")));
        options.reverse();
        ready.set_mode(SessionModeId::new("code"));
        let options = ready.config_options.as_mut().unwrap();
        assert_eq!(config_mode(options), Some(SessionModeId::new("code")));
        assert_eq!(config_mode(&options[1..]), Some(SessionModeId::new("ask")));
        options[0].id = SessionConfigId::new("session_mode");
        assert!(mode_option(options).is_none(), "two inferred modes are ambiguous");
    }

    #[test]
    fn a_declared_mode_takes_precedence_over_inferred_aliases_in_either_order() {
        let mut options: Vec<SessionConfigOption> = serde_json::from_value(json!([
            {"id": "workflow", "name": "Workflow", "type": "select", "category": "mode",
             "currentValue": "plan", "options": [{"value": "plan", "name": "Plan"}]},
            {"id": "approval_mode", "name": "Approval", "type": "select",
             "currentValue": "ask", "options": [{"value": "ask", "name": "Ask"}]}
        ]))
        .unwrap();
        for _ in 0..2 {
            assert_eq!(config_mode(&options), Some(SessionModeId::new("plan")));
            options.reverse();
        }
        options[1].category = Some(SessionConfigOptionCategory::Mode);
        assert!(
            mode_option(&options).is_none(),
            "two declared modes are ambiguous"
        );
        options[0].id = SessionConfigId::new("mode");
        options[0].category = None;
        for _ in 0..2 {
            assert_eq!(config_mode(&options), Some(SessionModeId::new("plan")));
            options.reverse();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn modes_and_options_are_set_through_the_agent() {
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        fixture.send(Command::SetMode(SessionModeId::new("plan")));
        let (id, params) = fixture.agent.request("session/set_mode").await;
        assert_eq!(params["modeId"], "plan");
        fixture.agent.reply(&id, json!({})).await;
        fixture
            .until(|delta| *delta == Delta::Mode(SessionModeId::new("plan")))
            .await;
        fixture.send(Command::SetOption {
            config_id: SessionConfigId::new("model"),
            value: SessionConfigOptionValue::value_id("fast"),
        });
        let (id, params) = fixture.agent.request("session/set_config_option").await;
        assert_eq!(
            (params["configId"].clone(), params["value"].clone()),
            (json!("model"), json!("fast"))
        );
        let options = json!({"configOptions": [{
            "id": "model", "name": "Model", "type": "select", "currentValue": "fast",
            "options": [{"value": "fast", "name": "Fast"}, {"value": "slow", "name": "Slow"}]
        }]});
        fixture.agent.reply(&id, options).await;
        let Delta::ConfigOptions(list) = fixture
            .until(|delta| matches!(delta, Delta::ConfigOptions(_)))
            .await
        else {
            unreachable!()
        };
        assert_eq!(list.len(), 1, "the answer's list replaces the old one");
        fixture.send(Command::SetMode(SessionModeId::new("nope")));
        let (id, _) = fixture.agent.request("session/set_mode").await;
        fixture.agent.fail(&id, -32602, "no such mode").await;
        let failed = fixture.until(|delta| matches!(delta, Delta::Failed(_))).await;
        assert_eq!(
            failed,
            Delta::Failed("the mode nope could not be set: no such mode".into())
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_setting_times_out_only_while_waiting_for_the_agent() {
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        fixture.hold_back(80).await;
        // A report still in the intake predates the change, even if the command runs first.
        fixture
            .agent
            .update(json!({"sessionUpdate": "current_mode_update", "currentModeId": "code"}))
            .await;
        fixture.agent.sync_reader().await;
        fixture.send(Command::SetMode(SessionModeId::new("plan")));
        let (id, _) = fixture.agent.request("session/set_mode").await;
        fixture.agent.reply(&id, json!({})).await;
        fixture.agent.update(text_chunk("after")).await;
        fixture.agent.sync_reader().await;
        tokio::time::sleep(SETTING_WAIT + Duration::from_secs(1)).await;
        assert!(!fixture.handle.is_ended());
        fixture.send(Command::Prompt {
            blocks: vec![ContentBlock::from("early")],
            label: "early".into(),
        });
        fixture.until(|delta| matches!(delta, Delta::Refused(_))).await;
        let result = fixture
            .until(|delta| matches!(delta, Delta::SettingApplied | Delta::Failed(_)))
            .await;
        assert_eq!(result, Delta::SettingApplied);

        fixture.send(Command::SetMode(SessionModeId::new("code")));
        fixture.agent.request("session/set_mode").await;
        tokio::time::sleep(SETTING_WAIT + Duration::from_secs(1)).await;
        let ended = fixture.until(|delta| matches!(delta, Delta::Ended(_))).await;
        assert_eq!(ended, Delta::Ended(EndReason::SettingTimedOut));
    }

    fn closable() -> Value {
        json!({"sessionCapabilities": {"close": {}}})
    }

    fn turn_ends(seen: &[Delta]) -> Vec<TurnEnd> {
        seen.iter()
            .filter_map(|delta| match delta {
                Delta::TurnEnded(end) => Some(end.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_question_after_the_cancel_is_answered_cancelled_without_asking() {
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        fixture.prompt("go").await;
        fixture.send(Command::Cancel);
        assert_eq!(fixture.agent.recv().await["method"], "session/cancel");
        fixture
            .agent
            .ask(
                9,
                "session/request_permission",
                permission("t1", &[("ok", "allow_once")]),
            )
            .await;
        let answer = fixture.agent.answer_to(9).await;
        assert_eq!(answer["result"]["outcome"], json!({"outcome": "cancelled"}));
        assert!(fixture.client.asks.lock().is_empty(), "nobody is asked");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_end_of_a_turn_retires_its_open_questions_first() {
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        let (prompt, _) = fixture.prompt("go").await;
        fixture
            .agent
            .ask(
                9,
                "session/request_permission",
                permission("t1", &[("ok", "allow_once")]),
            )
            .await;
        let asks = asks(&fixture, 1).await;
        fixture
            .agent
            .reply(&prompt, json!({"stopReason": "end_turn"}))
            .await;
        let answer = fixture.agent.answer_to(9).await;
        assert_eq!(answer["result"]["outcome"], json!({"outcome": "cancelled"}));
        fixture.until(|delta| matches!(delta, Delta::TurnEnded(_))).await;
        assert_eq!(
            fixture.client.withdrawn.lock().clone(),
            [(asks[0].key.clone(), Withdrawn::TurnEnded)],
            "withdrawn before the turn's end reached the core"
        );
        assert_eq!(
            fixture
                .handle
                .answer(&asks[0].key, &PermissionOptionId::new("ok")),
            Err(AnswerError::NotAsked)
        );
    }

    fn read(questions: &mut Questions) -> (u64, CancelToken, oneshot::Receiver<Answered>) {
        let cancel = CancelToken::detached();
        let (answer, answered) = oneshot::channel();
        let serial = questions
            .register(Id::Int(1), cancel.clone(), answer, RawJson::null())
            .expect("room");
        questions.take_params(serial).expect("queued");
        (serial, cancel, answered)
    }

    fn ask_user(questions: &mut Questions, serial: u64) -> Option<PermissionKey> {
        let params = permission("t1", &[("ok", "allow_once")]).to_string();
        let request = decode::permission_request(params.as_bytes()).expect("a permission");
        let (entry, delta) = Thread::new().upsert_call(request.tool_call.clone());
        let thread::Delta::Added(_, Entry::ToolCall(call)) = delta else {
            unreachable!()
        };
        questions.asked(serial, entry, Arc::new(request), call)
    }

    #[test]
    fn an_answer_after_the_agent_withdrew_the_request_is_not_taken() {
        let ok = PermissionOptionId::new("ok");
        let mut questions = Questions::default();
        let (serial, cancel, _answered) = read(&mut questions);
        assert_eq!(
            questions.answer(&PermissionKey::new(serial, Id::Int(1)), &ok),
            Err(AnswerError::NotAsked),
            "not yet asked"
        );
        let key = ask_user(&mut questions, serial).expect("open");
        cancel.cancel();
        assert_eq!(questions.answer(&key, &ok), Err(AnswerError::NotAsked));
        assert!(questions.open.contains_key(&serial), "left for its withdrawal");
        let (serial, _cancel, answered) = read(&mut questions);
        let key = ask_user(&mut questions, serial).expect("open");
        drop(answered);
        assert_eq!(
            questions.answer(&key, &ok),
            Err(AnswerError::NotAsked),
            "an answer nobody hears is not taken"
        );
        let (serial, _cancel, mut answered) = read(&mut questions);
        let key = ask_user(&mut questions, serial).expect("open");
        let mut wrong = key.clone();
        wrong.revision += 1;
        assert_eq!(questions.answer(&wrong, &ok), Err(AnswerError::NotAsked));
        assert_eq!(questions.answer(&key, &ok), Ok(()));
        assert!(matches!(
            answered.try_recv(),
            Ok(Ok(RequestPermissionOutcome::Selected(_)))
        ));
    }

    #[test]
    fn a_question_that_is_over_before_it_is_asked_is_not_asked() {
        let mut questions = Questions::default();
        let (withdrawn, cancel, _answered) = read(&mut questions);
        cancel.cancel();
        assert_eq!(ask_user(&mut questions, withdrawn), None);
        let (retired, _cancel, mut answered) = read(&mut questions);
        assert_eq!(
            questions.retire(Withdrawn::TurnCancelled, true),
            [],
            "the client heard of neither"
        );
        assert!(matches!(
            answered.try_recv(),
            Ok(Ok(RequestPermissionOutcome::Cancelled))
        ));
        assert_eq!(ask_user(&mut questions, retired), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_id_the_agent_uses_again_is_another_question() {
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        fixture.prompt("go").await;
        let options = [("ok", "allow_once")];
        fixture
            .agent
            .ask(5, "session/request_permission", permission("t1", &options))
            .await;
        asks(&fixture, 1).await;
        fixture
            .agent
            .send(&json!({"jsonrpc": "2.0", "method": "$/cancel_request", "params": {"requestId": 5}}))
            .await;
        assert_eq!(fixture.agent.answer_to(5).await["error"]["code"], -32800);
        withdrawn(&fixture, 1).await;
        fixture
            .agent
            .ask(5, "session/request_permission", permission("t2", &options))
            .await;
        let asks = asks(&fixture, 2).await;
        assert_ne!(asks[0].key, asks[1].key);
        let ok = PermissionOptionId::new("ok");
        assert_eq!(
            fixture.handle.answer(&asks[0].key, &ok),
            Err(AnswerError::NotAsked),
            "the old question's key cannot answer the new request"
        );
        fixture.handle.answer(&asks[1].key, &ok).unwrap();
        let answer = fixture.agent.answer_to(5).await;
        assert_eq!(answer["result"]["outcome"]["optionId"], "ok");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn closing_a_running_turn_ends_the_turn_first() {
        for answers in [true, false] {
            let mut fixture = Fixture::ready(ClientCaps::default(), closable()).await;
            fixture.prompt("go").await;
            fixture.send(Command::Close);
            let (id, _) = fixture.agent.request("session/close").await;
            if answers {
                fixture.agent.reply(&id, json!({})).await;
            }
            let ended = fixture.until(|delta| matches!(delta, Delta::Ended(_))).await;
            assert_eq!(ended, Delta::Ended(EndReason::Closed));
            let turns = turn_ends(&fixture.seen);
            assert!(
                matches!(turns[..], [TurnEnd::Failed(_)]),
                "once, before the end: {turns:?}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn closing_a_running_turn_retires_its_question_and_takes_its_answer() {
        let mut fixture = Fixture::ready(ClientCaps::default(), closable()).await;
        let (prompt, _) = fixture.prompt("go").await;
        fixture
            .agent
            .ask(
                9,
                "session/request_permission",
                permission("t1", &[("ok", "allow_once")]),
            )
            .await;
        let asks = asks(&fixture, 1).await;
        fixture.send(Command::Close);
        let mut close = None;
        let mut answer = None;
        while close.is_none() || answer.is_none() {
            let message = fixture.agent.recv().await;
            if message["method"] == "session/close" {
                close = Some(message["id"].clone());
            } else {
                answer = Some(message["result"]["outcome"].clone());
            }
        }
        assert_eq!(answer, Some(json!({"outcome": "cancelled"})));
        fixture
            .agent
            .reply(&prompt, json!({"stopReason": "cancelled"}))
            .await;
        fixture.agent.reply(&close.unwrap(), json!({})).await;
        fixture.until(|delta| matches!(delta, Delta::Ended(_))).await;
        assert_eq!(turn_ends(&fixture.seen), [TurnEnd::Stopped(Stop::Cancelled)]);
        assert_eq!(
            fixture.client.withdrawn.lock().clone(),
            [(asks[0].key.clone(), Withdrawn::TurnCancelled)]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_answer_right_before_the_end_of_the_output_still_ends_the_turn() {
        let pool = CpuPool::new(PoolConfig::small());
        for _ in 0..10 {
            let fixture = Fixture::build(ClientCaps::default(), 1 << 20, Offload::on(pool.clone()));
            let mut fixture = fixture.started(json!({})).await;
            let (id, _) = fixture.prompt("go").await;
            fixture.agent.update(text_chunk("last words")).await;
            // Large enough that its result is read on the CPU pool.
            let pad = "p".repeat(256 << 10);
            let result = json!({"stopReason": "end_turn", "_meta": {"pad": pad}});
            fixture.agent.reply(&id, result).await;
            fixture.agent.out.shutdown().await.unwrap();
            let ended = fixture.until(|delta| matches!(delta, Delta::TurnEnded(_))).await;
            assert_eq!(ended, Delta::TurnEnded(TurnEnd::Stopped(Stop::EndTurn)));
            assert_eq!(agent_text(&fixture.seen), "last words");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_answer_comes_before_the_updates_the_agent_sent_after_it() {
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        for round in 0..20 {
            let asked = SessionModeId::new(format!("asked-{round}"));
            let later = SessionModeId::new(format!("later-{round}"));
            fixture.send(Command::SetMode(asked.clone()));
            let (id, _) = fixture.agent.request("session/set_mode").await;
            fixture.agent.reply(&id, json!({})).await;
            fixture
                .agent
                .update(json!({"sessionUpdate": "current_mode_update", "currentModeId": later.0.as_ref()}))
                .await;
            fixture.until(|delta| *delta == Delta::Mode(later.clone())).await;
            let modes: Vec<_> = fixture
                .seen
                .iter()
                .filter_map(|delta| match delta {
                    Delta::Mode(mode) => Some(mode.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(modes, [asked], "the answer, then the update after it");
            fixture.seen.clear();
        }
    }

    #[tokio::test]
    async fn an_answer_that_arrived_is_found_without_task_budget() {
        let (ours, mut theirs) = tokio::io::duplex(4 << 10);
        let (read, write) = tokio::io::split(ours);
        let peer = Peer::start(
            &Handle::current(),
            PeerConfig::new("test", Dialect::ACP, ACP_LIMITS),
            ndjson::reader(read, &ACP_LIMITS),
            ndjson::writer(write),
            ned_rpc::Unhandled,
        );
        let never = CancelToken::never();
        let pending = peer.enqueue_request("test", None, &never).await.unwrap();
        let calls = Calls::default();
        calls.0.lock().add(CallKind::Close, pending);
        let line = format!("{}\n", json!({"jsonrpc": "2.0", "id": 1, "result": {}}));
        theirs.write_all(line.as_bytes()).await.unwrap();
        while peer.waiting() > 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let (events, mut intake) = intake::channel(Capacity::CONNECTION);
        let task = tokio::spawn(poll_fn(move |cx| {
            for _ in 0..1000 {
                let _ = pin!(tokio::task::coop::consume_budget()).poll(cx);
            }
            assert!(!tokio::task::coop::has_budget_remaining());
            Poll::Ready(calls.arrived(cx.waker(), &events))
        }));
        assert!(
            task.await.unwrap(),
            "a busy reader still puts the answer before the next message"
        );
        assert!(matches!(
            intake.try_recv(),
            Some(Event::Answered(CallKind::Close, Ok(_)))
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancel_and_a_close_do_not_wait_for_the_core_to_read() {
        let mut fixture = Fixture::ready(ClientCaps::default(), closable()).await;
        fixture.prompt("go").await;
        fixture.hold_back(80).await;
        fixture.send(Command::Cancel);
        assert_eq!(fixture.agent.recv().await["method"], "session/cancel");
        fixture.send(Command::Close);
        fixture.agent.request("session/close").await;
        tokio::time::timeout(PATIENCE, fixture.handle.ended())
            .await
            .expect("the end in time");
        let ended = fixture.until(|delta| matches!(delta, Delta::Ended(_))).await;
        assert_eq!(ended, Delta::Ended(EndReason::Closed));
        let turns = turn_ends(&fixture.seen);
        assert!(matches!(turns[..], [TurnEnd::Failed(_)]), "{turns:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_terminal_that_keeps_printing_costs_what_it_prints() {
        const UPDATES: usize = 2048;
        let data = "o".repeat(1 << 10);
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        let (id, _) = fixture.prompt("go").await;
        for _ in 0..UPDATES {
            fixture
                .agent
                .update(json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "t1",
                    "_meta": {"terminal_output": {"terminal_id": "x", "data": data}}
                }))
                .await;
        }
        fixture.agent.reply(&id, json!({"stopReason": "end_turn"})).await;
        // Let updates accumulate so the test catches repeated copies of earlier output.
        tokio::time::sleep(Duration::from_millis(500)).await;
        fixture.until(|delta| matches!(delta, Delta::TurnEnded(_))).await;
        let printed: usize = fixture
            .seen
            .iter()
            .map(|delta| match delta {
                Delta::Thread(thread::Delta::Added(_, Entry::ToolCall(call))) => call.terminal_output.len(),
                Delta::Thread(thread::Delta::CallChanged(_, change)) => {
                    change.terminal_output.as_ref().map_or(0, String::len)
                }
                _ => 0,
            })
            .sum();
        assert_eq!(printed, UPDATES * data.len());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_close_is_not_held_back_by_an_agent_that_stopped_reading() {
        let mut fixture = Fixture::with_buffer(ClientCaps::default(), 4 << 10)
            .started(closable())
            .await;
        // Exceed the peer's queue while the agent ignores its input.
        fixture.send(Command::Prompt {
            blocks: vec![ContentBlock::from("x".repeat(12 << 20))],
            label: "large".into(),
        });
        fixture
            .until(|delta| matches!(delta, Delta::TurnStarted { .. }))
            .await;
        fixture.send(Command::Close);
        let ended = fixture.until(|delta| matches!(delta, Delta::Ended(_))).await;
        assert_eq!(ended, Delta::Ended(EndReason::Closed));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancel_is_served_before_the_output_that_waits() {
        const CHUNKS: usize = 200;
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        fixture.prompt("go").await;
        let (go_on, held) = std::sync::mpsc::channel();
        *fixture.client.held.lock() = Some(held);
        fixture
            .agent
            .ask(
                9,
                "session/request_permission",
                permission("t1", &[("ok", "allow_once")]),
            )
            .await;
        asks(&fixture, 1).await;
        for n in 0..CHUNKS {
            fixture.agent.update(text_chunk(&format!("chunk {n}."))).await;
        }
        let last = format!("chunk {}.", CHUNKS - 1);
        let deadline = Instant::now() + PATIENCE;
        while fixture
            .handle
            .log()
            .after(0)
            .iter()
            .filter(|entry| entry.text == "session/update")
            .count()
            < CHUNKS
        {
            assert!(Instant::now() < deadline, "the output is read in time");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        fixture.send(Command::Cancel);
        go_on.send(()).unwrap();
        while !agent_text(&fixture.seen).ends_with(&last) {
            let batch = tokio::time::timeout(PATIENCE, fixture.deltas.recv()).await;
            fixture.seen.extend(batch.unwrap().unwrap());
        }
        let position = |test: fn(&Delta) -> bool| fixture.seen.iter().position(test);
        let cancelled = position(|delta| {
            matches!(delta, Delta::Thread(thread::Delta::CallChanged(_, change))
                if change.status == Some(CallStatus::Cancelled))
        });
        let output = position(|delta| {
            matches!(delta, Delta::Thread(thread::Delta::Added(_, Entry::Message(message)))
                if message.role == decode::Role::Agent)
        });
        assert!(
            cancelled.is_some() && cancelled < output,
            "cancelled at {cancelled:?}, output from {output:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn questions_the_agent_withdraws_cannot_pile_up_while_the_task_is_held_back() {
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        fixture.prompt("go").await;
        fixture.hold_back(80).await;
        const PAIRS: i64 = 200;
        for id in 1..=PAIRS {
            fixture
                .agent
                .ask(
                    id,
                    "session/request_permission",
                    permission("t1", &[("ok", "allow_once")]),
                )
                .await;
            fixture
                .agent
                .send(&json!({"jsonrpc": "2.0", "method": "$/cancel_request", "params": {"requestId": id}}))
                .await;
        }
        let mut busy = 0;
        for _ in 0..PAIRS {
            let answer = fixture.agent.recv().await;
            if answer["error"]["data"]["kind"] == "busy" {
                busy += 1;
            } else {
                assert_eq!(answer["error"]["code"], -32800, "{answer}");
            }
        }
        assert!(busy > 0, "the queue of questions is bounded");
        let questions = fixture.handle.shared.questions.lock();
        assert!(questions.queued <= QUEUED_QUESTIONS);
        assert_eq!(
            questions.queued_bytes, 0,
            "a withdrawn question's parameters are freed at once"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_withdrawal_still_queued_when_the_connection_ends_reaches_the_client() {
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        fixture.prompt("go").await;
        fixture
            .agent
            .ask(
                3,
                "session/request_permission",
                permission("t1", &[("ok", "allow_once")]),
            )
            .await;
        let asks = asks(&fixture, 1).await;
        fixture.hold_back(80).await;
        fixture
            .agent
            .send(&json!({"jsonrpc": "2.0", "method": "$/cancel_request", "params": {"requestId": 3}}))
            .await;
        assert_eq!(fixture.agent.answer_to(3).await["error"]["code"], -32800);
        // The core can disappear before the blocked task reads the withdrawal.
        drop(fixture.deltas);
        fixture.handle.ended().await;
        assert_eq!(
            fixture.client.withdrawn.lock().clone(),
            [(asks[0].key.clone(), Withdrawn::ByAgent)]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancel_still_waiting_when_its_turn_ends_is_dropped() {
        let mut fixture = Fixture::with_buffer(caps(), 64 << 10).started(json!({})).await;
        let (first, _) = fixture.prompt("first").await;
        fixture.block_writer().await;
        fixture.send(Command::Cancel);
        fixture
            .agent
            .reply(&first, json!({"stopReason": "end_turn"}))
            .await;
        fixture.until(|delta| matches!(delta, Delta::TurnEnded(_))).await;
        fixture.send(Command::Prompt {
            blocks: vec![ContentBlock::from("second")],
            label: "second".into(),
        });
        assert!(fixture.agent.answer_to(1).await.get("result").is_some());
        let (second, _) = fixture.agent.request("session/prompt").await;
        fixture
            .agent
            .reply(&second, json!({"stopReason": "end_turn"}))
            .await;
        let ended = fixture.until(|delta| matches!(delta, Delta::TurnEnded(_))).await;
        assert_eq!(ended, Delta::TurnEnded(TurnEnd::Stopped(Stop::EndTurn)));
        let stale = tokio::time::timeout(Duration::from_millis(300), fixture.agent.lines.next_line()).await;
        assert!(stale.is_err(), "no cancel follows: {stale:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_question_without_options_to_choose_is_cancelled() {
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        fixture.prompt("go").await;
        let mut nothing = permission("t1", &[]);
        fixture
            .agent
            .ask(4, "session/request_permission", nothing.clone())
            .await;
        assert_eq!(
            fixture.agent.answer_to(4).await["result"]["outcome"],
            json!({"outcome": "cancelled"})
        );
        nothing["options"] = json!([{"name": "no id", "kind": "allow_once"}, 7]);
        fixture.agent.ask(5, "session/request_permission", nothing).await;
        assert_eq!(
            fixture.agent.answer_to(5).await["result"]["outcome"],
            json!({"outcome": "cancelled"})
        );
        for (id, reject) in [(6, ""), (7, "yes")] {
            let params = permission("t1", &[("yes", "allow_once"), (reject, "reject_once")]);
            fixture.agent.ask(id, "session/request_permission", params).await;
            assert_eq!(fixture.agent.answer_to(id).await["error"]["code"], -32602);
        }
        assert!(fixture.client.asks.lock().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_last_output_of_a_process_that_exited_waits_for_a_slow_core() {
        let (exits, exited) = oneshot::channel();
        let exit = Box::pin(async move { exited.await.unwrap() });
        let mut fixture = Fixture::watched(ClientCaps::default(), 1 << 20, Offload::inline(), Some(exit))
            .started(json!({}))
            .await;
        let (id, _) = fixture.prompt("go").await;
        fixture.hold_back(80).await;
        // Fill the intake so the reader cannot reach EOF before the process exits.
        for n in 0..400 {
            fixture.agent.update(text_chunk(&format!("small {n}."))).await;
        }
        fixture.agent.update(text_chunk("last words")).await;
        fixture.agent.reply(&id, json!({"stopReason": "end_turn"})).await;
        fixture.agent.out.shutdown().await.unwrap();
        let exit = Exit {
            status: "exited with code 0".into(),
            stderr: Vec::new(),
        };
        exits.send(exit.clone()).unwrap();
        tokio::time::sleep(EXIT_WAIT + Duration::from_millis(500)).await;
        let ended = fixture.until(|delta| matches!(delta, Delta::TurnEnded(_))).await;
        assert_eq!(ended, Delta::TurnEnded(TurnEnd::Stopped(Stop::EndTurn)));
        assert!(agent_text(&fixture.seen).ends_with("small 399.last words"));
        let ended = fixture.until(|delta| matches!(delta, Delta::Ended(_))).await;
        assert_eq!(ended, Delta::Ended(EndReason::Exited(exit)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_end_of_the_output_does_not_wait_for_a_process_that_lives_on() {
        let exit = Box::pin(future::pending());
        let mut fixture = Fixture::watched(ClientCaps::default(), 1 << 20, Offload::inline(), Some(exit))
            .started(json!({}))
            .await;
        fixture.prompt("go").await;
        fixture.agent.out.shutdown().await.unwrap();
        let ended = fixture.until(|delta| matches!(delta, Delta::Ended(_))).await;
        assert_eq!(ended, Delta::Ended(EndReason::Lost(CloseReason::Eof)));
        let turns = turn_ends(&fixture.seen);
        assert!(matches!(turns[..], [TurnEnd::Failed(_)]), "{turns:?}");
    }

    fn incoming(capacity: Capacity) -> (Peer, DuplexStream, Handler, IntakeReceiver<Event>) {
        let (ours, theirs) = tokio::io::duplex(4 << 10);
        let (read, write) = tokio::io::split(ours);
        let peer = Peer::start(
            &Handle::current(),
            PeerConfig::new("test", Dialect::ACP, ACP_LIMITS),
            ndjson::reader(read, &ACP_LIMITS),
            ndjson::writer(write),
            ned_rpc::Unhandled,
        );
        let (events, intake) = intake::channel(capacity);
        let shared = Arc::new(Shared {
            questions: Mutex::default(),
            calls: Calls::default(),
            log: Arc::default(),
            ended: watch::Sender::new(false),
        });
        let handler = Handler {
            events,
            shared,
            caps: ClientCaps::default(),
            client: Arc::new(Recorder::default()),
        };
        (peer, theirs, handler, intake)
    }

    #[tokio::test]
    async fn a_backpressured_update_stays_ahead_of_a_new_mode_request() {
        let (peer, _theirs, handler, mut intake) = incoming(Capacity { items: 2, bytes: 32 });
        assert!(handler.events.push_now(Event::PromptSent, 10).is_ok());
        let mut reading = handler.notification(
            &peer,
            Notification {
                method: CLIENT_METHOD_NAMES.session_update.to_owned(),
                params: Some(
                    RawJson::encode(&json!({"sessionId": "s1", "update": {
                        "sessionUpdate": "current_mode_update", "currentModeId": "plan"
                    }}))
                    .unwrap(),
                ),
            },
        );
        assert!(futures_util::poll!(&mut reading).is_pending());
        assert!(
            handler
                .events
                .push_now(Event::ModeSent(SessionModeId::new("ask")), 0)
                .is_ok()
        );
        assert!(matches!(intake.try_recv(), Some(Event::PromptSent)));
        assert!(matches!(intake.try_recv(), Some(Event::Update(_))));
        assert!(matches!(intake.try_recv(), Some(Event::ModeSent(_))));
        assert!(futures_util::poll!(&mut reading).is_ready());
    }

    #[tokio::test]
    async fn a_withdrawal_counts_before_the_requests_handler_runs() {
        let (peer, _theirs, handler, mut intake) = incoming(Capacity::CONNECTION);
        let shared = Arc::clone(&handler.shared);
        let request = Request {
            id: Id::Int(4),
            method: CLIENT_METHOD_NAMES.session_request_permission.to_owned(),
            params: None,
        };
        let cancel = CancelToken::detached();
        let handling = handler.request(&peer, request, cancel.clone());
        let Some(Event::Permission(serial)) = intake.try_recv() else {
            panic!("the question is queued at once");
        };
        let ok = PermissionOptionId::new("ok");
        let key = {
            let mut questions = shared.questions.lock();
            questions.take_params(serial).expect("queued");
            ask_user(&mut questions, serial).expect("open")
        };
        let handle = AcpHandle {
            commands: mpsc::channel(1).0,
            shared,
        };
        cancel.cancel();
        assert_eq!(handle.answer(&key, &ok), Err(AnswerError::NotAsked));
        let error = handling.await.expect_err("withdrawn");
        assert_eq!(error.code, code::REQUEST_CANCELLED);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_client_that_panics_leaves_the_connection_running() {
        let mut fixture = Fixture::ready(ClientCaps::default(), json!({})).await;
        let (prompt, _) = fixture.prompt("go").await;
        let question = || permission("t1", &[("ok", "allow_once")]);
        fixture
            .agent
            .ask(1, "session/request_permission", question())
            .await;
        asks(&fixture, 1).await;
        fixture.client.panics.store(true, Ordering::SeqCst);
        fixture
            .agent
            .ask(2, "session/request_permission", question())
            .await;
        assert_eq!(
            fixture.agent.answer_to(2).await["error"]["code"],
            code::INTERNAL_ERROR,
            "a question that may not have been shown is not left open"
        );
        fixture
            .agent
            .reply(&prompt, json!({"stopReason": "end_turn"}))
            .await;
        let answer = fixture.agent.answer_to(1).await;
        assert_eq!(answer["result"]["outcome"], json!({"outcome": "cancelled"}));
        let ended = fixture.until(|delta| matches!(delta, Delta::TurnEnded(_))).await;
        assert_eq!(ended, Delta::TurnEnded(TurnEnd::Stopped(Stop::EndTurn)));
        fixture.prompt("the next turn").await;
    }

    #[test]
    fn deltas_weigh_the_bytes_they_hold() {
        let mut small = Deltas::new();
        small.push(Delta::Refused("no".into()), 0);
        let mut large = Deltas::new();
        large.push(Delta::Refused("x".repeat(1000)), 1000);
        assert!(large.weight() >= 1000);
        let weights = small.weight() + large.weight();
        small.merge(large);
        assert_eq!(small.weight(), weights);
        assert_eq!(small.len(), 2);
    }
}
