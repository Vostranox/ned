// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Forward agent hooks to the editor. Always exit 0, even on usage errors, because Claude
//! treats exit 2 as a request to block the action.

use std::ffi::OsString;
use std::fmt;
use std::marker::PhantomData;
use std::time::{Duration, Instant};

use ned_api_proto::errors::exit;
use ned_api_proto::methods::{hook_reply, hook_reply_hash};
use ned_rpc::RawJson;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};

use crate::probe;

pub const BUDGET: Duration = Duration::from_millis(500);

/// Allow time for the turn checkpoint and client startup within Claude's 10 s timeout.
pub const PROMPT_BUDGET: Duration = Duration::from_secs(9);

const CONNECT_BUDGET: Duration = Duration::from_millis(200);

/// Skip unlisted fields while streaming. Edit and Write hooks can include entire files.
/// Ignore unexpected field types so changes to the hook payload don't lose the event.
#[derive(Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct HookInput {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    session_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    cwd: Option<String>,
    /// `UserPromptSubmit`'s prompt, the checkpoint's label.
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    prompt: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    tool_name: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    tool_use_id: Option<String>,
    /// The last reply at turn end, capped like the editor's reply cache.
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    last_assistant_message: Option<String>,
    /// The full reply's hash, only when we shortened it.
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    truncated_reply_hash: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient_object",
        skip_serializing_if = "Option::is_none"
    )]
    tool_input: Option<ToolInput>,
    #[serde(
        default,
        deserialize_with = "lenient_object",
        skip_serializing_if = "Option::is_none"
    )]
    tool_response: Option<ToolResponse>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    notification_type: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    message: Option<String>,
    /// StopFailure can send either text or an object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<serde_json::Value>,
}

#[derive(Debug, Default, Deserialize, Serialize, PartialEq)]
struct ToolInput {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    file_path: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    notebook_path: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    command: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    url: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pattern: Option<String>,
}

#[derive(Debug, Default, Deserialize, Serialize, PartialEq)]
struct ToolResponse {
    #[serde(
        rename = "filePath",
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    file_path: Option<String>,
}

fn lenient<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    deserializer.deserialize_any(Lenient::<String, true>(PhantomData))
}

fn lenient_object<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    deserializer.deserialize_any(Lenient::<T, false>(PhantomData))
}

/// Accept a string when `TEXT` is set, otherwise an object. Ignore unexpected shapes.
struct Lenient<T, const TEXT: bool>(PhantomData<T>);

impl<'de, T: Deserialize<'de>, const TEXT: bool> Visitor<'de> for Lenient<T, TEXT> {
    type Value = Option<T>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        if !TEXT {
            return Ok(None);
        }
        T::deserialize(de::value::StrDeserializer::<E>::new(v)).map(Some)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        if TEXT {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            return Ok(None);
        }
        T::deserialize(de::value::MapAccessDeserializer::new(map)).map(Some)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(None)
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
}

pub fn read_input(reader: impl std::io::Read) -> Option<HookInput> {
    let mut input: HookInput = serde_json::from_reader(std::io::BufReader::new(reader)).ok()?;
    if let Some(text) = &mut input.last_assistant_message {
        let end = hook_reply(text).len();
        if end < text.len() {
            input.truncated_reply_hash = Some(hook_reply_hash(text));
            text.truncate(end);
        }
    }
    Some(input)
}

const METHOD: &str = "agent.hook";

const TERMINAL_ENV: &str = "NED_TERMINAL";

