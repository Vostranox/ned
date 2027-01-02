// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Wire types shared by the server, client and schema. Paths default to absolute.
//! Lines and UTF-16 columns are zero-based. Revisions advance once per committed transaction.
//! Use snake_case field names and omit `None` fields on the wire.
//! Both sides ignore unknown fields so peers can add fields without breaking existing readers.

use std::fmt;
use std::path::{Component, Path, PathBuf};

use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// `ned-edit` prints this on piped stderr before waiting. The git engine can then release
/// the Write lane unless `index.lock` exists.
pub const EDITOR_MARKER: &str = "NED-EDITOR: OPEN ";

/// The git engine uses this stderr marker to distinguish cancellation from failure.
pub const EDITOR_CANCELLED: &str = "NED-EDITOR: CANCELLED";

/// The editor has returned control to Git, which can still run hooks.
pub const EDITOR_FINISHED: &str = "NED-EDITOR: FINISHED";

/// Remote names stay intact so the editor can resolve the path on its host.
pub fn absolute_path(path: &Path, dir: &Path) -> PathBuf {
    if ned_platform::fs::ssh::is_remote(path) {
        return path.to_path_buf();
    }
    // `editor.wait` can supply a remote working directory for a relative file.
    if !path.has_root() && ned_platform::fs::ssh::is_remote(dir) {
        return ned_platform::path::into_shown(dir.join(path));
    }
    let mut clean = PathBuf::new();
    for component in ned_platform::path::join_argument(dir, path).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                clean.pop();
            }
            other => clean.push(other),
        }
    }
    ned_platform::path::into_shown(clean)
}

/// Makes a typed file location absolute without treating a one-letter filename as a drive prefix.
pub fn absolute_named_path(path: &Path, dir: &Path) -> PathBuf {
    if let Some(name) = path.to_str()
        && let Some((base, _)) = ned_base::FileLocation::split(name)
    {
        let mut file = absolute_path(Path::new(base), dir);
        file.as_mut_os_string().push(&name[base.len()..]);
        file
    } else {
        absolute_path(path, dir)
    }
}

/// Lossy Unicode conversion could name another file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotUnicode(PathBuf);

impl fmt::Display for NotUnicode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "cannot name {} to the running editor: the name is not valid Unicode",
            self.0.display()
        )
    }
}

impl std::error::Error for NotUnicode {}

pub fn wire_path(path: &Path) -> Result<String, NotUnicode> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| NotUnicode(path.to_owned()))
}

pub trait Method {
    /// Public methods use `noun.verb` except for `initialize` and `ping`.
    const NAME: &'static str;
    const DOC: &'static str;
    type Params: Serialize + DeserializeOwned + JsonSchema;
    type Result: Serialize + DeserializeOwned + JsonSchema;
}

pub trait Visit {
    fn method<M: Method>(&mut self);
}

macro_rules! methods {
    ($($ty:ident = $name:literal, $doc:literal, $params:ty => $result:ty;)*) => {
        $(
            #[doc = $doc]
            #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
            pub struct $ty;

            impl Method for $ty {
                const NAME: &'static str = $name;
                const DOC: &'static str = $doc;
                type Params = $params;
                type Result = $result;
            }
        )*

        pub const NAMES: &[&str] = &[$($name),*];

        pub fn catalogue(visit: &mut impl Visit) {
            $(visit.method::<$ty>();)*
        }
    };
}

