// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Lua bindings for `ned.agents`, `ned.review` and `ned.checkpoint`.
//! Waits suspend the calling coroutine.

use std::ffi::OsString;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::{self, Either};
use ned_base::{CancelToken, ErrorKind, Kinded, SessionId, WireId};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, Cx};
use ned_lua::LuaModule;
use ned_lua::api::buffer::Buffer;
use ned_lua::error::{ApiError, from_kinded, with_data};
use ned_lua::mlua::serde::SerializeOptions;
use ned_lua::mlua::{self, Lua, LuaSerdeExt, Table, UserData, UserDataMethods};
use ned_lua::module::{in_task, task_cancel};
use serde_json::Value as Json;

use crate::acp;
use crate::api::{self, AgentError, SETTLED, Source};
use crate::detect;
use crate::first_prompt;
use crate::hub::{self, Request, StateReport};
use crate::review;
use crate::session::{AgentState, StateSource, Surface, WaitFor};

const STUBS: &str = r#"
class ned.Agent -- An agent session (`ned.agents`). After an unexpected ACP disconnect the session remains available until its conversation closes or reconnects.
fn ned.Agent:id(): integer -- Its wire id, as events and ned-api name it.
fn ned.Agent:name(): string? -- Its current name, nil once the session is removed.
fn ned.Agent:rename(name: string): string -- Renames its buffer. An empty name restores automatic naming.
fn ned.Agent:info(): table? -- Returns `agent.get` details, including the ACP native session id when known. Returns nil once the session is removed.
fn ned.Agent:state(): "unknown"|"idle"|"working"|"blocked"|"done"|"error"|nil -- Its state, nil once the session is removed.
fn ned.Agent:buffer(): ned.Buffer? -- Its terminal or ACP conversation buffer, nil for an external agent.
afn ned.Agent:prompt(text: string, opts?: {wait?: boolean, until_state?: string|string[], timeout_ms?: integer}): string -- Sends or queues an ACP prompt. Terminals get the text then Enter 300 ms later. Refused while blocked. With `wait`, returns the state reached by this prompt. Reaching `timeout_ms` does not cancel the prompt. A terminal that fails to become ready drops the unsent prompt.
afn ned.Agent:wait(opts?: {until_state?: string|string[], timeout_ms?: integer}): string -- Waits for the session to reach a requested state (idle, done, error or blocked by default), across turns.
afn ned.Agent:read(opts?: {source?: "visible"|"recent"|"recent-unwrapped"|"detection", lines?: integer}): string -- Reads the terminal or ACP transcript without the draft. For ACP both recent sources read logical lines (last 80 by default), `visible` requires an open window and `detection` requires a terminal.
fn ned.Agent:send_keys(keys: string|string[]) -- Sends checked keys to a terminal agent.
fn ned.Agent:cancel() -- Interrupts the turn. In ACP this can also stop startup, login or a setting change, or dismiss pending questions. Queued prompts stay unsent. The editor keeps drafts and attachments.
fn ned.Agent:kill() -- Ends the agent and any terminal ned started for it. An ACP conversation buffer stays open.
fn ned.Agent:report(spec: {state: string, source?: "hooks"|"registry", reason?: string, wait_for?: "permission"|"input", request_id?: string}) -- Reports its state as a source would.
afn ned.Agent:explain(): table -- Explains screen detection for a terminal agent.
fn ned.agents.list(): table[] -- Every session, the most urgent first.
fn ned.agents.get(session: integer|string): ned.Agent? -- The session of a wire id or a buffer name.
fn ned.agents.of(buffer: ned.Buffer): ned.Agent? -- The session running in a buffer.
fn ned.agents.current(): ned.Agent? -- The session commands act on from the selected window.
fn ned.agents.kinds(): string[] -- The agents ned knows.
afn ned.agents.start(spec?: {kind?: string, cwd?: string, project?: string, argv?: string[], placement?: "window"|"popup"|"tab"|"hidden", wait?: boolean, timeout_ms?: integer}): ned.Agent -- Starts an agent in a terminal (`argv` replaces its own program; the kind, directory and placement default to `agents.default`, the current buffer's directory and `agents.placement`); waits until it is ready unless `wait` is false. An agent that is not ready in time keeps running: the error's `data.session` is its id, for `ned.agents.get`.
fn ned.agents.external(spec: {kind: string, native_id: string, project?: string}): ned.Agent -- Records a session that runs outside ned.
afn ned.agents.manifest(source: string): string -- Adds a detection manifest (TOML), replacing one of its id; returns the id. Its optional `[reply]` table lets `agents.insert_reply` cut out the last reply: `start` matches the sign before a reply, whose other lines are indented to match; `end` lists patterns of indented lines below a reply that are not part of it; `skip` patterns of blocks that are no replies; `prompt` matches the sign before a prompt you sent; `over` lists patterns of the line that says a turn is over (blocks after the turn's reply are then no replies); `working` patterns of a status line that shows the agent at work; `covered` patterns of lines that show the view is scrolled back; `full_screen = true` allows it for an agent that fills the whole terminal.
afn ned.agents.detect(spec: {kind: string, screen: string, title?: string, progress?: string}): table -- Explains what an agent's manifest makes of a screen.
fn ned.agents.notifications(): table[] -- The desktop notifications sent ({summary, body, urgency}), oldest first.
"#;

const REVIEW_STUBS: &str = r#"
afn ned.review.propose(spec: {path: string, text?: string, patch?: string, title?: string}): {outcome: "accepted"|"partial"|"rejected", text?: string} -- Proposes a file's new text (or a patch of it) for review and waits for the user's decision; `partial` gives the text they kept.
afn ned.review.open(spec?: {path?: string, session?: ned.Agent|string, n?: integer, wait?: boolean}): table -- Shows the review of a checkpoint's changes (by default the newest of `session`, or without one the newest of every session); with `wait`, returns its summary once it ends.
"#;

const CHECKPOINT_STUBS: &str = r#"
afn ned.checkpoint.create(spec?: {path?: string, label?: string, session?: ned.Agent|string}): {ref: string, worktree: string, session: string, n: integer, commit: string, label: string, created: integer} -- Takes a checkpoint of the worktree `path` (the current buffer's by default) is in: every file, untracked ones included, the index untouched.
afn ned.checkpoint.list(spec?: {path?: string, session?: ned.Agent|string}): {checkpoints: table[]} -- The worktree's checkpoints, newest first.
afn ned.checkpoint.diff(spec?: {path?: string, session?: ned.Agent|string, n?: integer, patch?: boolean}): table -- The files changed since a checkpoint (the newest by default), and with `patch` the patch.
afn ned.checkpoint.restore(spec?: {path?: string, session?: ned.Agent|string, n?: integer, paths?: string[]}): table -- Puts files (every file by default) back as they were at a checkpoint, taking one of the worktree first (`saved`).
"#;

struct AgentsModule;

struct ReviewModule;

struct CheckpointModule;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Agent(SessionId);

fn door(lua: &Lua) -> mlua::Result<AsyncCx> {
    ned_lua::module::core(lua)
}

fn update<R>(lua: &Lua, f: impl FnOnce(&mut Cx<'_>) -> Result<R, CmdError>) -> mlua::Result<R> {
    door(lua)?.update(f).map_err(from_kinded)?.map_err(from_kinded)
}

fn to_lua(lua: &Lua, json: &Json) -> mlua::Result<mlua::Value> {
    let options = SerializeOptions::new()
        .serialize_none_to_null(false)
        .serialize_unit_to_null(false);
    lua.to_value_with(json, options)
}

fn state_names(value: Option<mlua::Value>, default: &[AgentState]) -> mlua::Result<Vec<AgentState>> {
    let names: Vec<String> = match value {
        None | Some(mlua::Value::Nil) => return Ok(default.to_vec()),
        Some(mlua::Value::String(name)) => vec![name.to_str()?.to_owned()],
        Some(mlua::Value::Table(list)) => list.sequence_values::<String>().collect::<mlua::Result<_>>()?,
        Some(_) => return Err(mlua::Error::runtime("until_state is a state or a list of them")),
    };
    if names.is_empty() {
        return Ok(default.to_vec());
    }
    names
        .iter()
        .map(|n| AgentState::parse(n).ok_or_else(|| mlua::Error::runtime(format!("no agent state `{n}`"))))
        .collect()
}

fn limit(ms: Option<u64>) -> Option<Duration> {
    ms.map(Duration::from_millis)
}

fn agent_error(err: AgentError) -> mlua::Error {
    mlua::Error::external(ApiError::new(err.kind(), err.cmd().to_string()))
}

fn key_names(keys: mlua::Value) -> mlua::Result<Vec<String>> {
    match keys {
        mlua::Value::String(keys) => Ok(keys.to_str()?.split_whitespace().map(str::to_owned).collect()),
        mlua::Value::Table(list) => list.sequence_values::<String>().collect(),
        _ => Err(mlua::Error::runtime("send_keys takes keys or a list of them")),
    }
}

impl UserData for Agent {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(
            mlua::MetaMethod::Eq,
            |_, this, other: mlua::UserDataRef<Agent>| Ok(this.0 == other.0),
        );
        methods.add_method("id", |_, this, ()| Ok(this.0.to_wire()));
        methods.add_method("name", |lua, this, ()| {
            update(lua, |cx| Ok(hub::name_of(cx.editor(), this.0)))
        });
        methods.add_method("rename", |lua, this, name: String| {
            update(lua, |cx| api::rename(cx, this.0, &name).map(|s| s.to_string()))
        });
        methods.add_method("info", |lua, this, ()| {
            let core = door(lua)?;
            let now = core.services().clock.now();
            let info = core
                .read(|r| hub::session_ref(r.editor(), this.0).map(|s| api::describe(r.editor(), s, now)))
                .map_err(from_kinded)?;
            info.map(|json| to_lua(lua, &json)).transpose()
        });
        methods.add_method("state", |lua, this, ()| {
            door(lua)?
                .read(|r| hub::state_of(r.editor(), this.0).map(AgentState::name))
                .map_err(from_kinded)
        });
        methods.add_method("buffer", |lua, this, ()| {
            door(lua)?
                .read(|r| {
                    hub::surface_of(r.editor(), this.0)
                        .and_then(Surface::buffer)
                        .map(Buffer::new)
                })
                .map_err(from_kinded)
        });
        methods.add_async_method(
            "prompt",
            |lua, this, (text, opts): (String, Option<Table>)| async move {
                let (until, ms) = match &opts {
                    Some(opts) => {
                        let until = if opts.get::<Option<bool>>("wait")?.unwrap_or(false) {
                            Some(state_names(opts.get("until_state")?, &SETTLED)?)
                        } else {
                            None
                        };
                        (until, opts.get("timeout_ms")?)
                    }
                    None => (None, None),
                };
                let core = door(&lua)?;
                let task = task_cancel(&lua)?;
                let cancel = CancelToken::detached();
                let send =
                    api::send_prompt(&core, this.0, &text, until.as_deref(), limit(ms), cancel.clone());
                let state = tokio::select! {
                    biased;
                    () = task.cancelled() => {
                        core.update(|cx| {
                            if acp::session::buffer_of(cx.editor(), this.0).is_some() {
                                acp::prompt::discard(cx, this.0, &cancel);
                            } else {
                                first_prompt::discard(cx.editor(), this.0, &cancel);
                            }
                        }).map_err(from_kinded)?;
                        return Err(agent_error(CmdError::Cancelled.into()));
                    }
                    result = send => result.map_err(agent_error)?,
                };
                Ok(state.name())
            },
        );
        methods.add_async_method("wait", |lua, this, opts: Option<Table>| async move {
            let (until, ms) = match &opts {
                Some(opts) => (
                    state_names(opts.get("until_state")?, &SETTLED)?,
                    opts.get("timeout_ms")?,
                ),
                None => (SETTLED.to_vec(), None),
            };
            let core = door(&lua)?;
            let task = task_cancel(&lua)?;
            let state = tokio::select! {
                biased;
                () = task.cancelled() => return Err(agent_error(CmdError::Cancelled.into())),
                result = api::wait(&core, this.0, &until, limit(ms)) => result.map_err(agent_error)?,
            };
            Ok(state.name())
        });
        methods.add_async_method("read", |lua, this, opts: Option<Table>| async move {
            let (name, lines) = match &opts {
                Some(opts) => (
                    opts.get::<Option<String>>("source")?,
                    opts.get::<Option<u32>>("lines")?,
                ),
                None => (None, None),
            };
            let name = name.as_deref().unwrap_or("recent");
            let source = Source::named(name, lines)
                .ok_or_else(|| mlua::Error::runtime(format!("no source `{name}`")))?;
            let core = door(&lua)?;
            api::read(&core, this.0, source).await.map_err(from_kinded)
        });
        methods.add_method("send_keys", |lua, this, keys: mlua::Value| {
            let keys = key_names(keys)?;
            update(lua, |cx| api::send_keys(cx, this.0, &keys))
        });
        methods.add_method("cancel", |lua, this, ()| {
            update(lua, |cx| hub::cancel(cx, this.0))
        });
        methods.add_method("kill", |lua, this, ()| update(lua, |cx| hub::kill(cx, this.0)));
        methods.add_method("report", |lua, this, spec: Table| {
            let state: String = spec.get("state")?;
            let state = AgentState::parse(&state)
                .ok_or_else(|| mlua::Error::runtime(format!("no agent state `{state}`")))?;
            let source = match spec.get::<Option<String>>("source")? {
                None => StateSource::Hooks,
                Some(name) => StateSource::parse(&name)
                    .filter(|s| matches!(s, StateSource::Hooks | StateSource::Registry))
                    .ok_or_else(|| mlua::Error::runtime(format!("no reporting source `{name}`")))?,
            };
            let wait = spec.get::<Option<String>>("wait_for")?;
            let wait_for = WaitFor::reported(state, wait.as_deref()).map_err(mlua::Error::runtime)?;
            let request_id = spec.get::<Option<String>>("request_id")?.map(Arc::from);
            let reason = spec.get::<Option<String>>("reason")?.map(Arc::from);
            update(lua, |cx| {
                hub::report_request(
                    cx,
                    StateReport {
                        session: this.0,
                        source,
                        state,
                        reason,
                    },
                    wait_for,
                    request_id,
                )
            })
        });
        methods.add_async_method("explain", |lua, this, ()| async move {
            let core = door(&lua)?;
            let explained = detect::explain_session(&core, this.0)
                .await
                .map_err(from_kinded)?;
            to_lua(&lua, &explained.to_json())
        });
    }
}

fn list(lua: &Lua, (): ()) -> mlua::Result<Vec<mlua::Value>> {
    let core = door(lua)?;
    let now = core.services().clock.now();
    let all = core
        .read(|r| {
            let ed = r.editor();
            hub::sessions(ed)
                .iter()
                .map(|s| api::describe(ed, s, now))
                .collect::<Vec<_>>()
        })
        .map_err(from_kinded)?;
    all.iter().map(|json| to_lua(lua, json)).collect()
}

fn get(lua: &Lua, session: mlua::Value) -> mlua::Result<Option<Agent>> {
    let named = match session {
        mlua::Value::Integer(n) => api::SessionRef::Wire(u64::try_from(n).unwrap_or_default()),
        mlua::Value::String(s) => api::SessionRef::Name(s.to_str()?.to_owned()),
        _ => return Err(mlua::Error::runtime("a session is a wire id or a name")),
    };
    door(lua)?
        .read(|r| api::resolve(r.editor(), &named).map(Agent))
        .map_err(from_kinded)
}

fn of(lua: &Lua, buffer: mlua::UserDataRef<Buffer>) -> mlua::Result<Option<Agent>> {
    let b = buffer.id();
    door(lua)?
        .read(|r| hub::session_in(r.editor(), b).map(Agent))
        .map_err(from_kinded)
}

fn current(lua: &Lua, (): ()) -> mlua::Result<Option<Agent>> {
    door(lua)?
        .update(|cx| {
            let ed = cx.editor();
            let view = ed.focused_frame().and_then(|f| ed.focused_view(f))?;
            let buffer = ed.views.get(view)?.buffer;
            hub::current(ed, view, buffer).map(Agent)
        })
        .map_err(from_kinded)
}

fn kinds(lua: &Lua, (): ()) -> mlua::Result<Vec<String>> {
    door(lua)?
        .read(|r| detect::labels(r.editor()).iter().map(|k| k.to_string()).collect())
        .map_err(from_kinded)
}

async fn start(lua: Lua, spec: Option<Table>) -> mlua::Result<Agent> {
    let spec = match spec {
        Some(spec) => spec,
        None => lua.create_table()?,
    };
    let core = door(&lua)?;
    let argv: Vec<OsString> = match spec.get::<Option<Table>>("argv")? {
        Some(words) => words
            .sequence_values::<String>()
            .map(|w| w.map(OsString::from))
            .collect::<mlua::Result<_>>()?,
        None => Vec::new(),
    };
    let placement = match spec.get::<Option<String>>("placement")? {
        Some(name) => Some(
            hub::placement_named(&name)
                .ok_or_else(|| mlua::Error::runtime(format!("no placement `{name}`")))?,
        ),
        None => None,
    };
    let request = Request {
        kind: spec.get::<Option<String>>("kind")?.map(Arc::from),
        argv,
        cwd: spec.get::<Option<String>>("cwd")?.map(PathBuf::from),
        project: spec.get::<Option<String>>("project")?.map(PathBuf::from),
        placement,
    };
    let timeout: Option<u64> = spec.get("timeout_ms")?;
    let ready = spec
        .get::<Option<bool>>("wait")?
        .unwrap_or(true)
        .then(|| limit(timeout).unwrap_or(api::READY_TIMEOUT));
    let spec = core
        .read(|r| hub::spec_for(r.editor(), request))
        .map_err(from_kinded)?
        .map_err(from_kinded)?;
    // Reject waits outside a task before launching the agent.
    let cancel = if ready.is_some() || in_task(&lua)? {
        Some(task_cancel(&lua)?)
    } else {
        None
    };
    if cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
        return Err(mlua::Error::external(ApiError::new(
            ErrorKind::Cancelled,
            "cancelled",
        )));
    }
    let id = update(&lua, |cx| api::launch(cx, spec, None))?;
    let (Some(limit), Some(cancel)) = (ready, cancel) else {
        return Ok(Agent(id));
    };
    let waited = match future::select(pin!(api::ready(&core, id, limit)), pin!(cancel.cancelled())).await {
        Either::Left((waited, _)) => waited,
        Either::Right(_) => Err(CmdError::Cancelled.into()),
    };
    if let Err(err) = waited {
        return Err(not_ready(&lua, id, err)?);
    }
    Ok(Agent(id))
}

/// Match `agent.start` so Lua can recover the running session via `err.data.session`.
fn not_ready(lua: &Lua, id: SessionId, err: AgentError) -> mlua::Result<mlua::Error> {
    let data = api::with_session(err.rpc(), id).data.unwrap_or_default();
    let error = ApiError::new(err.kind(), err.cmd().to_string());
    with_data(lua, error, to_lua(lua, &data)?)
}

fn external(lua: &Lua, spec: Table) -> mlua::Result<Agent> {
    let kind: String = spec.get("kind")?;
    let native: String = spec.get("native_id")?;
    let project = spec.get::<Option<String>>("project")?.map(PathBuf::from);
    update(lua, |cx| {
        Ok(Agent(hub::register_external(cx, &kind, &native, project)))
    })
}

async fn manifest(lua: Lua, source: String) -> mlua::Result<String> {
    let core = door(&lua)?;
    let unit = ned_lua::module::registrar(&lua, |reg| reg.unit())?;
    let id = detect::register_manifest(&core, source, Some(unit), task_cancel(&lua)?)
        .await
        .map_err(from_kinded)?;
    Ok(id.to_string())
}

async fn detect_text(lua: Lua, spec: Table) -> mlua::Result<mlua::Value> {
    let kind: String = spec.get("kind")?;
    let screen: String = spec.get("screen")?;
    let title = spec.get::<Option<String>>("title")?.unwrap_or_default();
    let core = door(&lua)?;
    let progress = spec.get::<Option<String>>("progress")?.unwrap_or_default();
    let explained = detect::explain_text(&core, &kind, screen, title, progress)
        .await
        .map_err(from_kinded)?;
    to_lua(&lua, &explained.to_json())
}

fn notifications(lua: &Lua, (): ()) -> mlua::Result<Vec<Table>> {
    let sent = door(lua)?
        .read(|r| crate::notify::sent(r.editor()))
        .map_err(from_kinded)?;
    sent.iter()
        .map(|note| {
            let t = lua.create_table()?;
            t.set("summary", note.summary.as_str())?;
            t.set("body", note.body.as_str())?;
            t.set("urgency", format!("{:?}", note.urgency).to_lowercase())?;
            Ok(t)
        })
        .collect()
}

impl LuaModule for AgentsModule {
    fn name(&self) -> &'static str {
        "agents"
    }

    fn build(&self, lua: &Lua, table: &Table) -> mlua::Result<()> {
        table.set("list", lua.create_function(list)?)?;
        table.set("get", lua.create_function(get)?)?;
        table.set("of", lua.create_function(of)?)?;
        table.set("current", lua.create_function(current)?)?;
        table.set("kinds", lua.create_function(kinds)?)?;
        table.set("start", lua.create_async_function(start)?)?;
        table.set("external", lua.create_function(external)?)?;
        table.set("manifest", lua.create_async_function(manifest)?)?;
        table.set("detect", lua.create_async_function(detect_text)?)?;
        table.set("notifications", lua.create_function(notifications)?)?;
        Ok(())
    }

    fn stubs(&self) -> &'static str {
        STUBS
    }
}

