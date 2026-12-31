// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `agent.hook` receives Claude Code and Codex events. Hooks speak for the caller's own session.
//! The thin client fails open so a hook failure cannot block the agent.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use futures_util::future::BoxFuture;
use ned_api::methods::{ApiMethod, Exec, MethodCx, MethodSpec, encode, erase, failure, gone};
use ned_api::server::policy::Policy;
use ned_api_proto::methods::{hook_reply, hook_reply_hash};
use ned_base::{CallerId, CancelToken, SessionId, TermId, WireId};
use ned_core::edit::open_tx::Origin;
use ned_core::files::attribution::{self, Claimant};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_rpc::{RawJson, RpcError};
use rustc_hash::FxHashMap;
use serde::Deserialize;
use serde_json::{Value as Json, json};

use crate::detect;
use crate::hub::{self, StateReport};
use crate::review::checkpoint;
use crate::session::{AgentState, StateSource, Surface, WaitFor};

pub const METHOD: &str = "agent.hook";

#[derive(Clone, Debug, Deserialize)]
pub struct HookParams {
    pub agent: String,
    pub event: String,
    #[serde(default)]
    pub payload: Json,
    #[serde(default)]
    pub terminal: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    State(AgentState, Option<String>),
    Checkpoint(String),
    Wrote(Vec<PathBuf>),
    End,
    Nothing,
}

const WRITING_TOOLS: [&str; 4] = ["Edit", "Write", "MultiEdit", "NotebookEdit"];

fn field<'a>(payload: &'a Json, name: &str) -> Option<&'a str> {
    payload.get(name)?.as_str().filter(|s| !s.is_empty())
}

fn permission_reason(payload: &Json) -> Option<String> {
    let tool = field(payload, "tool_name")?;
    let input = payload.get("tool_input");
    let target = input.and_then(|i| {
        ["file_path", "notebook_path", "command", "url", "pattern"]
            .iter()
            .find_map(|key| field(i, key))
    });
    Some(match target {
        Some(target) => {
            let short = Path::new(target)
                .file_name()
                .filter(|_| !target.contains(' '))
                .map_or_else(|| target.to_owned(), |n| n.to_string_lossy().into_owned());
            format!("{tool} {short}")
        }
        None => tool.to_owned(),
    })
}

fn written(payload: &Json) -> Vec<PathBuf> {
    if !field(payload, "tool_name").is_some_and(|t| WRITING_TOOLS.contains(&t)) {
        return Vec::new();
    }
    let mut paths: Vec<PathBuf> = [
        payload.get("tool_input").and_then(|i| field(i, "file_path")),
        payload.get("tool_input").and_then(|i| field(i, "notebook_path")),
        payload.get("tool_response").and_then(|r| field(r, "filePath")),
    ]
    .into_iter()
    .flatten()
    .map(PathBuf::from)
    .filter(|p| p.is_absolute())
    .collect();
    let mut seen = std::collections::HashSet::new();
    paths.retain(|path| seen.insert(path.clone()));
    paths
}

pub fn effect(event: &str, payload: &Json) -> Effect {
    match event {
        "SessionStart" => Effect::State(AgentState::Idle, None),
        "UserPromptSubmit" => Effect::Checkpoint(field(payload, "prompt").unwrap_or("prompt").to_owned()),
        "PermissionRequest" => Effect::State(AgentState::Blocked, permission_reason(payload)),
        "Notification" if field(payload, "notification_type") == Some("permission_prompt") => {
            Effect::State(AgentState::Blocked, field(payload, "message").map(str::to_owned))
        }
        "PostToolUse" => Effect::Wrote(written(payload)),
        "Stop" => Effect::State(AgentState::Done, None),
        "StopFailure" => {
            // An object's keys sorted: the same error in another key order is the same reason, and
            // reports no change of state.
            let error = payload.get("error").map(|e| match e.as_str() {
                Some(text) => text.to_owned(),
                None => {
                    let mut e = e.clone();
                    e.sort_all_objects();
                    e.to_string()
                }
            });
            Effect::State(AgentState::Error, error)
        }
        "SessionEnd" => Effect::End,
        _ => Effect::Nothing,
    }
}