methods! {
    Initialize = "initialize",
        "Opens a session: the protocol version both sides speak, who the caller is, the methods and events.",
        InitializeParams => InitializeResult;
    Ping = "ping", "Answers at once: a liveness check.", Empty => Empty;
    InstanceInfo = "instance.info", "This instance: its process, version, name and socket.",
        Empty => InstanceInfoResult;
    ApiSchema = "api.schema", "The schema of the protocol (`ned api schema` prints it).",
        Empty => serde_json::Value;
    EventsSubscribe = "events.subscribe",
        "Streams the event ring after `since` (or from now) as `event` notifications.",
        SubscribeParams => SubscribeResult;
    EventsUnsubscribe = "events.unsubscribe", "Ends a subscription.", UnsubscribeParams => Empty;
    FileOpen = "file.open", "Shows a file in the editor (agents never take the focus).",
        FileOpenParams => FileOpenResult;
    FileWrite = "file.write", "Writes a file atomically; the editor attributes the change to the caller.",
        FileWriteParams => FileWriteResult;
    BufferList = "buffer.list", "The buffers, with their files, modes, revisions and modified flags.",
        BufferListParams => BufferListResult;
    BufferRead = "buffer.read",
        "A buffer's text as the editor holds it (unsaved changes included), or a range of its lines.",
        BufferReadParams => BufferReadResult;
    BufferEdit = "buffer.edit",
        "Applies edits to a buffer as one undoable change, failing with `conflict` when it changed.",
        BufferEditParams => BufferEditResult;
    BufferSave = "buffer.save", "Saves a buffer to its file.", BufferTarget => BufferSaveResult;
    BufferRevert = "buffer.revert",
        "Reads a buffer's file again; a modified buffer's edits go only when the user agrees.",
        BufferTarget => BufferRevertResult;
    BufferCreate = "buffer.create",
        "Makes a buffer of a text (`ned -`) and shows it: in the selected window for a user, aside for an agent.",
        BufferCreateParams => BufferCreateResult;
    SelectionGet = "selection.get", "The focused window's buffer and selections, with the primary's text.",
        Empty => SelectionResult;
    DirectoryGet = "directory.get",
        "The directory of the focused window's buffer: its file's, a listing's or a terminal's (`ned pwd`).",
        Empty => DirectoryResult;
    KillGet = "kill.get",
        "The newest kill: the clipboard's text when another program set it last (`ned yank`).",
        Empty => KillText;
    KillNew = "kill.new", "Makes a text the newest kill, as a kill does: the clipboard gets it too (`ned put`).",
        KillText => Empty;
    DiagnosticsGet = "diagnostics.get", "The diagnostics of one file or of every buffer.",
        DiagnosticsParams => DiagnosticsResult;
    LocationsShow = "locations.show", "Shows a list of locations the user can step through.",
        LocationsParams => LocationsResult;
    CommandList = "command.list", "The commands: names, descriptions and whether agents may run them.",
        Empty => CommandListResult;
    CommandDescribe = "command.describe", "One command: its description, arguments and flags.",
        CommandName => CommandInfo;
    CommandRun = "command.run",
        "Runs a command in the background, after the caller's earlier commands, as one undoable change.",
        CommandRunParams => Empty;
    NotifyShow = "notify.show", "Shows a notification.", NotifyParams => NotifyResult;
    PromptAsk = "prompt.ask", "Asks the user a question and waits for the answer.",
        PromptAskParams => PromptAnswer;
    AskpassRead = "askpass.read",
        "Asks the user for a password or a yes/no answer (git and ssh's askpass); never stored.",
        AskpassParams => PromptAnswer;
    EditorWait = "editor.wait",
        "Opens a file for editing and waits until the user finishes (`edit_session.finish`) or cancels \
         (`edit_session.cancel`).",
        EditorWaitParams => EditorWaitResult;
    LuaEval = "lua.eval", "Evaluates Lua in the editor and returns its value (users only).",
        LuaEvalParams => LuaEvalResult;
    AgentList = "agent.list", "List the agent sessions, the most urgent first.", Empty => AgentListResult;
    AgentGet = "agent.get", "Describe an agent session.", AgentTarget => AgentInfo;
    AgentStart = "agent.start", "Start an agent in a terminal; by default wait until it is ready.",
        AgentStartParams => AgentInfo;
    AgentPrompt = "agent.prompt",
        "Send or queue a prompt unless the agent is blocked. A terminal that fails to become ready drops the unsent prompt.",
        AgentPromptParams => AgentStateResult;
    AgentWait = "agent.wait",
        "Wait until an agent shows one of the given states (idle, done, error or blocked by default).",
        AgentWaitParams => AgentStateResult;
    AgentRead = "agent.read", "Read an agent's terminal or the ACP transcript without the draft.",
        AgentReadParams => AgentReadResult;
    AgentSendKeys = "agent.send_keys", "Send keys to an agent's terminal (all checked first).",
        AgentSendKeysParams => Empty;
    AgentRename = "agent.rename", "Rename an agent buffer. An empty name restores automatic naming.", AgentRenameParams => AgentInfo;
    AgentCancel = "agent.cancel",
        "Interrupt the current turn, ACP startup, login or a setting change, or dismiss pending ACP questions. Queued prompts stay unsent. The editor keeps drafts and attachments.",
        AgentTarget => Empty;
    AgentExplain = "agent.explain", "Explain a terminal agent's screen detection.",
        AgentTarget => AgentExplainResult;
    AgentReport = "agent.report",
        "Report an agent's state as its hooks would (an agent: its own session only).",
        AgentReportParams => AgentStateResult;
    AgentReportSession = "agent.report_session",
        "Report an agent's own session id and directory, for resuming (an agent: its own session only).",
        AgentReportSessionParams => AgentInfo;
    AgentRelease = "agent.release",
        "Give up an agent's reports: the screen decides its state again (an agent: its own session only).",
        AgentReleaseParams => AgentStateResult;
    AgentHook = "agent.hook",
        "Report an agent's hook (`ned hook claude EVENT`): its event and its JSON input.",
        AgentHookParams => serde_json::Value;
    ReviewPropose = "review.propose",
        "Proposes a file's new text (or a patch of it) for review; answers accepted, partial or rejected once the user decided.",
        ReviewProposeParams => ReviewProposeResult;
    ReviewOpen = "review.open",
        "Shows the review of a checkpoint's changes (the newest checkpoint by default); with wait, answers its summary once it ends.",
        ReviewOpenParams => ReviewOpenResult;
    CheckpointCreate = "checkpoint.create",
        "Takes a checkpoint of a worktree: every file, untracked ones included, without touching the index.",
        CheckpointCreateParams => CheckpointInfo;
    CheckpointList = "checkpoint.list", "Lists a worktree's checkpoints, newest first.",
        CheckpointListParams => CheckpointListResult;
    CheckpointDiff = "checkpoint.diff",
        "The files changed since a checkpoint (the newest by default), and on request the patch.",
        CheckpointDiffParams => CheckpointDiffResult;
    CheckpointRestore = "checkpoint.restore",
        "Puts files (every file by default) back as they were at a checkpoint.",
        CheckpointRestoreParams => CheckpointRestoreResult;
    FrameNew = "frame.new",
        "Opens a window (frame) of the server, or brings the parked one back (`ned -c`; users only).",
        crate::frame::FrameNewParams => crate::frame::FrameNewResult;
    FrameList = "frame.list", "The frames a frontend shows, and the parked one.",
        Empty => crate::frame::FrameListResult;
    ServerDetails = "server.info", "The server: its process, whether it is persistent, its frames and display.",
        Empty => crate::frame::ServerInfoResult;
    ServerExit = "server.exit",
        "Ends the server: with the exit questions in its frame when one is open, else at once, unsaved text kept (users only).",
        Empty => crate::frame::ServerExitResult;
    ExtensionAttach = "extension.attach",
        "Binds the connection to the extension ned started (its `NED_EXTENSION_TOKEN`): what it registers is its own.",
        ExtensionAttachParams => ExtensionInfo;
    CommandRegister = "command.register",
        "Registers a command the attached extension runs: `extension.next` hands it each call.",
        CommandRegisterParams => Empty;
    KeymapBind = "keymap.bind",
        "Binds keys to a command in a keymap (`global` by default) while the attached extension runs.",
        KeymapBindParams => Empty;
    OptionDefine = "option.define",
        "Defines an option of the attached extension and answers its value: the user's, else the default.",
        OptionDefineParams => OptionValue;
    ExtensionNext = "extension.next",
        "Waits for the next call of the attached extension's commands, or change of its options.",
        Empty => ExtensionCall;
    ExtensionReply = "extension.reply",
        "Answers a command's call: a message to show, or an error.",
        ExtensionReplyParams => Empty;
}

