// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! MCP messages for Claude Code's IDE connection. Omit `executeCode` to avoid running
//! model code in the editor.
//! Never answer `openDiff` with `TAB_CLOSED`. Claude treats it as acceptance of its own proposal.
//! Omit `log_event` to avoid sending telemetry.

use std::path::Path;

use ned_base::{BufferId, ColumnUnit, Pos};
use ned_core::diagnostics::store::{Diagnostic, Severity};
use ned_core::proposal::ProposalOutcome;
use ned_core::registry::{RegisterError, Registrar};
use ned_display::{BufferIndex, BufferSnap};
use ned_platform::file_uri;
use ned_rpc::{PeerError, RawJson, RpcError};
use ned_text::Text;
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};

/// Versions supported by Claude Code 2.1.296.
pub const PROTOCOL_VERSIONS: [&str; 5] = [
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];

pub const DEFAULT_VERSION: &str = PROTOCOL_VERSIONS[0];

pub const FILE_SAVED: &str = "FILE_SAVED";

pub const DIFF_REJECTED: &str = "DIFF_REJECTED";

pub const TAB_CLOSED: &str = "TAB_CLOSED";

pub const SELECTION_CHANGED: &str = "selection_changed";

pub const AT_MENTIONED: &str = "at_mentioned";

pub fn initialize_result(requested: Option<&str>, version: &str) -> Json {
    let protocol = requested
        .filter(|v| PROTOCOL_VERSIONS.contains(v))
        .unwrap_or(DEFAULT_VERSION);
    json!({
        "protocolVersion": protocol,
        "capabilities": { "tools": { "listChanged": true }, "logging": {} },
        "serverInfo": { "name": super::lockfile::IDE_NAME, "version": version },
    })
}

pub fn tools() -> Json {
    let string = || json!({ "type": "string" });
    json!({ "tools": [
        {
            "name": "openDiff",
            "description": "Open a diff of a proposed change for the user's review; answers when they decide",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "old_file_path": string(),
                    "new_file_path": string(),
                    "new_file_contents": string(),
                    "tab_name": string(),
                },
                "required": ["old_file_path", "new_file_path", "new_file_contents", "tab_name"],
            },
        },
        {
            "name": "close_tab",
            "description": "Close a diff's review",
            "inputSchema": {
                "type": "object",
                "properties": { "tab_name": string() },
                "required": ["tab_name"],
            },
        },
        {
            "name": "closeAllDiffTabs",
            "description": "Close every diff's review",
            "inputSchema": { "type": "object", "properties": {}, "required": [] },
        },
        {
            "name": "getDiagnostics",
            "description": "Get the diagnostics the editor shows, of one file or of every open file",
            "inputSchema": {
                "type": "object",
                "properties": { "uri": { "type": "string", "description": "Optional file URI" } },
                "required": [],
            },
        },
    ]})
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct OpenDiff {
    pub old_file_path: String,
    pub new_file_path: String,
    pub new_file_contents: String,
    pub tab_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolCall {
    OpenDiff(OpenDiff),
    /// `close_tab`: the terminal answered the diff first.
    CloseTab {
        tab_name: String,
    },
    /// `closeAllDiffTabs`: at the start of every prompt.
    CloseAllDiffTabs,
    GetDiagnostics {
        /// Without a URI, use the connection's project or no files if unknown.
        uri: Option<String>,
    },
}

#[derive(Deserialize)]
struct CallParams {
    name: String,
    #[serde(default = "empty_arguments")]
    arguments: Json,
}

fn empty_arguments() -> Json {
    json!({})
}

#[derive(Deserialize)]
struct TabArgs {
    tab_name: String,
}

#[derive(Deserialize)]
struct DiagnosticsArgs {
    #[serde(default)]
    uri: Option<String>,
}

pub fn parse_call(params: Option<&RawJson>) -> Result<ToolCall, RpcError> {
    let params: CallParams = params
        .ok_or_else(|| RpcError::invalid_params("tools/call needs parameters"))?
        .decode()
        .map_err(RpcError::invalid_params)?;
    let tool = params.name.as_str();
    Ok(match tool {
        "openDiff" => ToolCall::OpenDiff(arguments(tool, params.arguments)?),
        "close_tab" => {
            let TabArgs { tab_name } = arguments(tool, params.arguments)?;
            ToolCall::CloseTab { tab_name }
        }
        "closeAllDiffTabs" => ToolCall::CloseAllDiffTabs,
        "getDiagnostics" => {
            let DiagnosticsArgs { uri } = arguments(tool, params.arguments)?;
            ToolCall::GetDiagnostics { uri }
        }
        other => return Err(RpcError::invalid_params(format!("Unknown tool: {other}"))),
    })
}

fn arguments<T: for<'de> Deserialize<'de>>(tool: &str, arguments: Json) -> Result<T, RpcError> {
    serde_json::from_value(arguments).map_err(|e| RpcError::invalid_params(format!("{tool}: {e}")))
}

pub fn text_result<'a>(texts: impl IntoIterator<Item = &'a str>) -> Json {
    let content: Vec<Json> = texts
        .into_iter()
        .map(|text| json!({ "type": "text", "text": text }))
        .collect();
    json!({ "content": content })
}

#[derive(Serialize)]
struct TextBlock<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'a str,
}

