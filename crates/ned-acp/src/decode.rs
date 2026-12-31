// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The schema rejects unknown enum values and silently drops unreadable list items.
//! Decode each item separately so a new content type cannot hide the rest of a message.

use std::collections::BTreeSet;
use std::fmt;
use std::path::PathBuf;

use agent_client_protocol_schema::v1::{
    AvailableCommand, AvailableCommandsUpdate, ConfigOptionUpdate, ContentBlock, CurrentModeUpdate,
    InitializeResponse, MessageId, NewSessionResponse, PermissionOptionId, PermissionOptionKind,
    PlanEntryPriority, PlanEntryStatus, PlanId, SessionConfigOption, SessionId, SessionInfoUpdate,
    SessionModeId, StopReason, ToolCallContent, ToolCallId, ToolCallLocation, ToolCallStatus, ToolKind,
    UsageUpdate,
};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::limits::PROTOCOL_VERSION;

#[derive(Clone, Debug, PartialEq)]
pub enum Item<T> {
    Known(T),
    /// Keep the wire type so the user can see which content is missing.
    Unsupported(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    /// The user (an echo of the prompt, or a replayed message).
    User,
    Agent,
    Thought,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Chunk {
    pub message_id: Option<MessageId>,
    pub content: Item<ContentBlock>,
}

/// Absent fields and unknown kinds or statuses leave the previous value intact.
/// Content and location lists replace the entire list when present.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCallPatch {
    pub id: ToolCallId,
    pub title: Option<String>,
    pub name: Option<String>,
    pub kind: Option<ToolKind>,
    pub status: Option<ToolCallStatus>,
    pub content: Option<Vec<Item<ToolCallContent>>>,
    pub locations: Option<Vec<ToolCallLocation>>,
    pub raw_input: Option<Value>,
    pub raw_output: Option<Value>,
    /// Agents can send terminal output and exit status in `_meta`.
    pub terminal: TerminalMeta,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TerminalMeta {
    pub output: Option<String>,
    pub exit: Option<TerminalExit>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalExit {
    pub code: Option<i64>,
    pub signal: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanItem {
    pub content: String,
    pub priority: Option<PlanEntryPriority>,
    pub status: Option<PlanEntryStatus>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanBody {
    Items(Vec<PlanItem>),
    /// Even `entries` can hold a single string of plan text.
    Markdown {
        content: String,
        path: Option<PathBuf>,
    },
    Unsupported(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanPatch {
    /// `plan` replaces a single unnamed plan. `plan_update` identifies plans by id.
    pub id: Option<PlanId>,
    pub body: PlanBody,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Update {
    Chunk {
        /// Include the role in the message key so thoughts stay separate from replies.
        role: Role,
        chunk: Chunk,
    },
    ToolCall(ToolCallPatch),
    ToolCallUpdate(ToolCallPatch),
    Plan(PlanPatch),
    PlanRemoved(PlanId),
    Commands(Vec<AvailableCommand>),
    Mode(SessionModeId),
    ConfigOptions(Vec<SessionConfigOption>),
    Info(SessionInfoUpdate),
    Usage(UsageUpdate),
    Unused(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct SessionUpdate {
    pub session_id: SessionId,
    pub update: Update,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Skipped(pub String);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stop {
    EndTurn,
    MaxTokens,
    MaxTurnRequests,
    Refusal,
    Cancelled,
    Other(String),
}

impl Stop {
    pub fn from_wire(name: &str) -> Stop {
        match StopReason::deserialize(&Value::from(name)) {
            Ok(StopReason::EndTurn) => Stop::EndTurn,
            Ok(StopReason::MaxTokens) => Stop::MaxTokens,
            Ok(StopReason::MaxTurnRequests) => Stop::MaxTurnRequests,
            Ok(StopReason::Refusal) => Stop::Refusal,
            Ok(StopReason::Cancelled) => Stop::Cancelled,
            _ => Stop::Other(name.to_owned()),
        }
    }
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Stop::EndTurn => f.write_str("ended"),
            Stop::MaxTokens => f.write_str("ended at the token limit"),
            Stop::MaxTurnRequests => f.write_str("ended at the request limit of a turn"),
            Stop::Refusal => f.write_str("the agent refused to go on"),
            Stop::Cancelled => f.write_str("cancelled"),
            Stop::Other(name) => write!(f, "ended ({name})"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionChoice {
    pub id: PermissionOptionId,
    pub name: String,
    /// An unknown kind must be chosen by name.
    pub kind: Option<PermissionOptionKind>,
    pub kind_name: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PermissionRequest {
    pub session_id: SessionId,
    pub tool_call: ToolCallPatch,
    pub options: Vec<PermissionChoice>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InitError {
    #[error("the agent speaks ACP version {0}; ned speaks version {v}", v = PROTOCOL_VERSION.as_u16())]
    WrongVersion(u64),
    #[error("the agent's answer to initialize cannot be read: {0}")]
    Invalid(String),
}

/// Reads a `session/update` notification's parameters.
///
/// # Errors
///
/// [`Skipped`] for malformed parameters, a missing session id or an unknown update type.
pub fn session_update(params: &[u8]) -> Result<SessionUpdate, Skipped> {
    let params = object_of(params)?;
    let session_id = string(&params, "sessionId")
        .map(SessionId::new)
        .ok_or_else(|| Skipped("an update that names no session".into()))?;
    let update = params
        .get("update")
        .and_then(Value::as_object)
        .ok_or_else(|| Skipped("an update without its update object".into()))?;
    Ok(SessionUpdate {
        session_id,
        update: update_of(update)?,
    })
}

fn update_of(update: &Map<String, Value>) -> Result<Update, Skipped> {
    let tag = string(update, "sessionUpdate").ok_or_else(|| Skipped("an update without a kind".into()))?;
    let whole = || Value::Object(update.clone());
    let read = |error: serde_json::Error| Skipped(format!("a {tag} update: {error}"));
    Ok(match tag {
        "user_message_chunk" => chunk(Role::User, update),
        "agent_message_chunk" => chunk(Role::Agent, update),
        "agent_thought_chunk" => chunk(Role::Thought, update),
        "tool_call" => Update::ToolCall(tool_call(update)?),
        "tool_call_update" => Update::ToolCallUpdate(tool_call(update)?),
        "plan" => Update::Plan(PlanPatch {
            id: None,
            body: plan_body(update),
        }),
        "plan_update" => Update::Plan(plan_update(update)?),
        "plan_removed" => Update::PlanRemoved(
            string(update, "planId")
                .map(PlanId::new)
                .ok_or_else(|| Skipped("a plan_removed update that names no plan".into()))?,
        ),
        "available_commands_update" => Update::Commands(
            AvailableCommandsUpdate::deserialize(&whole())
                .map_err(read)?
                .available_commands,
        ),
        "current_mode_update" => Update::Mode(
            CurrentModeUpdate::deserialize(&whole())
                .map_err(read)?
                .current_mode_id,
        ),
        "config_option_update" => Update::ConfigOptions(
            ConfigOptionUpdate::deserialize(&whole())
                .map_err(read)?
                .config_options,
        ),
        "session_info_update" => Update::Info(SessionInfoUpdate::deserialize(&whole()).map_err(read)?),
        "usage_update" => Update::Usage(UsageUpdate::deserialize(&whole()).map_err(read)?),
        // These updates require unadvertised capabilities or unstable features.
        "notice"
        | "compaction_update"
        | "compaction_summary_chunk"
        | "subagent_update"
        | "session_message"
        | "session_message_chunk"
        | "prompt_suggestions_update"
        | "cursor_update"
        | "token_usage" => Update::Unused(tag.to_owned()),
        other => return Err(Skipped(format!("an update of unknown kind {other:?}"))),
    })
}

fn chunk(role: Role, update: &Map<String, Value>) -> Update {
    Update::Chunk {
        role,
        chunk: Chunk {
            message_id: string(update, "messageId").map(MessageId::new),
            content: content_block(update.get("content")),
        },
    }
}

pub fn content_block(value: Option<&Value>) -> Item<ContentBlock> {
    let Some(value) = value else {
        return Item::Unsupported("none".into());
    };
    match ContentBlock::deserialize(value) {
        Ok(block) => Item::Known(block),
        Err(_) => Item::Unsupported(type_of(value)),
    }
}

/// For a `content` wrapper, report the unsupported type inside it.
fn tool_call_content(value: &Value) -> Item<ToolCallContent> {
    match ToolCallContent::deserialize(value) {
        Ok(content) => Item::Known(content),
        Err(_) if value.get("type").and_then(Value::as_str) == Some("content") => {
            Item::Unsupported(value.get("content").map_or_else(|| "content".into(), type_of))
        }
        Err(_) => Item::Unsupported(type_of(value)),
    }
}

fn tool_call(update: &Map<String, Value>) -> Result<ToolCallPatch, Skipped> {
    let id = string(update, "toolCallId")
        .map(ToolCallId::new)
        .ok_or_else(|| Skipped("a tool call without an id".into()))?;
    let present = |key: &str| update.get(key).filter(|value| !value.is_null());
    Ok(ToolCallPatch {
        id,
        title: string(update, "title").map(str::to_owned),
        name: string(update, "name").map(str::to_owned),
        kind: present("kind").and_then(tool_kind),
        status: present("status").and_then(|status| ToolCallStatus::deserialize(status).ok()),
        content: present("content")
            .and_then(Value::as_array)
            .map(|items| items.iter().map(tool_call_content).collect()),
        locations: present("locations").and_then(Value::as_array).map(|items| {
            items
                .iter()
                .filter_map(|item| ToolCallLocation::deserialize(item).ok())
                .collect()
        }),
        raw_input: present("rawInput").cloned(),
        raw_output: present("rawOutput").cloned(),
        terminal: terminal_meta(update.get("_meta")),
    })
}

/// The schema maps unknown kinds to `other`. Check the spelling to preserve the previous kind.
fn tool_kind(value: &Value) -> Option<ToolKind> {
    let kind = ToolKind::deserialize(value).ok()?;
    (serde_json::to_value(kind).ok().as_ref() == Some(value)).then_some(kind)
}

fn terminal_meta(meta: Option<&Value>) -> TerminalMeta {
    let Some(meta) = meta.and_then(Value::as_object) else {
        return TerminalMeta::default();
    };
    TerminalMeta {
        output: meta
            .get("terminal_output")
            .and_then(|output| output.get("data"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        exit: meta
            .get("terminal_exit")
            .and_then(Value::as_object)
            .map(|exit| TerminalExit {
                code: exit.get("exit_code").and_then(Value::as_i64),
                signal: string(exit, "signal").map(str::to_owned),
            }),
    }
}

fn plan_items(entries: Option<&Value>) -> Vec<PlanItem> {
    let Some(entries) = entries.and_then(Value::as_array) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| {
            Some(PlanItem {
                content: entry
                    .as_str()
                    .or_else(|| entry.get("content")?.as_str())?
                    .to_owned(),
                priority: entry
                    .get("priority")
                    .and_then(|priority| PlanEntryPriority::deserialize(priority).ok()),
                status: entry
                    .get("status")
                    .and_then(|status| PlanEntryStatus::deserialize(status).ok()),
            })
        })
        .collect()
}

fn plan_body(plan: &Map<String, Value>) -> PlanBody {
    match string(plan, "type") {
        None | Some("items" | "markdown" | "text") => {}
        Some(other) => return PlanBody::Unsupported(other.to_owned()),
    }
    let text = string(plan, "content")
        .or_else(|| string(plan, "text"))
        .or_else(|| string(plan, "plan"))
        .or_else(|| string(plan, "entries"));
    if let Some(content) = text {
        PlanBody::Markdown {
            content: content.to_owned(),
            path: string(plan, "path").map(PathBuf::from),
        }
    } else {
        PlanBody::Items(plan_items(plan.get("entries")))
    }
}

fn plan_update(update: &Map<String, Value>) -> Result<PlanPatch, Skipped> {
    let plan = update
        .get("plan")
        .and_then(Value::as_object)
        .ok_or_else(|| Skipped("a plan_update without its plan".into()))?;
    let id = string(plan, "planId")
        .map(PlanId::new)
        .ok_or_else(|| Skipped("a plan_update that names no plan".into()))?;
    let body = plan_body(plan);
    Ok(PlanPatch { id: Some(id), body })
}

/// Even an unreadable stop reason must end the turn.
pub fn prompt_stop(result: &[u8]) -> Stop {
    let reason = object_of(result)
        .ok()
        .and_then(|result| string(&result, "stopReason").map(str::to_owned));
    match reason {
        Some(reason) => Stop::from_wire(&reason),
        None => Stop::Other("no reason given".into()),
    }
}

/// Reads a `session/request_permission` request's parameters.
///
/// # Errors
///
/// A missing session or tool call, or an empty or repeated option id.
pub fn permission_request(params: &[u8]) -> Result<PermissionRequest, Skipped> {
    let params = object_of(params)?;
    let session_id = string(&params, "sessionId")
        .map(SessionId::new)
        .ok_or_else(|| Skipped("a permission request that names no session".into()))?;
    let tool_call = params
        .get("toolCall")
        .and_then(Value::as_object)
        .ok_or_else(|| Skipped("a permission request without its tool call".into()))
        .and_then(self::tool_call)?;
    let options: Vec<PermissionChoice> = params
        .get("options")
        .and_then(Value::as_array)
        .map(|options| options.iter().filter_map(permission_choice).collect())
        .unwrap_or_default();
    let mut ids = BTreeSet::new();
    for choice in &options {
        if choice.id.0.is_empty() || !ids.insert(&choice.id.0) {
            return Err(Skipped("an empty or repeated permission option id".into()));
        }
    }
    Ok(PermissionRequest {
        session_id,
        tool_call,
        options,
    })
}

fn permission_choice(option: &Value) -> Option<PermissionChoice> {
    let option = option.as_object()?;
    let id = string(option, "optionId")?;
    let kind = option.get("kind");
    Some(PermissionChoice {
        id: PermissionOptionId::new(id),
        name: string(option, "name").unwrap_or(id).to_owned(),
        kind: kind.and_then(|kind| PermissionOptionKind::deserialize(kind).ok()),
        kind_name: kind.and_then(Value::as_str).unwrap_or_default().to_owned(),
    })
}

/// Reads an `initialize` answer, refusing another protocol version.
///
/// # Errors
///
/// [`InitError::WrongVersion`] for an unsupported version or [`InitError::Invalid`] for a malformed reply.
pub fn initialize_response(result: &[u8]) -> Result<InitializeResponse, InitError> {
    let value: Value =
        serde_json::from_slice(result).map_err(|error| InitError::Invalid(error.to_string()))?;
    let version = value.get("protocolVersion").and_then(Value::as_u64);
    match version {
        Some(version) if version == u64::from(PROTOCOL_VERSION.as_u16()) => {}
        Some(version) => return Err(InitError::WrongVersion(version)),
        None => return Err(InitError::Invalid("it names no protocol version".into())),
    }
    InitializeResponse::deserialize(&value).map_err(|error| InitError::Invalid(error.to_string()))
}

/// Reads a `session/new` answer.
///
/// # Errors
///
/// [`Skipped`] if the reply cannot be decoded as a new session.
pub fn new_session_response(result: &[u8]) -> Result<NewSessionResponse, Skipped> {
    serde_json::from_slice(result).map_err(|error| Skipped(format!("the answer to session/new: {error}")))
}

fn object_of(bytes: &[u8]) -> Result<Map<String, Value>, Skipped> {
    match serde_json::from_slice(bytes) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => Err(Skipped("a message whose parameters are no object".into())),
        Err(error) => Err(Skipped(format!("a message that is no JSON: {error}"))),
    }
}

fn string<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    object.get(key).and_then(Value::as_str)
}

fn type_of(value: &Value) -> String {
    value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use agent_client_protocol_schema::v1::{Diff, TextContent};
    use serde_json::json;

    use super::*;

    fn update(update: Value) -> Result<Update, Skipped> {
        let params = json!({"sessionId": "s1", "update": update});
        session_update(params.to_string().as_bytes()).map(|read| read.update)
    }

    fn text(text: &str) -> Item<ContentBlock> {
        Item::Known(ContentBlock::Text(TextContent::new(text)))
    }

    #[test]
    fn chunks_name_their_role_and_message() {
        let read = update(json!({
            "sessionUpdate": "agent_message_chunk",
            "messageId": "m1",
            "content": {"type": "text", "text": "hi"}
        }));
        assert_eq!(
            read,
            Ok(Update::Chunk {
                role: Role::Agent,
                chunk: Chunk {
                    message_id: Some(MessageId::new("m1")),
                    content: text("hi"),
                },
            })
        );
        let thought = update(json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": {"type": "text", "text": "hm"}
        }));
        assert!(matches!(
            thought,
            Ok(Update::Chunk {
                role: Role::Thought,
                chunk: Chunk { message_id: None, .. }
            })
        ));
    }

    #[test]
    fn a_chunk_of_unknown_content_keeps_its_type() {
        let read = update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "video", "url": "x"}
        }));
        let Ok(Update::Chunk { chunk, .. }) = read else {
            panic!("{read:?}");
        };
        assert_eq!(chunk.content, Item::Unsupported("video".into()));
    }

    #[test]
    fn an_update_of_unknown_kind_is_skipped_with_its_name() {
        let read = update(json!({"sessionUpdate": "brand_new_thing", "x": 1}));
        assert_eq!(
            read,
            Err(Skipped("an update of unknown kind \"brand_new_thing\"".into()))
        );
        assert_eq!(
            update(json!({"sessionUpdate": "notice", "message": "hi"})),
            Ok(Update::Unused("notice".into())),
            "a known update ned did not ask for is not an error"
        );
        assert!(update(json!({"x": 1})).is_err());
        assert!(session_update(b"[1]").is_err());
        assert!(session_update(br#"{"update": {"sessionUpdate": "plan", "entries": []}}"#).is_err());
    }

    #[test]
    fn unknown_tool_kinds_and_statuses_read_as_absent() {
        let read = update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "t1",
            "kind": "teleport",
            "status": "levitating"
        }));
        let Ok(Update::ToolCallUpdate(patch)) = read else {
            panic!("{read:?}");
        };
        assert_eq!((patch.kind, patch.status), (None, None));
        let known = update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "t1",
            "title": "Edit",
            "kind": "other",
            "status": "in_progress"
        }));
        let Ok(Update::ToolCall(patch)) = known else {
            panic!("{known:?}");
        };
        assert_eq!(
            patch.kind,
            Some(ToolKind::Other),
            "`other` itself is a known kind"
        );
        assert_eq!(patch.status, Some(ToolCallStatus::InProgress));
        assert_eq!(patch.title.as_deref(), Some("Edit"));
        assert_eq!(patch.content, None, "absent content keeps the old one");
    }

    #[test]
    fn unknown_content_items_stay_in_place_beside_the_known_ones() {
        let read = update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "t1",
            "title": "x",
            "content": [
                {"type": "hologram"},
                {"type": "content", "content": {"type": "video"}},
                {"type": "diff", "path": "/a", "oldText": null, "newText": "new"},
                {"type": "content", "content": {"type": "text", "text": "ok"}}
            ]
        }));
        let Ok(Update::ToolCall(patch)) = read else {
            panic!("{read:?}");
        };
        let content = patch.content.unwrap();
        assert_eq!(content[0], Item::Unsupported("hologram".into()));
        assert_eq!(content[1], Item::Unsupported("video".into()));
        assert_eq!(
            content[2],
            Item::Known(ToolCallContent::Diff(Diff::new("/a", "new")))
        );
        assert!(matches!(&content[3], Item::Known(ToolCallContent::Content(_))));
    }

    #[test]
    fn a_tool_call_without_an_id_is_skipped() {
        assert!(update(json!({"sessionUpdate": "tool_call", "title": "x"})).is_err());
    }

    #[test]
    fn terminal_output_comes_from_the_meta() {
        let read = update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "t1",
            "_meta": {
                "terminal_output": {"terminal_id": "t1", "data": "line\n"},
                "terminal_exit": {"terminal_id": "t1", "exit_code": 2, "signal": null}
            }
        }));
        let Ok(Update::ToolCallUpdate(patch)) = read else {
            panic!("{read:?}");
        };
        assert_eq!(patch.terminal.output.as_deref(), Some("line\n"));
        assert_eq!(
            patch.terminal.exit,
            Some(TerminalExit {
                code: Some(2),
                signal: None
            })
        );
    }

    #[test]
    fn plan_entries_of_unknown_status_keep_their_text() {
        let read = update(json!({
            "sessionUpdate": "plan",
            "entries": [
                {"content": "one", "priority": "high", "status": "completed"},
                {"content": "two", "priority": "urgent", "status": "blocked"},
                {"priority": "low", "status": "pending"}
            ]
        }));
        let Ok(Update::Plan(PlanPatch {
            id: None,
            body: PlanBody::Items(items),
        })) = read
        else {
            panic!("{read:?}");
        };
        assert_eq!(items.len(), 2, "an entry without text is dropped");
        assert_eq!(items[0].status, Some(PlanEntryStatus::Completed));
        assert_eq!((items[1].priority.clone(), items[1].status.clone()), (None, None));
        assert_eq!(items[1].content, "two");
    }

    #[test]
    fn plans_by_id_are_updated_and_removed() {
        let markdown = update(json!({
            "sessionUpdate": "plan_update",
            "plan": {"type": "markdown", "planId": "p2", "content": "# Plan", "path": "/plan.md"}
        }));
        assert_eq!(
            markdown,
            Ok(Update::Plan(PlanPatch {
                id: Some(PlanId::new("p2")),
                body: PlanBody::Markdown {
                    content: "# Plan".into(),
                    path: Some("/plan.md".into())
                },
            }))
        );
        let plain = update(json!({"sessionUpdate": "plan", "content": "Read the logs"}));
        assert!(matches!(plain, Ok(Update::Plan(PlanPatch {
            body: PlanBody::Markdown { content, .. }, ..
        })) if content == "Read the logs"));
        let unknown = update(json!({
            "sessionUpdate": "plan_update",
            "plan": {"type": "mindmap", "planId": "p3"}
        }));
        assert!(matches!(
            unknown,
            Ok(Update::Plan(PlanPatch { body: PlanBody::Unsupported(kind), .. })) if kind == "mindmap"
        ));
        assert_eq!(
            update(json!({"sessionUpdate": "plan_removed", "planId": "p2"})),
            Ok(Update::PlanRemoved(PlanId::new("p2")))
        );
    }

    #[test]
    fn session_state_updates_are_read_with_the_schema_types() {
        let usage = update(json!({
            "sessionUpdate": "usage_update",
            "used": 10, "size": 100, "cost": {"amount": 0.5, "currency": "USD"}
        }));
        let Ok(Update::Usage(usage)) = usage else {
            panic!("{usage:?}");
        };
        assert_eq!((usage.used, usage.size), (10, 100));
        let commands = update(json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": [{"name": "plan", "description": "Make a plan"}]
        }));
        assert!(matches!(commands, Ok(Update::Commands(list)) if list[0].name == "plan"));
        assert_eq!(
            update(json!({"sessionUpdate": "current_mode_update", "currentModeId": "ask"})),
            Ok(Update::Mode(SessionModeId::new("ask")))
        );
        assert!(update(json!({"sessionUpdate": "usage_update", "used": "lots"})).is_err());
    }

    #[test]
    fn every_stop_reason_ends_the_turn() {
        assert_eq!(prompt_stop(br#"{"stopReason":"end_turn"}"#), Stop::EndTurn);
        assert_eq!(prompt_stop(br#"{"stopReason":"cancelled"}"#), Stop::Cancelled);
        let unknown = prompt_stop(br#"{"stopReason":"paused_for_lunch"}"#);
        assert_eq!(unknown, Stop::Other("paused_for_lunch".into()));
        assert_eq!(unknown.to_string(), "ended (paused_for_lunch)");
        assert_eq!(prompt_stop(b"{}").to_string(), "ended (no reason given)");
        assert_eq!(prompt_stop(b"null"), Stop::Other("no reason given".into()));
    }

    #[test]
    fn a_permission_option_of_unknown_kind_is_kept_by_name() {
        let params = json!({
            "sessionId": "s1",
            "toolCall": {"toolCallId": "t1", "title": "Write"},
            "options": [
                {"optionId": "a", "name": "Allow", "kind": "allow_once"},
                {"optionId": "s", "name": "Sometimes", "kind": "allow_sometimes"},
                {"name": "No id", "kind": "reject_once"}
            ]
        });
        let request = permission_request(params.to_string().as_bytes()).unwrap();
        assert_eq!(request.tool_call.id, ToolCallId::new("t1"));
        assert_eq!(
            request.options.len(),
            2,
            "an option without an id cannot be answered"
        );
        assert_eq!(request.options[0].kind, Some(PermissionOptionKind::AllowOnce));
        assert_eq!(request.options[1].kind, None);
        assert_eq!(request.options[1].kind_name, "allow_sometimes");
        assert_eq!(request.options[1].name, "Sometimes");
        assert!(permission_request(br#"{"sessionId":"s1","options":[]}"#).is_err());
    }

    #[test]
    fn initialize_refuses_another_version() {
        let v1 =
            initialize_response(br#"{"protocolVersion":1,"authMethods":[{"id":"a","name":"A"}]}"#).unwrap();
        assert_eq!(v1.auth_methods.len(), 1);
        let v2 = initialize_response(br#"{"protocolVersion":2}"#);
        assert_eq!(v2, Err(InitError::WrongVersion(2)));
        assert_eq!(
            v2.unwrap_err().to_string(),
            "the agent speaks ACP version 2; ned speaks version 1"
        );
        assert!(matches!(initialize_response(b"{}"), Err(InitError::Invalid(_))));
    }
}