/// No parameters, or an empty result: `{}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Empty {}

/// A position: a 0-based line and a 0-based UTF-16 column.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Position {
    /// The line.
    pub line: u32,
    /// The column, in UTF-16 code units.
    pub character: u32,
}

/// A range of text, `start` to `end` (exclusive).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Range {
    /// Where it starts.
    pub start: Position,
    /// Where it ends.
    pub end: Position,
}

/// The client of `initialize`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ClientInfo {
    /// Its name (`ned-cli`).
    pub name: String,
    /// Its version.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
}

/// `initialize`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InitializeParams {
    /// The protocol version the client speaks; the server answers with the one it will speak.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<u32>,
    /// Who connects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<ClientInfo>,
    /// `NED_TOKEN`: binds the connection to a terminal or agent session; it can only narrow what the
    /// caller's process ancestry allows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

/// The server of `initialize`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ServerInfo {
    /// `ned`.
    pub name: String,
    /// The editor's version.
    pub version: String,
    /// The instance (`default`, `default-<pid>`).
    pub instance: String,
    /// The editor's process.
    pub pid: u32,
}

/// Who the server takes the caller for.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CallerInfo {
    /// `user`, `job` or `agent`.
    pub class: String,
    /// The profile whose policies apply.
    pub profile: String,
    /// The caller's process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// The agent session, for agents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<u64>,
}

/// What the server offers beyond the methods.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Capabilities {
    /// Whether this caller may call `lua.eval`.
    pub lua: bool,
}

/// `initialize`'s result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InitializeResult {
    /// The protocol version the server speaks on this connection.
    pub protocol_version: u32,
    /// The server.
    pub server: ServerInfo,
    /// The caller, as identified.
    pub caller: CallerInfo,
    /// Every method the server serves, features' included.
    pub methods: Vec<String>,
    /// The events of the ring this server knows of; features may publish others.
    pub events: Vec<String>,
    /// The capabilities.
    pub capabilities: Capabilities,
}

/// `instance.info`'s result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InstanceInfoResult {
    /// The editor's process.
    pub pid: u32,
    /// The editor's version.
    pub version: String,
    /// The instance's name.
    pub instance: String,
    /// The socket it listens on.
    pub socket: String,
}

/// `events.subscribe`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SubscribeParams {
    /// The last sequence number the subscriber saw: the events after it are replayed. When the ring has
    /// dropped any of them, `events.lost` ends the subscription instead. `0` asks for every event since the
    /// server started, which works only until the ring drops its first one. Without it, only new events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<u64>,
    /// Only events whose name is one of these or starts with one followed by `.` (`agent` for
    /// `agent.state_changed`); empty: every event.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub names: Vec<String>,
}

