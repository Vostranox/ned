// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The connection rejects unadvertised methods with "method not found" before they reach [`AcpClient`].

use std::fmt;
use std::sync::Arc;

use agent_client_protocol_schema::v1::{
    AuthCapabilities, BooleanConfigOptionCapabilities, ClientCapabilities, ClientSessionCapabilities,
    ElicitationCapabilities, ElicitationFormCapabilities, FileSystemCapabilities, PlanCapabilities,
    ReadTextFileRequest, ReadTextFileResponse, SessionConfigOptionsCapabilities, WriteTextFileRequest,
    WriteTextFileResponse,
};
use futures_util::future::BoxFuture;
use ned_base::CancelToken;
use ned_rpc::{Id, RpcError};
use serde_json::{Map, Value};

use crate::decode::PermissionRequest;
use crate::thread::{EntryId, ToolCall};

/// An agent can reuse a JSON-RPC id. A late answer must never reach a different request.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PermissionKey {
    serial: u64,
    request: Id,
    pub(crate) revision: u64,
}

impl PermissionKey {
    pub(crate) fn new(serial: u64, request: Id) -> Self {
        Self {
            serial,
            request,
            revision: 0,
        }
    }

    pub(crate) fn serial(&self) -> u64 {
        self.serial
    }

    /// The same pending request after its tool changed.
    pub fn replaces(&self, earlier: &Self) -> bool {
        self.serial == earlier.serial && self.revision > earlier.revision
    }
}

impl fmt::Display for PermissionKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "permission request {}", self.request)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PermissionAsk {
    pub key: PermissionKey,
    /// Options stay in the agent's order.
    pub request: Arc<PermissionRequest>,
    pub entry: EntryId,
    /// Includes tool updates through this revision of the question.
    pub call: Box<ToolCall>,
}

/// When a turn ends or is cancelled, the agent gets `cancelled` for each open question.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Withdrawn {
    /// The agent withdrew it (`$/cancel_request`).
    ByAgent,
    /// The agent finished the tool without withdrawing its permission request.
    ToolEnded,
    TurnCancelled,
    TurnEnded,
    ConnectionLost,
}

/// Codex can ask a question while continuing to work. The answer may start another turn.
pub fn async_question(request: &Value) -> bool {
    request.pointer("/_meta/codex/delivery").and_then(Value::as_str) == Some("async")
}

/// The connection task delivers permission callbacks in wire order. They must return promptly.
/// Each file or form request runs in its own task. A client panic leaves the connection running.
pub trait AcpClient: Send + Sync + 'static {
    /// A tool update replaces the pending question with a new key. A panic refuses the request.
    fn permission(&self, ask: PermissionAsk);

    /// Each question ends with either an answer or one withdrawal.
    fn permission_withdrawn(&self, key: &PermissionKey, why: Withdrawn);

    /// The agent can withdraw the form or disconnect while the user is answering.
    /// Only [async questions](async_question) survive a successful end of turn.
    /// A stop or failure dismisses both kinds of question.
    fn elicit(&self, _request: Value, _cancel: CancelToken) -> BoxFuture<'static, Result<Value, RpcError>> {
        Box::pin(async { Err(RpcError::method_not_found("elicitation/create")) })
    }

    fn read_text_file(
        &self,
        request: ReadTextFileRequest,
    ) -> BoxFuture<'static, Result<ReadTextFileResponse, RpcError>>;

    /// `over` is cancelled when the turn stops or ends.
    fn write_text_file(
        &self,
        request: WriteTextFileRequest,
        over: CancelToken,
    ) -> BoxFuture<'static, Result<WriteTextFileResponse, RpcError>>;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ClientCaps {
    pub read_text_file: bool,
    pub write_text_file: bool,
    /// Advertising terminal login does not let the agent run terminal commands.
    pub terminal_auth: bool,
    pub plan: bool,
    pub boolean_options: bool,
    /// Accept session forms only. Opening a URL is a separate capability.
    pub form_elicitation: bool,
    /// Some agents include terminal output in tool call `_meta`.
    pub terminal_output: bool,
}

impl ClientCaps {
    pub fn to_wire(&self) -> ClientCapabilities {
        let mut wire = ClientCapabilities::new()
            .fs(FileSystemCapabilities::new()
                .read_text_file(self.read_text_file)
                .write_text_file(self.write_text_file))
            .terminal(false)
            .auth(AuthCapabilities::new().terminal(self.terminal_auth));
        if self.plan {
            wire = wire.plan(PlanCapabilities::new());
        }
        if self.boolean_options {
            wire = wire.session(ClientSessionCapabilities::new().config_options(
                SessionConfigOptionsCapabilities::new().boolean(BooleanConfigOptionCapabilities::new()),
            ));
        }
        if self.form_elicitation {
            wire = wire.elicitation(ElicitationCapabilities::new().form(ElicitationFormCapabilities::new()));
        }
        if self.terminal_output {
            let mut meta = Map::new();
            meta.insert("terminal_output".into(), Value::Bool(true));
            wire = wire.meta(meta);
        }
        wire
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn nothing_is_advertised_by_default() {
        let wire = serde_json::to_value(ClientCaps::default().to_wire()).unwrap();
        assert_eq!(
            wire,
            json!({
                "fs": {"readTextFile": false, "writeTextFile": false},
                "terminal": false,
                "auth": {"terminal": false}
            })
        );
    }

    #[test]
    fn every_capability_reaches_the_wire() {
        let caps = ClientCaps {
            read_text_file: true,
            write_text_file: true,
            terminal_auth: true,
            plan: true,
            boolean_options: true,
            form_elicitation: true,
            terminal_output: true,
        };
        let wire = serde_json::to_value(caps.to_wire()).unwrap();
        assert_eq!(wire["fs"], json!({"readTextFile": true, "writeTextFile": true}));
        assert_eq!(
            wire["terminal"],
            json!(false),
            "ned runs no terminals for the agent"
        );
        assert_eq!(wire["auth"], json!({"terminal": true}));
        assert_eq!(wire["plan"], json!({}));
        assert_eq!(wire["session"], json!({"configOptions": {"boolean": {}}}));
        assert_eq!(wire["elicitation"], json!({"form": {}}));
        assert_eq!(wire["_meta"], json!({"terminal_output": true}));
        assert!(wire["session"].get("notices").is_none());
    }

    #[test]
    fn a_key_names_its_request_and_is_its_own() {
        assert_eq!(
            PermissionKey::new(1, Id::Int(7)).to_string(),
            "permission request 7"
        );
        assert_eq!(
            PermissionKey::new(2, Id::from("p")).to_string(),
            "permission request \"p\""
        );
        assert_ne!(
            PermissionKey::new(1, Id::Int(7)),
            PermissionKey::new(3, Id::Int(7)),
            "a request id the agent uses again is another question"
        );
    }
}
