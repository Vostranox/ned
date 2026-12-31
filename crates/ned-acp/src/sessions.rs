// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `session/load` replays history before replying. `session/resume` sends no history.

use std::sync::Arc;

use agent_client_protocol_schema::v1::{
    AGENT_METHOD_NAMES, AgentCapabilities, CLIENT_METHOD_NAMES, ListSessionsResponse, ReadTextFileRequest,
    ReadTextFileResponse, SessionId, SessionInfo, WriteTextFileRequest, WriteTextFileResponse,
};
use futures_util::future::BoxFuture;
use ned_base::CancelToken;
use ned_rpc::RpcError;
use rustc_hash::FxHashSet;

use crate::client::{AcpClient, PermissionAsk, PermissionKey, Withdrawn};

/// ACP treats ids as opaque strings. Limit what ned keeps and displays.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 4096 && !id.chars().any(char::is_control)
}

pub fn local(cwd: &std::path::Path) -> bool {
    cwd.is_absolute()
        && !ned_platform::fs::ssh::is_remote(cwd)
        && cwd.to_str().is_some_and(|s| !s.chars().any(char::is_control))
}

/// Finish the page even past this limit so the next cursor skips no sessions.
const LISTED: usize = 1000;

/// An agent can send an unlimited sequence of empty pages with fresh cursors.
const PAGES: usize = 100;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Open {
    #[default]
    New,
    Saved(SessionId),
    /// List saved sessions and close the connection.
    List,
    /// Continue a previous listing, excluding the sessions and cursors already seen.
    ListFrom(Arc<Continuation>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reopening {
    Load,
    Resume,
}

impl Reopening {
    pub(crate) fn of(capabilities: &AgentCapabilities) -> Option<Self> {
        if capabilities.load_session {
            Some(Self::Load)
        } else {
            Self::resumes(capabilities).then_some(Self::Resume)
        }
    }

    pub(crate) fn resumes(capabilities: &AgentCapabilities) -> bool {
        capabilities.session_capabilities.resume.is_some()
    }

    pub(crate) fn method(self) -> &'static str {
        match self {
            Self::Load => AGENT_METHOD_NAMES.session_load,
            Self::Resume => AGENT_METHOD_NAMES.session_resume,
        }
    }
}

pub fn can_reopen(capabilities: &AgentCapabilities) -> bool {
    Reopening::of(capabilities).is_some()
}

/// Listings have no turn or file access. The connection cancels permission requests itself.
pub struct ListClient;

impl AcpClient for ListClient {
    fn permission(&self, _: PermissionAsk) {}

    fn permission_withdrawn(&self, _: &PermissionKey, _: Withdrawn) {}

    fn read_text_file(
        &self,
        _: ReadTextFileRequest,
    ) -> BoxFuture<'static, Result<ReadTextFileResponse, RpcError>> {
        Box::pin(async { Err(RpcError::method_not_found(CLIENT_METHOD_NAMES.fs_read_text_file)) })
    }

    fn write_text_file(
        &self,
        _: WriteTextFileRequest,
        _: CancelToken,
    ) -> BoxFuture<'static, Result<WriteTextFileResponse, RpcError>> {
        Box::pin(async { Err(RpcError::method_not_found(CLIENT_METHOD_NAMES.fs_write_text_file)) })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Continuation {
    cursor: String,
    pages: Pages,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Pages {
    asked: usize,
    previously_listed: usize,
    listed: FxHashSet<(SessionId, std::path::PathBuf)>,
    cursors: FxHashSet<String>,
}

impl Pages {
    pub(crate) fn pause(&mut self, cursor: String) -> Arc<Continuation> {
        Arc::new(Continuation {
            cursor,
            pages: std::mem::take(self),
        })
    }

    pub(crate) fn resume(&mut self, next: &Continuation) -> String {
        self.clone_from(&next.pages);
        self.previously_listed = self.listed.len();
        self.asked = 0;
        next.cursor.clone()
    }

    /// An empty page can still have a valid next cursor.
    pub(crate) fn take(&mut self, page: ListSessionsResponse) -> (Vec<SessionInfo>, Option<String>) {
        self.asked += 1;
        let mut sessions = page.sessions;
        sessions.retain(|session| {
            valid_id(&session.session_id.0)
                && local(&session.cwd)
                && self
                    .listed
                    .insert((session.session_id.clone(), session.cwd.clone()))
        });
        let next = page
            .next_cursor
            .filter(|cursor| self.cursors.insert(cursor.clone()));
        (sessions, next)
    }

    pub(crate) fn full(&self) -> bool {
        self.listed.len() - self.previously_listed >= LISTED || self.asked >= PAGES
    }
}

#[test]
fn a_full_continuation_skips_prior_ids_and_stops_at_its_own_cursor() {
    use serde_json::json;

    let page = |first: usize| {
        let cwd = ned_platform::test_tools::abs("/project");
        let sessions: Vec<_> = (first..=first + LISTED)
            .map(|n| json!({"sessionId": n.to_string(), "cwd": cwd}))
            .collect();
        serde_json::from_value(json!({"sessions": sessions, "nextCursor": "more"})).expect("session list")
    };
    let mut pages = Pages::default();
    let (_, next) = pages.take(page(0));
    assert!(pages.full());
    let more = pages.pause(next.expect("more"));
    let mut continuation = Pages::default();
    assert_eq!(continuation.resume(&more), "more");
    assert!(!continuation.full());
    let (sessions, next) = continuation.take(page(LISTED));
    assert_eq!(sessions.len(), LISTED);
    assert!(continuation.full());
    assert_eq!(next, None);
}