/// `events.subscribe`'s result.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SubscribeResult {
    /// The subscription's id, which its notifications carry.
    pub subscription: u64,
    /// The sequence number of the ring's newest event.
    pub seq: u64,
}

/// `events.unsubscribe`'s parameters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UnsubscribeParams {
    /// The subscription.
    pub subscription: u64,
}

/// `file.open`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileOpenParams {
    /// Whether a trailing line, column or line range in the path is a visit location.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_location: Option<bool>,
    /// The file (absolute).
    pub path: String,
    /// The 0-based line to go to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    /// The 0-based UTF-16 column on that line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub col: Option<u32>,
    /// Whether the editor takes the focus (users only; the default for them).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<bool>,
    /// Where the file shows: `same` (the selected window; a user's default), `other` (another window; an
    /// agent's default) or `popup` (the bottom popup). An agent's file never takes the selected window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
    /// The frame whose selected window is the `same` one (`frame.new`'s answer names it); the focused frame
    /// without it. The call fails once that frame's window is closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<u64>,
    /// Whether the answer waits until the file is read (the default); `false` answers once the buffer
    /// exists and is shown, and reads the file meanwhile (`ned FILE` returns at once).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<bool>,
}

/// `file.open`'s result.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileOpenResult {
    /// The buffer visiting the file.
    pub buffer: u64,
}

/// `file.write`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileWriteParams {
    /// The file (absolute).
    pub path: String,
    /// Its new contents.
    pub text: String,
}

/// `file.write`'s result.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileWriteResult {
    /// The bytes written.
    pub bytes: u64,
}

/// `buffer.list`'s parameters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BufferListParams {
    /// Only the modified buffers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub modified: bool,
}

/// One buffer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BufferInfo {
    /// Its wire id.
    pub buffer: u64,
    /// Its name.
    pub name: String,
    /// The file it visits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Its major mode.
    pub mode: String,
    /// Whether it differs from its file.
    pub modified: bool,
    /// Its revision.
    pub revision: u64,
}

/// `buffer.list`'s result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BufferListResult {
    /// The buffers, in creation order.
    pub buffers: Vec<BufferInfo>,
}

/// A buffer, by id or by the file it visits (one of the two).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BufferTarget {
    /// The buffer's wire id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buffer: Option<u64>,
    /// The file it visits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// `buffer.read`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BufferReadParams {
    /// The buffer's wire id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buffer: Option<u64>,
    /// The file it visits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The first 0-based line to read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_line: Option<u32>,
    /// The line after the last one to read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
}

/// `buffer.read`'s result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BufferReadResult {
    /// The buffer.
    pub buffer: u64,
    /// The file it visits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The revision the text is of.
    pub revision: u64,
    /// Whether it differs from its file.
    pub modified: bool,
    /// The buffer's lines in all.
    pub line_count: u32,
    /// The text read.
    pub text: String,
}

/// One edit: the text that replaces a range.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TextEdit {
    /// The range replaced.
    pub range: Range,
    /// The new text.
    pub text: String,
}

/// `buffer.edit`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BufferEditParams {
    /// The buffer's wire id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buffer: Option<u64>,
    /// The file it visits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The revision the edits are against; another one fails with `conflict` (re-read first). Agents must
    /// give it: their edits may wait for the user while the buffer changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_revision: Option<u64>,
    /// The edits, against that revision's text; they may not overlap. Edits at one position insert their
    /// texts in the order they are given (as LSP's).
    pub edits: Vec<TextEdit>,
}

/// `buffer.edit`'s result.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BufferEditResult {
    /// The buffer's revision after the change.
    pub revision: u64,
    /// Whether the user reviewed the change (an agent's proposal).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reviewed: bool,
}

/// `buffer.save`'s result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BufferSaveResult {
    /// The file written.
    pub path: String,
    /// The revision saved. An edit made during the write is a later one, still unsaved.
    pub revision: u64,
}

/// `buffer.revert`'s result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BufferRevertResult {
    /// Whether the buffer holds its file's text now; `false` when the user kept its edits.
    pub reverted: bool,
    /// The buffer's revision after the call.
    pub revision: u64,
}

/// `buffer.create`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BufferCreateParams {
    /// The text.
    pub text: String,
    /// The buffer's title, `stdin` when left out; made unique when another buffer has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The major mode, by name; when left out, the one the text's first lines select (`#!`,
    /// `-*- mode -*-`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// The buffer's directory (absolute), where its file prompts start: the caller's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

/// `buffer.create`'s result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BufferCreateResult {
    /// The new buffer.
    pub buffer: u64,
    /// Its title.
    pub name: String,
}

/// `directory.get`'s result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DirectoryResult {
    /// The directory (absolute).
    pub path: String,
}

/// A kill's text: `kill.get`'s result and `kill.new`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KillText {
    /// The text.
    pub text: String,
}