#[derive(Default)]
struct Replies(FxHashMap<SessionId, Reply>);

enum Reply {
    Complete(Arc<str>),
    Truncated { prefix: Arc<str>, hash: String },
}

fn cached_reply(ed: &Editor, id: SessionId) -> Option<&Reply> {
    ed.ext.get::<Replies>()?.0.get(&id)
}

pub fn last_reply(ed: &Editor, id: SessionId) -> Option<Arc<str>> {
    match cached_reply(ed, id)? {
        Reply::Complete(text) => Some(Arc::clone(text)),
        Reply::Truncated { .. } => None,
    }
}

/// A transcript can lag behind the hook, even by a reply with the same opening.
pub(crate) fn resolve_reply(
    ed: &Editor,
    id: SessionId,
    read: Option<Arc<str>>,
) -> Result<Option<Arc<str>>, CmdError> {
    match cached_reply(ed, id) {
        None => Ok(read),
        Some(Reply::Complete(text)) => Ok(Some(Arc::clone(text))),
        Some(Reply::Truncated { prefix, hash }) => read
            .filter(|text| {
                text.len() > prefix.len()
                    && text.starts_with(prefix.as_ref())
                    && hook_reply_hash(text) == *hash
            })
            .map(Some)
            .ok_or_else(|| CmdError::user("The full Claude reply is unavailable")),
    }
}

fn remember_reply(ed: &mut Editor, id: SessionId, reply: &str, truncated_hash: Option<&str>) {
    let prefix = hook_reply(reply);
    let hash = if prefix.len() < reply.len() {
        Some(hook_reply_hash(reply))
    } else {
        truncated_hash.map(str::to_owned)
    };
    let saved = match hash {
        Some(hash) => Reply::Truncated {
            prefix: Arc::from(prefix),
            hash,
        },
        None => Reply::Complete(Arc::from(reply)),
    };
    ed.ext.get_or_default::<Replies>().0.insert(id, saved);
}

pub(crate) fn forget_reply(ed: &mut Editor, id: SessionId) {
    if let Some(replies) = ed.ext.get_mut::<Replies>() {
        replies.0.remove(&id);
    }
}

#[derive(Clone, Copy, Debug)]
struct HookCaller {
    caller: CallerId,
    session: Option<SessionId>,
}

fn session_of(cx: &mut Cx<'_>, p: &HookParams, from: HookCaller) -> Option<SessionId> {
    let native = field(&p.payload, "session_id");
    let cwd = field(&p.payload, "cwd").map(Path::new);
    let ed = cx.editor();
    let terminal = p
        .terminal
        .and_then(TermId::from_wire)
        .and_then(|t| super::terminal_buffer(ed, t));
    let kind = detect::label(ed, &p.agent).unwrap_or_else(|| Arc::from(p.agent.as_str()));
    // An authenticated process must never write to the session that replaced it.
    if from.session.is_some_and(|id| !hub::live_kind(ed, id, &kind)) {
        return None;
    }
    let found = from
        .session
        .or_else(|| native.and_then(|n| hub::find_native(ed, &kind, n)))
        .or_else(|| {
            terminal
                .and_then(|b| hub::session_in(ed, b))
                .filter(|&id| hub::live_kind(ed, id, &kind))
        });
    let id = match (found, native) {
        (Some(id), _) => id,
        (None, Some(native)) if p.terminal.is_none() => {
            let project = cwd
                .filter(|dir| dir.is_absolute())
                .and_then(|dir| hub::project_of(cx.editor(), dir));
            hub::register_external(cx, &p.agent, native, project)
        }
        (None, _) => {
            // The hook may arrive before detection identifies the agent.
            if let Some(b) = terminal {
                detect::recheck(cx, b);
            }
            return None;
        }
    };
    if hub::surface_of(cx.editor(), id) == Some(Surface::External)
        && let Some(dir) = cwd.and_then(|dir| hub::reported_cwd(cx.editor(), Some(id), dir))
    {
        hub::set_cwd(cx, id, &dir);
    }
    if let Some(native) = native {
        hub::link_native(cx, id, native);
    }
    Some(id)
}