#[derive(Serialize)]
struct TwoTexts<'a> {
    content: [TextBlock<'a>; 2],
}

/// Encode directly to avoid copying the whole file into a JSON value.
pub fn open_diff_answer(
    outcome: &ProposalOutcome,
    proposed: &str,
    tab_name: &str,
) -> Result<RawJson, PeerError> {
    let two = |first, second| TwoTexts {
        content: [
            TextBlock {
                kind: "text",
                text: first,
            },
            TextBlock {
                kind: "text",
                text: second,
            },
        ],
    };
    match outcome {
        ProposalOutcome::Accepted => RawJson::encode(&two(FILE_SAVED, proposed)),
        ProposalOutcome::Edited(text) => {
            let text = text.slice(0..text.len()).to_cow();
            RawJson::encode(&two(FILE_SAVED, &text))
        }
        ProposalOutcome::Rejected => RawJson::encode(&two(DIFF_REJECTED, tab_name)),
    }
}

pub fn closed_all_answer(n: usize) -> Json {
    text_result([format!("CLOSED_{n}_DIFF_TABS").as_str()])
}

fn severity_name(severity: Severity) -> &'static str {
    match severity {
        Severity::Error => "Error",
        Severity::Warning => "Warning",
        Severity::Info => "Info",
        Severity::Hint => "Hint",
    }
}

/// Claude expects zero-based lines and UTF-16 columns.
fn position(text: &Text, at: Pos) -> Option<Json> {
    if at > text.len() || text.floor_char_boundary(at) != at {
        return None;
    }
    let (line, character) = text.to_line_col(at, ColumnUnit::Utf16);
    Some(json!({ "line": line, "character": character }))
}

fn diagnostic(text: &Text, d: &Diagnostic) -> Option<Json> {
    let mut entry = json!({
        "message": &*d.message,
        "severity": severity_name(d.severity),
        "range": { "start": position(text, d.range.start)?, "end": position(text, d.range.end)? },
    });
    if !d.source.is_empty() {
        entry["source"] = json!(&*d.source);
    }
    if let Some(code) = &d.code {
        entry["code"] = json!(&**code);
    }
    Some(entry)
}

#[derive(Clone, Copy, Debug)]
pub enum DiagnosticsScope<'a> {
    File(&'a Path),
    Project(&'a Path),
    Nothing,
}

/// Claude parses a single text block containing the JSON array.
pub fn diagnostics_answer<'a>(
    buffers: &BufferIndex,
    diagnostics: impl IntoIterator<Item = (BufferId, &'a [Diagnostic])>,
    scope: DiagnosticsScope<'_>,
    hidden: impl Fn(&BufferSnap) -> bool,
) -> Json {
    let mut files = Vec::new();
    for (buffer, found) in diagnostics {
        let Some(snap) = buffers.get(buffer) else {
            continue;
        };
        let Some(path) = snap.path.as_deref() else {
            continue;
        };
        let canonical = snap.canonical.as_deref();
        let in_scope = match scope {
            DiagnosticsScope::File(file) => file == path || canonical == Some(file),
            DiagnosticsScope::Project(project) => {
                path.starts_with(project) || canonical.is_some_and(|c| c.starts_with(project))
            }
            DiagnosticsScope::Nothing => false,
        };
        if !in_scope || hidden(snap) {
            continue;
        }
        let Some(uri) = file_uri::from_path(path) else {
            continue;
        };
        let entries: Vec<Json> = found.iter().filter_map(|d| diagnostic(&snap.text, d)).collect();
        files.push(json!({ "uri": uri, "diagnostics": entries }));
    }
    // This JSON travels as text, so the order must be stable before the reply is encoded.
    let mut files = Json::Array(files);
    files.sort_all_objects();
    let text = files.to_string();
    text_result([text.as_str()])
}

/// The cap is in bytes. Claude keeps 2,000 characters.
pub fn selection_params(path: &Path, text: &Text, from: Pos, to: Pos, cap: usize) -> Option<Json> {
    if from > to {
        return None;
    }
    let file = path.to_str()?;
    let (start, end) = (position(text, from)?, position(text, to)?);
    let end_cut = text.floor_char_boundary(to.min(from.saturating_add(cap)));
    let selected = text.slice(from..end_cut).to_cow().into_owned();
    Some(json!({
        "selection": { "start": start, "end": end, "isEmpty": from == to },
        "text": selected,
        "filePath": file,
        "fileUrl": file_uri::from_path(path)?,
    }))
}

/// Line numbers are zero-based.
pub fn mention_params(path: &Path, lines: Option<(u32, u32)>) -> Option<Json> {
    let file = path.to_str()?;
    Some(match lines {
        Some((start, end)) => json!({ "filePath": file, "lineStart": start, "lineEnd": end }),
        None => json!({ "filePath": file }),
    })
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_json_cannot_name_is_never_sent() {
        let odd = std::path::PathBuf::from(ned_platform::test_tools::not_unicode("/p/caf", ".py"));
        let odd = odd.as_path();
        let text = Text::from("one\n");
        assert!(selection_params(odd, &text, 0, 3, 16).is_none());
        assert!(mention_params(odd, Some((0, 0))).is_none());
        assert!(mention_params(odd, None).is_none());
    }
}