/// `selection.get`'s result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SelectionResult {
    /// The focused window's buffer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buffer: Option<u64>,
    /// The file it visits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Every selection (a cursor is an empty range).
    pub ranges: Vec<Range>,
    /// The index of the primary selection.
    pub primary: usize,
    /// The primary selection's text, at most 8 MiB of it.
    pub text: String,
    /// Whether `text` is only the start of a longer selection: read the rest of its range with
    /// `buffer.read`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// `diagnostics.get`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DiagnosticsParams {
    /// Only this file's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Only this severity and worse (`hint`, `info`, `warning`, `error`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<String>,
}

/// One diagnostic.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DiagnosticInfo {
    /// The buffer.
    pub buffer: u64,
    /// The file it visits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Where.
    pub range: Range,
    /// `hint`, `info`, `warning` or `error`.
    pub severity: String,
    /// What.
    pub message: String,
    /// The tool that reported it.
    pub source: String,
    /// The tool's code for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

/// `diagnostics.get`'s result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DiagnosticsResult {
    /// The diagnostics, by buffer and position.
    pub diagnostics: Vec<DiagnosticInfo>,
}

/// One location of `locations.show`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LocationItem {
    /// The file.
    pub path: String,
    /// The 0-based line.
    pub line: u32,
    /// The 0-based UTF-16 column.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub col: Option<u32>,
    /// What is there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// `locations.show`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LocationsParams {
    /// Append to this caller's unfinished result buffer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buffer: Option<u64>,
    /// Further batches will follow.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub more: bool,
    /// Input stopped with this error after the supplied rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The list's title.
    pub title: String,
    /// The locations.
    pub items: Vec<LocationItem>,
}

/// `locations.show`'s result.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LocationsResult {
    /// The buffer showing them.
    pub buffer: u64,
}

/// A command, by name.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CommandName {
    /// Its `noun.verb` name.
    pub name: String,
}

/// One command.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CommandInfo {
    /// Its name.
    pub name: String,
    /// Its description's first line.
    pub doc: String,
    /// Whether agents may run it without asking the user.
    pub agent_safe: bool,
    /// The kinds of the arguments it asks for (`text`, `file`, `buffer`, `yes_no` …), in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
}

/// `command.list`'s result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CommandListResult {
    /// The commands, by name.
    pub commands: Vec<CommandInfo>,
}

/// `command.run`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CommandRunParams {
    /// The command.
    pub name: String,
    /// Its arguments in order (strings, numbers, booleans), instead of asking the user; without them a
    /// command that takes arguments asks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<serde_json::Value>>,
    /// A numeric prefix argument.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<i64>,
    /// Where the command runs: a buffer, a window, or both; without it, the focused window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<CommandContext>,
}

/// Where `command.run` runs a command: in `view` (which must show `buffer` when both are given), else in a
/// window showing `buffer`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CommandContext {
    /// The buffer's wire id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buffer: Option<u64>,
    /// The window's wire id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<u64>,
}

/// `notify.show`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NotifyParams {
    /// The title (at most 80 characters are shown).
    pub title: String,
    /// The body (at most 240 characters are shown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// `info` (the default), `warning` or `error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<String>,
}

/// `notify.show`'s result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NotifyResult {
    /// Whether it was shown.
    pub shown: bool,
    /// Why not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// `prompt.ask`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PromptAskParams {
    /// Who or what asks, shown before the question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The question.
    pub question: String,
    /// The answers to choose from (the answer is one of them); empty: any text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
}

/// The user's answer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PromptAnswer {
    /// The answer (`yes` or `no` for a yes/no question).
    pub answer: String,
}

/// `askpass.read`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AskpassParams {
    /// The program's prompt (`Password for 'https://host':`).
    pub prompt: String,
    /// `password` (masked), `yes_no` or `text`; without it, guessed from the prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// The process id of the program that asks (the helper's parent: the `ssh`, `sudo` or `git`). Once
    /// the user refused its question, its further asks are refused at once, without a prompt: `ssh`
    /// asks again after a refusal (NumberOfPasswordPrompts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asker: Option<u32>,
}

/// Object ids captured by Git's message editor before it starts waiting.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitCommit {
    /// The tree of the index supplied by Git.
    pub tree: String,
    /// The tip at editor launch, absent on an unborn branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// Whether this commit replaces the tip, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amend: Option<bool>,
}

/// `editor.wait`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EditorWaitParams {
    /// The pending commit when Git opens its message for editing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit: Option<GitCommit>,
    /// Whether a trailing line, column or line range in the path is a visit location.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_location: Option<bool>,
    /// The file (absolute, or relative to `cwd`).
    pub path: String,
    /// The 0-based line to start on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    /// The 0-based UTF-16 column on that line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub col: Option<u32>,
    /// The caller's working directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

/// `editor.wait`'s result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EditorWaitResult {
    /// `done` (`C-c C-c`: saved) or `cancelled` (`C-c C-k`, or the buffer was killed).
    pub status: String,
}

