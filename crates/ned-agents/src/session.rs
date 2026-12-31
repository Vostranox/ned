// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Agent sessions. Process exit takes precedence. A visible blocker can override a non-blocking
//! report from the client, registry or hooks if the screen reading is at least as recent.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use ned_base::{BufferId, SessionId};
use ned_core::registry::{RegisterError, Registrar};
use ned_git::checkpoint::CheckpointRef;

#[derive(Clone, Copy, Debug, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WaitFor {
    Permission,
    Input,
}

impl WaitFor {
    pub(crate) fn reported(state: AgentState, value: Option<&str>) -> Result<Self, &'static str> {
        match (state, value) {
            (_, None) | (AgentState::Blocked, Some("input")) => Ok(Self::Input),
            (AgentState::Blocked, Some("permission")) => Ok(Self::Permission),
            (AgentState::Blocked, Some(_)) => Err("wait_for must be permission or input"),
            _ => Err("wait_for requires a blocked state"),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Input => "input",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AgentState {
    #[default]
    Unknown,
    Idle,
    Working,
    Blocked,
    Error,
    Done,
}

impl AgentState {
    /// Higher ranks come first.
    pub fn attention(self) -> u8 {
        match self {
            AgentState::Blocked => 5,
            AgentState::Error => 4,
            AgentState::Done => 3,
            AgentState::Working => 2,
            AgentState::Idle => 1,
            AgentState::Unknown => 0,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            AgentState::Unknown => "unknown",
            AgentState::Idle => "idle",
            AgentState::Working => "working",
            AgentState::Blocked => "blocked",
            AgentState::Done => "done",
            AgentState::Error => "error",
        }
    }

    pub fn parse(name: &str) -> Option<AgentState> {
        [
            AgentState::Unknown,
            AgentState::Idle,
            AgentState::Working,
            AgentState::Blocked,
            AgentState::Done,
            AgentState::Error,
        ]
        .into_iter()
        .find(|state| state.name() == name)
    }

    pub fn wants_attention(self) -> bool {
        matches!(self, AgentState::Blocked | AgentState::Done | AgentState::Error)
    }
}

impl StateSource {
    pub fn name(self) -> &'static str {
        match self {
            StateSource::Screen => "screen",
            StateSource::Hooks => "hooks",
            StateSource::Registry => "registry",
            StateSource::Acp => "acp",
            StateSource::Process => "process",
        }
    }

    pub fn parse(name: &str) -> Option<StateSource> {
        [
            StateSource::Screen,
            StateSource::Hooks,
            StateSource::Registry,
            StateSource::Acp,
            StateSource::Process,
        ]
        .into_iter()
        .find(|source| source.name() == name)
    }
}

impl Surface {
    pub fn buffer(self) -> Option<BufferId> {
        match self {
            Surface::Terminal(b) | Surface::Acp(b) => Some(b),
            Surface::External => None,
        }
    }
}

impl AgentSession {
    /// Only terminal and external sessions share their IDs with CLI hooks and Git refs.
    /// Separate adapter processes can issue the same ACP session ID in one worktree.
    pub(crate) fn cli_session_id(&self) -> Option<&Arc<str>> {
        self.native_id
            .as_ref()
            .filter(|_| !matches!(self.surface, Surface::Acp(_)))
    }

    /// An interrupted ACP turn is settled for waiters, but has no success mark.
    pub(crate) fn stop_reason(&self) -> Option<&str> {
        self.reason
            .as_deref()
            .filter(|_| self.state == AgentState::Done && self.source == Some(StateSource::Acp))
    }

    pub(crate) fn indicator(&self) -> AgentState {
        if self.stop_reason().is_some() {
            AgentState::Idle
        } else {
            self.state
        }
    }

    pub(crate) fn attention_buffer(&self, ed: &ned_core::Editor) -> Option<BufferId> {
        if let Some(crate::acp::session::Phase::LoginTerminal(b)) =
            crate::hub::acp_ref(ed, self.id).map(|link| link.phase)
        {
            return Some(b);
        }
        self.surface.buffer()
    }

    /// During the kill event the buffer is gone but its last name is still available.
    pub fn name(&self, ed: &ned_core::Editor) -> String {
        if let Some(id) = self.surface.buffer()
            && let Some(name) = ed
                .buffers
                .get(id)
                .map(|b| &**b.name())
                .or_else(|| ned_core::event::bus::killed_name(ed, id))
        {
            return name.to_owned();
        }
        if let Some(name) = &self.external_name {
            return name.to_string();
        }
        self.project.as_deref().map_or_else(
            || self.kind.to_string(),
            |dir| format!("{}/{}", ned_core::project::root::display_name(ed, dir), self.kind),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Surface {
    Terminal(BufferId),
    Acp(BufferId),
    External,
}

/// The source of a session's state, highest precedence last.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StateSource {
    Screen,
    Hooks,
    Registry,
    Acp,
    Process,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumeSpec {
    pub argv: Vec<OsString>,
    pub cwd: PathBuf,
}

#[derive(Clone, Debug)]
pub struct AgentSession {
    pub id: SessionId,
    pub kind: Arc<str>,
    pub surface: Surface,
    /// Only outside ned, where no buffer owns the name.
    pub(crate) external_name: Option<Arc<str>>,
    pub project: Option<PathBuf>,
    pub native_id: Option<Arc<str>>,
    pub resume: Option<ResumeSpec>,
    pub state: AgentState,
    pub wait_for: Option<WaitFor>,
    /// Why the source chose this state. `agent.explain` reads the current screen instead.
    pub reason: Option<Arc<str>>,
    pub source: Option<StateSource>,
    /// The reported process start time, or the time ned first observed the session.
    pub(crate) started_at: std::time::SystemTime,
    /// The registration sequence breaks ties when starts have the same timestamp.
    pub(crate) created: u64,
    /// When this state or request began.
    pub since: Instant,
    /// Whether the user has seen it since its last request or result.
    pub seen: bool,
    /// Zero until the first observed turn.
    pub turn: u64,
    /// Monotonic number of its latest request for user input.
    pub request: u64,
    /// Native identity of the current request, when supplied by its source.
    pub(crate) request_id: Option<Arc<str>>,
    /// Unique, most recently taken last.
    pub checkpoints: Vec<CheckpointRef>,
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