async fn handle(
    core: AsyncCx,
    p: HookParams,
    from: HookCaller,
    cancel: CancelToken,
) -> Result<Json, CmdError> {
    let effect = effect(&p.event, &p.payload);
    if effect == Effect::Nothing {
        return Ok(json!({}));
    }
    let session = core.update(|cx| {
        let session = session_of(cx, &p, from);
        if let (Effect::Checkpoint(_), Some(id)) = (&effect, session) {
            hub::begin_prompt(cx.editor(), id, cancel.clone());
        }
        session
    })?;
    let report = |core: &AsyncCx, state: AgentState, reason: Option<String>| -> Result<(), CmdError> {
        let Some(session) = session else {
            return Ok(());
        };
        core.update(|cx| {
            hub::report_request(
                cx,
                StateReport {
                    session,
                    source: StateSource::Hooks,
                    state,
                    reason: reason.map(|r| Arc::from(r.as_str())),
                },
                WaitFor::Permission,
                field(&p.payload, "tool_use_id")
                    .filter(|_| state == AgentState::Blocked)
                    .map(Arc::from),
            )
        })?
    };
    // A turn without a reply must leave nothing stale for `agents.insert_reply`.
    let stopped = matches!(p.event.as_str(), "Stop" | "StopFailure");
    if let (true, Some(id)) = (stopped || p.event == "UserPromptSubmit", session) {
        let reply = field(&p.payload, "last_assistant_message").filter(|_| stopped);
        core.update(|cx| match reply {
            Some(reply) => remember_reply(cx.editor(), id, reply, field(&p.payload, "truncated_reply_hash")),
            None => forget_reply(cx.editor(), id),
        })?;
    }
    match effect {
        Effect::State(state, reason) => report(&core, state, reason)?,
        Effect::Checkpoint(prompt) => {
            report(&core, AgentState::Working, None)?;
            if let (Some(id), Some(typed)) = (session, field(&p.payload, "prompt")) {
                core.update(|cx| crate::list::note_prompt(cx, id, typed))?;
            }
            let cwd = field(&p.payload, "cwd").map(Path::new);
            take_checkpoint(&core, session, cwd, &prompt, cancel).await?;
        }
        Effect::Wrote(paths) => {
            // A tool ran, so clear any permission block the hooks reported.
            report(&core, AgentState::Working, None)?;
            let by = session.map_or(Claimant::Api(from.caller), Claimant::Agent);
            core.update(|cx| {
                let now = SystemTime::now();
                for path in &paths {
                    attribution::claim(cx.editor(), path, by, now);
                }
            })?;
        }
        Effect::End => {
            if let Some(session) = session {
                core.update(|cx| {
                    forget_reply(cx.editor(), session);
                    hub::end(cx, session);
                })?;
            }
        }
        Effect::Nothing => {}
    }
    Ok(json!({}))
}

/// A turn can run in a different worktree from the session's project.
fn checkpoint_dir(ed: &Editor, session: Option<SessionId>, cwd: Option<&Path>) -> Option<PathBuf> {
    cwd.and_then(|dir| hub::reported_cwd(ed, session, dir))
        .map(|dir| dir.into_owned())
        .or_else(|| hub::session_ref(ed, session?)?.project.clone())
}

pub(crate) async fn take_checkpoint(
    core: &AsyncCx,
    session: Option<SessionId>,
    cwd: Option<&Path>,
    prompt: &str,
    cancel: CancelToken,
) -> Result<(), CmdError> {
    let Some(dir) = core.read(|r| checkpoint_dir(r.editor(), session, cwd))? else {
        return Ok(());
    };
    cancel.check()?;
    let service = core.update(checkpoint::git_service)?;
    let repo = match service.open_cancellable(&dir, &cancel).await {
        Ok(repo) => repo,
        Err(ned_git::GitError::NotARepository(_)) => return Ok(()),
        Err(err) => return Err(checkpoint::git_error(err)),
    };
    checkpoint::take(core, &repo, session, prompt, cancel).await?;
    Ok(())
}

struct HookMethod;

impl ApiMethod for HookMethod {
    fn spec(&self) -> MethodSpec {
        MethodSpec {
            name: METHOD,
            doc: "Report an agent's hook (`ned hook claude EVENT`): its event and its JSON input.",
            exec: Exec::Task,
            mutates: false,
            agent: Policy::Allow,
        }
    }