/// `lua.eval`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LuaEvalParams {
    /// The chunk.
    pub code: String,
}

/// `lua.eval`'s result.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LuaEvalResult {
    /// The chunk's first value.
    pub value: serde_json::Value,
}

/// An agent session as a caller names it (`agent.*`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum AgentSessionRef {
    /// Its wire id.
    Wire(u64),
    /// Its current name.
    Name(String),
}

/// The parameters of the `agent.*` methods that name one session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentTarget {
    /// The session.
    pub session: AgentSessionRef,
}

/// The session to rename and its new name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentRenameParams {
    /// The session.
    pub session: AgentSessionRef,
    /// The new buffer name, empty for automatic naming.
    pub name: String,
}

/// `agent.start`'s parameters; what they leave out comes from the selected window and the `agents.*` options.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentStartParams {
    /// The agent's kind (`claude`, `codex` …); `agents.default` when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// The directory it runs in (absolute).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Arguments after the kind's program.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// The whole command line, instead of the kind's program and `args`: a call gives one of the two.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub argv: Vec<String>,
    /// `hidden`, `popup`, `window` or `tab` (an agent caller's default: `hidden`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<String>,
    /// Whether the answer waits until the agent is ready (the default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<bool>,
    /// The longest wait, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// `agent.prompt`'s parameters.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentPromptParams {
    /// The session.
    pub session: AgentSessionRef,
    /// The prompt.
    pub text: String,
    /// Whether the answer waits for the agent's turn to end.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wait: bool,
    /// The states that end the wait (idle, done, error or blocked by default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<Vec<String>>,
    /// How long to wait, in milliseconds. Reaching this limit does not cancel the prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// `agent.wait`'s parameters.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentWaitParams {
    /// The session.
    pub session: AgentSessionRef,
    /// The states that end the wait (idle, done, error or blocked by default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<Vec<String>>,
    /// The longest wait, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// `agent.read`'s parameters.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentReadParams {
    /// The session.
    pub session: AgentSessionRef,
    /// `recent` (default) reads terminal rows. `recent-unwrapped` joins soft wraps.
    /// Both read logical transcript lines for ACP. `visible` reads the terminal screen or
    /// the transcript in a visible conversation window. `detection` requires a terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The number of recent rows or transcript lines (80 by default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<u32>,
}

/// `agent.send_keys`'s parameters.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentSendKeysParams {
    /// The session.
    pub session: AgentSessionRef,
    /// The keys: herdr's names (`enter`, `ctrl+c`) or ned's (`RET`, `C-c`).
    pub keys: Vec<String>,
}

/// `agent.report`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentReportParams {
    /// The session (an agent caller's own when left out).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<AgentSessionRef>,
    /// `unknown`, `idle`, `working`, `blocked`, `done` or `error`.
    pub state: String,
    /// Why, for `agents` and `agent.get`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// What a blocked agent needs (`permission` or `input`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_for: Option<String>,
    /// The agent's identifier for this request, when it supplies one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

/// `agent.report_session`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentReportSessionParams {
    /// The session (an agent caller's own when left out).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<AgentSessionRef>,
    /// The agent's own session id.
    pub native_id: String,
    /// The directory it runs in (absolute), where it resumes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

/// `agent.release`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentReleaseParams {
    /// The session (an agent caller's own when left out).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<AgentSessionRef>,
}

/// `agent.hook`'s parameters (`ned hook claude EVENT`). The result is the hook's output object, `{}` when the
/// editor has nothing for the agent.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AgentHookParams {
    /// The agent (`claude`, `codex`).
    pub agent: String,
    /// The hook's event (`UserPromptSubmit`).
    pub event: String,
    /// The hook's input, as the agent wrote it.
    #[serde(default)]
    pub payload: serde_json::Value,
    /// The wire id of the terminal the hook ran in (`NED_TERMINAL`), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<u64>,
}

/// The client and editor must apply the same 256 KiB limit to hook replies.
pub fn hook_reply(text: &str) -> &str {
    let mut end = text.len().min(256 * 1024);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The hook sends this fingerprint of the full reply as `truncated_reply_hash` only when it sends a prefix.
pub fn hook_reply_hash(text: &str) -> String {
    let mut hash = ned_platform::fs::FileHasher::new();
    hash.update(text.as_bytes());
    format!("{:032x}", hash.digest128())
}

/// An agent session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentInfo {
    /// Its wire id.
    pub session: u64,
    /// The agent's kind.
    pub kind: String,
    /// Its current name.
    pub name: String,
    /// `unknown`, `idle`, `working`, `blocked`, `done` or `error`.
    pub state: String,
    /// Why it is in that state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// What the current request needs (`permission` or `input`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_for: Option<String>,
    /// The evidence source (`screen`, `hooks`, `registry`, `acp` or `process`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// `terminal`, `acp` or `external` (outside ned).
    pub surface: String,
    /// The buffer it runs in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buffer: Option<u64>,
    /// Its project's root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// The agent's own session id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_id: Option<String>,
    /// The current turn number, or zero before the first observed turn.
    #[serde(default)]
    pub turn: u64,
    /// The latest request number, or zero before the first request.
    #[serde(default)]
    pub request: u64,
    /// Whether the user has seen its latest state.
    pub seen: bool,
    /// How long it has been in that state, in milliseconds.
    pub since_ms: u64,
    /// The command line that resumes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<Vec<String>>,
    /// Its checkpoints.
    pub checkpoints: u64,
}