pub fn main(args: &[OsString]) -> i32 {
    let started = Instant::now();
    let [agent, event] = args else {
        eprintln!("ned hook: takes an agent (claude, codex) and an event");
        return exit::OK;
    };
    if probe::release_cwd("ned hook").is_err() {
        return exit::OK;
    }
    let agent = agent.to_string_lossy().into_owned();
    let event = event.to_string_lossy().into_owned();
    let deadline = started + budget(&event);
    // A pipe can stay open indefinitely. Dropping the runtime must not join the reader.
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let reader = std::thread::Builder::new().spawn(move || {
        // Forward the event even if malformed input leaves its payload null.
        let input = read_input(std::io::stdin().lock());
        let params = params(
            &agent,
            &event,
            input.as_ref(),
            std::env::var(TERMINAL_ENV).ok().as_deref(),
        );
        let _ = tx.send(RawJson::encode(&params));
    });
    if reader.is_ok()
        && let Ok(Ok(params)) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        && let Some(answer) = forward(params, deadline)
    {
        println!("{answer}");
    }
    exit::OK
}

pub fn budget(event: &str) -> Duration {
    if event == "UserPromptSubmit" {
        PROMPT_BUDGET
    } else {
        BUDGET
    }
}

pub fn params(
    agent: &str,
    event: &str,
    input: Option<&HookInput>,
    terminal: Option<&str>,
) -> serde_json::Value {
    let terminal = terminal
        .and_then(|t| t.strip_prefix('t'))
        .and_then(|id| id.parse::<u64>().ok());
    serde_json::json!({ "agent": agent, "event": event, "payload": input, "terminal": terminal })
}

fn forward(params: RawJson, deadline: Instant) -> Option<RawJson> {
    let rt = probe::runtime().ok()?;
    let answer = rt.block_on(async move {
        let call = async {
            let client = tokio::time::timeout(CONNECT_BUDGET, probe::connect(None))
                .await
                .ok()?
                .ok()?;
            client.call(METHOD, Some(params)).await.ok()
        };
        tokio::time::timeout_at(deadline.into(), call)
            .await
            .ok()
            .flatten()
    });
    answer.filter(|a| !a.is_null() && a.as_bytes() != b"{}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn forwarded(input: &str, terminal: Option<&str>) -> serde_json::Value {
        params("claude", "Stop", read_input(input.as_bytes()).as_ref(), terminal)
    }

    #[test]
    fn whole_files_are_read_past_and_the_fields_agent_hook_reads_kept() {
        let file = "x".repeat(9 << 20);
        let input = serde_json::json!({
            "session_id": "s", "cwd": "/p", "hook_event_name": "PostToolUse", "tool_name": "Write",
            "tool_input": { "file_path": "/p/a.py", "content": file },
            "tool_response": { "filePath": "/p/a.py", "originalFile": file, "structuredPatch": [[1, 2]] },
        });
        let p = forwarded(&input.to_string(), None);
        assert_eq!(
            p["payload"],
            serde_json::json!({ "session_id": "s", "cwd": "/p", "tool_name": "Write",
                                "tool_input": { "file_path": "/p/a.py" },
                                "tool_response": { "filePath": "/p/a.py" } })
        );
        let odd = r#"{"session_id":"s","tool_input":"not an object","tool_response":[1,{"a":2}],"message":7,
                      "error":{"type":"rate_limit"}}"#;
        assert_eq!(
            forwarded(odd, None)["payload"],
            serde_json::json!({ "session_id": "s", "error": { "type": "rate_limit" } }),
            "a field of another shape is left out, never the whole input"
        );
    }

    #[test]
    fn hooks_forward_the_request_and_a_bounded_reply() {
        let text = "a".repeat(256 * 1024 - 1);
        let input = serde_json::json!({"tool_use_id":"req2","last_assistant_message":format!("{text}é")});
        let p = forwarded(&input.to_string(), None);
        assert_eq!(p["payload"]["tool_use_id"], "req2");
        assert_eq!(p["payload"]["last_assistant_message"], text);
        assert_eq!(
            p["payload"]["truncated_reply_hash"],
            hook_reply_hash(&format!("{text}é"))
        );
        let exact = format!("{text}b");
        let input = serde_json::json!({"last_assistant_message":exact});
        assert_eq!(forwarded(&input.to_string(), None)["payload"], input);
        let p = forwarded(r#"{"tool_use_id":[],"last_assistant_message":false}"#, None);
        assert_eq!(p["payload"], serde_json::json!({}));
    }
}