    fn call(&self, cx: MethodCx, params: Option<RawJson>) -> BoxFuture<'static, Result<RawJson, RpcError>> {
        Box::pin(async move {
            let p: HookParams = cx.offload.params(params, &cx.cancel).await?;
            let from = HookCaller {
                caller: cx.caller.id,
                session: cx.caller.session,
            };
            let origin = from.session.map_or(Origin::Api(from.caller), Origin::Agent);
            let cancel = cx.cancel.child();
            let answer = cx
                .core
                .spawn_call(origin, move |core| Box::pin(handle(core, p, from, cancel)))
                .await
                .map_err(gone)?
                .map_err(|e| failure(&e))?;
            encode(&answer)
        })
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.api_method(erase(HookMethod));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prompt_names_its_worktree_on_the_agents_host() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let project = h.path("main");
        let linked = h.path("linked");
        h.update(|cx| {
            let b = cx.editor().buffers.by_name("scratch").expect("buffer");
            cx.editor().buffers.get_mut(b).unwrap().dir = project.clone();
            let id = hub::attach(cx, b, "claude".into());
            let dir = |ed: &Editor, cwd: &Path| checkpoint_dir(ed, Some(id), Some(cwd));
            assert_eq!(dir(cx.editor(), &linked), Some(linked));
            assert_eq!(dir(cx.editor(), Path::new("relative")), Some(project));
            hub::set_cwd(cx, id, Path::new("/ssh:host:/main"));
            assert_eq!(
                dir(cx.editor(), Path::new("/linked")),
                Some("/ssh:host:/linked".into())
            );
        });
    }

    #[test]
    fn an_error_in_another_key_order_is_the_same_reason() {
        let one: Json =
            serde_json::from_str(r#"{"error":{"type":"overloaded","detail":{"retry":true,"after":5}}}"#)
                .expect("json");
        let other: Json =
            serde_json::from_str(r#"{"error":{"detail":{"after":5,"retry":true},"type":"overloaded"}}"#)
                .expect("json");
        let reason = r#"{"detail":{"after":5,"retry":true},"type":"overloaded"}"#.to_owned();
        assert_eq!(
            effect("StopFailure", &one),
            Effect::State(AgentState::Error, Some(reason))
        );
        assert_eq!(effect("StopFailure", &one), effect("StopFailure", &other));
    }

    #[test]
    fn a_cancelled_prompt_keeps_the_start_of_the_review() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let at = ned_git::checkpoint::CheckpointRef {
            worktree: "demo".into(),
            session: "turns".into(),
            n: 1,
        };
        let id = h.update(|cx| {
            let id = hub::register_external(cx, "claude", "turns", None);
            hub::record_checkpoint(cx, id, at.clone());
            assert_eq!(hub::review_base(cx.editor(), id).expect("first turn"), at);
            id
        });
        let from = HookCaller {
            caller: CallerId::default(),
            session: Some(id),
        };
        let p = HookParams {
            agent: "claude".into(),
            event: "UserPromptSubmit".into(),
            payload: json!({ "session_id": "turns", "prompt": "second", "cwd": h.path("") }),
            terminal: None,
        };
        let cancel = CancelToken::detached();
        cancel.cancel();
        let result = h.run("prompt", move |core| handle(core, p, from, cancel));
        assert!(matches!(result, Some(Err(CmdError::Cancelled))));
        h.update(|cx| {
            assert_eq!(hub::review_base(cx.editor(), id).expect("after cancellation"), at);
            let session = hub::session_ref(cx.editor(), id).expect("session");
            assert_eq!(session.checkpoints.last(), Some(&at));
            assert!(checkpoint::owns(cx.editor(), id, &at));
            // A successful snapshot of an unchanged tree returns the same checkpoint.
            hub::record_checkpoint(cx, id, at.clone());
            assert_eq!(hub::review_base(cx.editor(), id).expect("next turn"), at);
            assert_eq!(
                hub::session_ref(cx.editor(), id)
                    .expect("session")
                    .checkpoints
                    .len(),
                1
            );
        });
    }
}