/// `agent.list`'s result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentListResult {
    /// The sessions, the most urgent first.
    pub sessions: Vec<AgentInfo>,
}

/// The result of the `agent.*` methods that answer with a session's state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentStateResult {
    /// The session's wire id.
    pub session: u64,
    /// Its state.
    pub state: String,
}

/// `agent.read`'s result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentReadResult {
    /// The text read.
    pub text: String,
}

/// One manifest rule as `agent.explain` reports it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentRuleExplained {
    /// The rule's id.
    pub id: String,
    /// Its priority.
    pub priority: i32,
    /// The region it reads.
    pub region: String,
    /// The state it gives.
    pub state: String,
    /// Whether it matched.
    pub matched: bool,
    /// The region's size, in bytes.
    pub region_bytes: u64,
    /// The region's first 240 characters.
    pub region_preview: String,
}

/// `agent.explain`'s result: what screen detection makes of the session's screen.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentExplainResult {
    /// The manifest's agent.
    pub agent: String,
    /// Where the manifest comes from.
    pub source: String,
    /// The manifest's version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The state detected.
    pub state: String,
    /// What a blocking rule asks for (`permission` or `input`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_for: Option<String>,
    /// The rule that decided it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_rule: Option<String>,
    /// Why no rule decided it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    /// Whether the decision leaves the state as it was.
    pub skip_state_update: bool,
    /// Whether an idle prompt shows.
    pub visible_idle: bool,
    /// Whether a blocker (a question, a permission dialog) shows.
    pub visible_blocker: bool,
    /// Whether a working indicator shows.
    pub visible_working: bool,
    /// Every rule evaluated.
    pub rules: Vec<AgentRuleExplained>,
}

/// `review.propose`'s parameters: the file's new text, or a unified diff of it (`diff -u` or git's, one
/// file), applied where its hunks are now.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReviewProposeParams {
    /// The file (absolute).
    pub path: String,
    /// Its proposed text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// A patch of it, instead of `text`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<String>,
    /// The review's title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// `review.propose`'s result, once the user decided.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReviewProposeResult {
    /// `accepted`, `partial` or `rejected`.
    pub outcome: String,
    /// What the user kept, when `partial`; left out for an agent when the file is kept from agents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// A checkpoint session as a caller names it (`review.open`, `checkpoint.*`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum CheckpointSession {
    /// An agent session's wire id.
    Wire(u64),
    /// The name its checkpoints go under.
    Name(String),
}

/// `review.open`'s parameters. `path` is a directory or a file of the worktree (the selected window's
/// directory when left out); `n` needs `session`, except an agent's, which defaults to its own.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReviewOpenParams {
    /// A directory or a file of the worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The checkpoint's session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<CheckpointSession>,
    /// The checkpoint's number in its session (the newest when left out).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n: Option<u32>,
    /// Whether the answer waits until the review ends, with its summary.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wait: bool,
}

/// `review.open`'s result; the summary's fields only with `wait`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReviewOpenResult {
    /// The review buffer's wire id.
    pub buffer: u64,
    /// Whether the user finished it (`C-c C-c`), rather than aborted it or killed its buffer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished: Option<bool>,
    /// The hunks kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<u64>,
    /// The hunks rejected (put back).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejected: Option<u64>,
    /// The hunks left pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<u64>,
    /// The ref of the `reviewed` checkpoint that finishing took.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed: Option<String>,
}

/// `checkpoint.create`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CheckpointCreateParams {
    /// A directory or a file of the worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Its label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The session it goes under (an agent's own, else the user's, when left out).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<CheckpointSession>,
}

/// A checkpoint, kept in Git under `ref`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CheckpointInfo {
    /// Its ref. Do not build it from the other fields: the session's id is escaped in it.
    #[serde(rename = "ref")]
    pub reference: String,
    /// Its worktree's name.
    pub worktree: String,
    /// Its session's id, not escaped.
    pub session: String,
    /// Its number in the session, from 1.
    pub n: u32,
    /// Its commit.
    pub commit: String,
    /// Its label.
    pub label: String,
    /// When it was taken, in seconds since the Unix epoch.
    pub created: u64,
}

/// `checkpoint.list`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CheckpointListParams {
    /// A directory or a file of the worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Only this session's (every session's when left out).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<CheckpointSession>,
}

/// `checkpoint.list`'s result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CheckpointListResult {
    /// The checkpoints, newest first.
    pub checkpoints: Vec<CheckpointInfo>,
}