/// Convert agent handles to wire IDs without changing the caller's table.
fn params_of(lua: &Lua, spec: Option<Table>) -> mlua::Result<Json> {
    let Some(spec) = spec else {
        return Ok(Json::Object(serde_json::Map::new()));
    };
    let copy = lua.create_table()?;
    for pair in spec.pairs::<mlua::Value, mlua::Value>() {
        let (key, value) = pair?;
        match value.as_userdata().and_then(|u| u.borrow::<Agent>().ok()) {
            Some(agent) => copy.raw_set(key, agent.0.to_wire())?,
            None => copy.raw_set(key, value)?,
        }
    }
    lua.from_value(mlua::Value::Table(copy))
}

fn method(lua: &Lua, name: &'static str) -> mlua::Result<mlua::Function> {
    lua.create_async_function(move |lua, spec: Option<Table>| async move {
        let core = door(&lua)?;
        let params = params_of(&lua, spec)?;
        let answer = review::api::call_as_user(&core, name, params)
            .await
            .map_err(|err| mlua::Error::external(ApiError::new(err.kind(), err.message)))?;
        to_lua(&lua, &answer)
    })
}

impl LuaModule for ReviewModule {
    fn name(&self) -> &'static str {
        "review"
    }

    fn build(&self, lua: &Lua, table: &Table) -> mlua::Result<()> {
        table.set("propose", method(lua, "review.propose")?)?;
        table.set("open", method(lua, "review.open")?)
    }

    fn stubs(&self) -> &'static str {
        REVIEW_STUBS
    }
}

impl LuaModule for CheckpointModule {
    fn name(&self) -> &'static str {
        "checkpoint"
    }

    fn build(&self, lua: &Lua, table: &Table) -> mlua::Result<()> {
        table.set("create", method(lua, "checkpoint.create")?)?;
        table.set("list", method(lua, "checkpoint.list")?)?;
        table.set("diff", method(lua, "checkpoint.diff")?)?;
        table.set("restore", method(lua, "checkpoint.restore")?)
    }

    fn stubs(&self) -> &'static str {
        CHECKPOINT_STUBS
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    ned_lua::module::register(reg, AgentsModule)?;
    ned_lua::module::register(reg, ReviewModule)?;
    ned_lua::module::register(reg, CheckpointModule)
}