/// `checkpoint.diff`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CheckpointDiffParams {
    /// A directory or a file of the worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The checkpoint's session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<CheckpointSession>,
    /// The checkpoint's number in its session (the newest when left out).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n: Option<u32>,
    /// Whether the result carries the patch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub patch: bool,
}

/// A file changed since a checkpoint.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CheckpointDiffFile {
    /// Its path in the worktree.
    pub path: String,
    /// `modified`, `new file`, `deleted`, `renamed` or `unmerged`.
    pub status: String,
    /// The lines added.
    pub added: u64,
    /// The lines removed.
    pub removed: u64,
    /// The patch leaves the file out: it is kept from agents (a key, a `.env` file).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub excluded: bool,
}

/// `checkpoint.diff`'s result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CheckpointDiffResult {
    /// The checkpoint's ref.
    #[serde(rename = "ref")]
    pub reference: String,
    /// The files changed since.
    pub files: Vec<CheckpointDiffFile>,
    /// The patch, when asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<String>,
}

/// `checkpoint.restore`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CheckpointRestoreParams {
    /// A directory or a file of the worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The checkpoint's session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<CheckpointSession>,
    /// The checkpoint's number in its session (the newest when left out).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n: Option<u32>,
    /// The files to put back (every file when empty).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
}

/// `checkpoint.restore`'s result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CheckpointRestoreResult {
    /// The restored checkpoint's ref.
    #[serde(rename = "ref")]
    pub reference: String,
    /// The ref of the checkpoint taken first (`before restore`), which restores this restore.
    pub saved: String,
    /// The files put back.
    pub restored: Vec<String>,
}

pub const EXTENSION_TOKEN_ENV: &str = "NED_EXTENSION_TOKEN";

/// `extension.attach`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExtensionAttachParams {
    /// The token ned gave the extension's process in `NED_EXTENSION_TOKEN`.
    pub token: String,
}

/// The extension a connection is attached to.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExtensionInfo {
    /// Its name, as the user's configuration gave it.
    pub name: String,
    /// The connection was made before ned knew the process as the user's, so the editor classed it as a
    /// job, which may call the extensions' methods only: connect again and attach on the new connection,
    /// whose calls are the user's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reconnect: bool,
}

/// `command.register`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CommandRegisterParams {
    /// Its `noun.verb` name.
    pub name: String,
    /// Its documentation; the first line (at most 80 characters) is its summary.
    pub doc: String,
}

/// `keymap.bind`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KeymapBindParams {
    /// The keys, in `ned.keymap` syntax (`C-c x`).
    pub keys: String,
    /// The command they run.
    pub command: String,
    /// The keymap; `global` when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keymap: Option<String>,
}

/// `option.define`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct OptionDefineParams {
    /// Its `group.name` name.
    pub name: String,
    /// Its documentation.
    pub doc: String,
    /// Its default, which also gives its type: a boolean, an integer, a number, a string or a list of
    /// strings.
    pub default: serde_json::Value,
}

/// An option's value.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct OptionValue {
    /// The value.
    pub value: serde_json::Value,
}

/// What an [`ExtensionCall`] is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ExtensionCallKind {
    /// A call of one of its commands, answered with `extension.reply`.
    #[default]
    Command,
    /// A new value of one of its options, which needs no answer.
    Option,
}

/// What `extension.next` hands an extension: a call of one of its commands (`kind` `command`), which it
/// answers with `extension.reply`, or a new value of one of its options (`option`), which needs no answer.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ExtensionCall {
    /// The call's id, for `extension.reply` (0 for an option's change).
    pub id: u64,
    /// A command's call or an option's change.
    pub kind: ExtensionCallKind,
    /// The command's or the option's name.
    pub name: String,
    /// The option's new value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<serde_json::Value>,
    /// The numeric prefix argument the command was called with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<i64>,
    /// The wire id of the buffer the command was called in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buffer: Option<u64>,
}

/// `extension.reply`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExtensionReplyParams {
    /// The call's id.
    pub id: u64,
    /// A message the editor shows in the echo area.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Why the command failed: the editor shows it as the command's error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_parent_above_the_remote_home_stays_on_the_host() {
        let dir = Path::new("/work");
        let file = Path::new("/ssh:host:~/../shared/notes.txt");
        assert_eq!(absolute_path(file, dir), file);
        assert_eq!(
            absolute_path(Path::new("../shared/notes.txt"), Path::new("/ssh:host:~")),
            file
        );
        let location = Path::new("/ssh:host:~/../shared/notes.txt:42");
        assert_eq!(absolute_named_path(location, dir), location);
    }

    #[test]
    fn hook_replies_fit_the_byte_limit_without_splitting_a_character() {
        let short = "é".repeat(128 * 1024 - 1);
        assert_eq!(hook_reply("ok"), "ok");
        assert_eq!(hook_reply(&format!("{short}界")), short);
        assert_eq!(hook_reply(&format!("{short}é!")), format!("{short}é"));
    }
}
