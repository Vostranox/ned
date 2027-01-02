// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Review and checkpoint methods for the thin client.
//! Agents default to their own session for new checkpoints and numbered turns.
//! With neither `session` nor `n`, lookups span all sessions.
//! A diff sent to an agent may name a private file but must omit its contents.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use futures_util::future::{BoxFuture, LocalBoxFuture};
use ned_api::methods::buffer::excluded;
use ned_api::methods::reach::{self, Named};
use ned_api::methods::{ApiMethod, Exec, MethodCx, MethodSpec, decode, encode, erase, failure, gone};
use ned_api::server::policy::{CallerClass, Policy};
use ned_api::server::question::Subject;
use ned_base::{CallerId, CancelToken, ErrorKind, Kinded as _, Prio, SessionId, WireId};
use ned_core::edit::open_tx::Origin;
use ned_core::proposal::{self, Proposal, ProposalChange, ProposalOutcome, ProposalTarget};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError};
use ned_git::checkpoint::{Capture, Checkpoint, CheckpointRef};
use ned_git::parse::diff::parse;
use ned_git::{GitError, RepoHandle};
use ned_rpc::{RawJson, RpcError};
use ned_text::Text;
use rustc_hash::FxHashSet;
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};

use super::model::{self, Side};
use super::{buffer, checkpoint, proposal as sink};

#[derive(Clone, Copy, Debug)]
struct Called {
    id: CallerId,
    session: Option<SessionId>,
    agent: bool,
}

type Body = fn(AsyncCx, Called, Json) -> LocalBoxFuture<'static, Result<Json, RpcError>>;

struct Method {
    name: &'static str,
    doc: &'static str,
    agent: Policy,
    mutates: bool,
    path: Named,
    body: Body,
}

impl ApiMethod for Method {
    fn spec(&self) -> MethodSpec {
        MethodSpec {
            name: self.name,
            doc: self.doc,
            exec: Exec::Task,
            mutates: self.mutates,
            agent: self.agent,
        }
    }

    fn call(&self, cx: MethodCx, params: Option<RawJson>) -> BoxFuture<'static, Result<RawJson, RpcError>> {
        let body = self.body;
        Box::pin(async move {
            let params: Json = decode(params)?;
            let called = Called {
                id: cx.caller.id,
                session: cx.caller.session,
                agent: cx.caller.class == CallerClass::Agent,
            };
            let result = cx
                .core
                .spawn_call(Origin::Api(cx.caller.id), move |core| body(core, called, params))
                .await
                .map_err(gone)??;
            reply(result)
        })
    }

    /// Bind the default directory now so a window switch cannot change the approved path.
    fn agent_check<'a>(
        &self,
        cx: MethodCx,
        params: &'a mut Option<RawJson>,
    ) -> BoxFuture<'a, Result<Option<Subject>, RpcError>> {
        let (name, named) = (self.name, self.path);
        Box::pin(async move {
            let mut bound: Map<String, Json> = decode(params.clone())?;
            let given = bound.get("path").and_then(Json::as_str).map(str::to_owned);
            // A proposal without its file is refused by the call itself.
            if given.is_none() && named != Named::Worktree {
                return Ok(None);
            }
            let dir = cx
                .core
                .spawn_call(Origin::Api(cx.caller.id), move |core| {
                    Box::pin(async move { dir_of(&core, given.as_deref()) })
                })
                .await
                .map_err(gone)??;
            let mut path = dir
                .to_str()
                .ok_or_else(|| RpcError::invalid_params("name the worktree's directory"))?
                .to_owned();
            let subject = reach::vet(&cx, name, &mut path, named).await?;
            bound.insert("path".to_owned(), json!(path));
            *params = Some(encode(&bound)?);
            Ok(subject)
        })
    }
}

/// A result as its caller reads it: the keys of every object sorted, so `ned checkpoint diff` and
/// the other replies print the same text however their objects were built.
fn reply(mut result: Json) -> Result<RawJson, RpcError> {
    result.sort_all_objects();
    encode(&result)
}

/// Flattened checkpoint selectors otherwise ignore misspellings such as `files` for `paths`.
fn params<T: for<'de> Deserialize<'de>>(params: Json, fields: &[&str]) -> Result<T, RpcError> {
    if let Some(object) = params.as_object()
        && let Some(key) = object.keys().find(|key| !fields.contains(&key.as_str()))
    {
        return Err(RpcError::invalid_params(format!("unknown field `{key}`")));
    }
    serde_json::from_value(params).map_err(RpcError::invalid_params)
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
enum SessionArg {
    Wire(#[serde(deserialize_with = "wire_session")] SessionId),
    Name(String),
}

fn wire_session<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<SessionId, D::Error> {
    SessionId::from_wire(u64::deserialize(deserializer)?)
        .ok_or_else(|| serde::de::Error::custom("invalid session id"))
}

#[derive(Debug, Default, Deserialize)]
struct Where {
    path: Option<String>,
    session: Option<SessionArg>,
    n: Option<u32>,
}

fn session_of(arg: Option<&SessionArg>) -> Option<SessionId> {
    match arg {
        Some(SessionArg::Wire(id)) => Some(*id),
        _ => None,
    }
}

fn session_name(
    core: &AsyncCx,
    arg: Option<&SessionArg>,
    called: Called,
    own: bool,
) -> Result<Option<Arc<str>>, RpcError> {
    let id = match arg {
        Some(SessionArg::Name(name)) => return Ok(Some(Arc::from(name.as_str()))),
        Some(SessionArg::Wire(_)) => session_of(arg),
        None if own => called.session,
        None => None,
    };
    match id {
        Some(id) => core
            .read(|r| checkpoint::session_key(r.editor(), id))
            .map_err(|e| failure(&CmdError::from(e)))?
            .map(Some)
            .map_err(|e| failure(&e)),
        None => Ok(None),
    }
}

fn dir_of(core: &AsyncCx, path: Option<&str>) -> Result<PathBuf, RpcError> {
    if let Some(path) = path {
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return Err(RpcError::invalid_params("path must be absolute"));
        }
        return Ok(path);
    }
    core.read(|r| {
        let ed = r.editor();
        ned_core::list::target::selected_window(ed)
            .and_then(|v| ed.views.get(v))
            .and_then(|v| ed.buffers.get(v.buffer))
            .map(|b| b.dir.clone())
    })
    .map_err(|e| failure(&CmdError::from(e)))?
    .ok_or_else(|| RpcError::invalid_params("no path, and no window to take a directory from"))
}

async fn repo(core: &AsyncCx, path: Option<&str>) -> Result<RepoHandle, RpcError> {
    let dir = dir_of(core, path)?;
    let vfs = Arc::clone(&core.services().vfs);
    let is_file = vfs
        .stat(&dir)
        .await
        .is_ok_and(|stat| stat.kind == ned_platform::fs::FileKind::File);
    let dir = match dir.parent() {
        Some(parent) if is_file => parent.to_path_buf(),
        _ => dir,
    };
    checkpoint::repo_for(core, &dir).await.map_err(|e| failure(&e))
}

async fn checkpoint_at(
    repo: &RepoHandle,
    session: Option<&str>,
    n: Option<u32>,
) -> Result<CheckpointRef, RpcError> {
    let checkpoints = repo.checkpoints();
    match (session, n) {
        (Some(session), Some(n)) => Ok(checkpoints.reference(session, n)),
        (None, Some(_)) => Err(RpcError::invalid_params(
            "a checkpoint's number needs its session",
        )),
        (session, None) => checkpoints
            .list(session)
            .await
            .map_err(|e| failure(&checkpoint::git_error(e)))?
            .into_iter()
            .next()
            .map(|c| c.at)
            .ok_or_else(|| RpcError::new(ErrorKind::NotFound, "no checkpoint yet")),
    }
}

fn checkpoint_failure(err: GitError) -> RpcError {
    match err.kind() {
        ErrorKind::NotFound => failure(&err),
        _ => failure(&checkpoint::git_error(err)),
    }
}

fn describe(c: &Checkpoint) -> Json {
    json!({
        "ref": c.at.refname(),
        "worktree": &*c.at.worktree,
        "session": &*c.at.session,
        "n": c.at.n,
        "commit": &*c.commit,
        "label": &*c.label,
        "created": c.created.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
    })
}

#[derive(Deserialize)]
struct CreateParams {
    path: Option<String>,
    label: Option<String>,
    session: Option<SessionArg>,
}

fn create(core: AsyncCx, called: Called, p: Json) -> LocalBoxFuture<'static, Result<Json, RpcError>> {
    Box::pin(async move {
        let p: CreateParams = params(p, &["path", "label", "session"])?;
        let repo = repo(&core, p.path.as_deref()).await?;
        let session = session_of(p.session.as_ref()).or(called.session);
        let label = p.label.as_deref().unwrap_or("checkpoint");
        let key = session_name(&core, p.session.as_ref(), called, true)?
            .unwrap_or_else(|| Arc::from(checkpoint::USER_SESSION));
        let owner = session.filter(|_| !matches!(p.session, Some(SessionArg::Name(_))));
        let taken = checkpoint::take_in(&core, &repo, &key, owner, label, CancelToken::detached())
            .await
            .map_err(|e| failure(&e))?;
        Ok(describe(&taken))
    })
}

fn list(core: AsyncCx, called: Called, p: Json) -> LocalBoxFuture<'static, Result<Json, RpcError>> {
    Box::pin(async move {
        let p: Where = params(p, &["path", "session", "n"])?;
        let repo = repo(&core, p.path.as_deref()).await?;
        let session = session_name(&core, p.session.as_ref(), called, p.n.is_some())?;
        let listed = repo
            .checkpoints()
            .list(session.as_deref())
            .await
            .map_err(|e| failure(&checkpoint::git_error(e)))?;
        Ok(json!({ "checkpoints": listed.iter().map(describe).collect::<Vec<_>>() }))
    })
}

#[derive(Deserialize)]
struct DiffParams {
    #[serde(flatten)]
    at: Where,
    #[serde(default)]
    patch: bool,
}

fn diff(core: AsyncCx, called: Called, p: Json) -> LocalBoxFuture<'static, Result<Json, RpcError>> {
    Box::pin(async move {
        let p: DiffParams = params(p, &["path", "session", "n", "patch"])?;
        let repo = repo(&core, p.at.path.as_deref()).await?;
        let session = session_name(&core, p.at.session.as_ref(), called, p.at.n.is_some())?;
        let at = checkpoint_at(&repo, session.as_deref(), p.at.n).await?;
        let diff = repo
            .checkpoints()
            .diff_since(&at, CancelToken::detached())
            .await
            .map_err(checkpoint_failure)?;
        complete_diff(&diff)?;
        let (refname, with_patch) = (at.refname(), p.patch);
        let (agent, worktree) = (called.agent, repo.paths().worktree.clone());
        // Even without a patch, counting additions and deletions visits every line.
        core.services()
            .cpu
            .run(Prio::Interactive, CancelToken::detached(), move |_| {
                let mut patch = Vec::new();
                let files: Vec<Json> = diff
                    .files
                    .iter()
                    .map(|f| {
                        let (added, removed) = model::line_counts(f);
                        let mut file = json!({ "path": f.path.to_string(), "status": f.status.label(), "added": added, "removed": removed });
                        if agent && buffer::paths(f).any(|path| excluded(&path.under(&worktree))) {
                            file["excluded"] = json!(true);
                        } else if with_patch {
                            patch.extend_from_slice(f.raw());
                        }
                        file
                    })
                    .collect();
                let mut result = json!({ "ref": refname, "files": files });
                if with_patch {
                    result["patch"] = json!(String::from_utf8_lossy(&patch));
                }
                result
            })
            .await
            .map_err(|_| RpcError::cancelled())
    })
}

fn complete_diff(diff: &ned_git::parse::diff::DiffSet) -> Result<(), RpcError> {
    if diff.truncated {
        return Err(RpcError::new(
            ErrorKind::TooLarge,
            "the diff since the checkpoint is too large",
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
struct RestoreParams {
    #[serde(flatten)]
    at: Where,
    #[serde(default)]
    paths: Vec<String>,
}

/// Reverse the diff against the undo checkpoint to avoid taking a second snapshot.
fn restore(core: AsyncCx, called: Called, p: Json) -> LocalBoxFuture<'static, Result<Json, RpcError>> {
    Box::pin(async move {
        let p: RestoreParams = params(p, &["path", "session", "n", "paths"])?;
        let repo = repo(&core, p.at.path.as_deref()).await?;
        let session = session_name(&core, p.at.session.as_ref(), called, p.at.n.is_some())?;
        let at = checkpoint_at(&repo, session.as_deref(), p.at.n).await?;
        let checkpoints = repo.checkpoints();
        // Resolve first. Saving could reuse a missing checkpoint's number or prune the ref.
        let from = checkpoints
            .commit_of(&at, CancelToken::detached())
            .await
            .map_err(checkpoint_failure)?;
        let own = own_session(&core, called, &at);
        let saved = checkpoint::take_if(
            &core,
            &repo,
            &at.session,
            own,
            "before restore",
            CancelToken::detached(),
            (Capture::BeforeRestore { base: &from }, None),
        )
        .await
        .map_err(|e| failure(&e))?;
        let paths: Vec<PathBuf> = p.paths.iter().map(PathBuf::from).collect();
        let changed = checkpoints
            .restore_diff(&at.session, &from, &saved.commit, &paths, CancelToken::detached())
            .await
            .map_err(checkpoint_failure)?;
        let worktree = &repo.paths().worktree;
        let mut seen = FxHashSet::default();
        let touched: Vec<_> = changed
            .files
            .iter()
            .flat_map(buffer::paths)
            .filter(|&path| seen.insert(path))
            .collect();
        core.update(|cx| {
            let now = std::time::SystemTime::now();
            for path in &touched {
                ned_core::files::attribution::claim(
                    cx.editor(),
                    &path.under(worktree),
                    ned_core::files::attribution::Claimant::Git,
                    now,
                );
            }
        })
        .map_err(|e| failure(&CmdError::from(e)))?;
        checkpoints
            .reverse_apply_diff(&changed, &saved.commit)
            .await
            .map_err(|e| failure(&checkpoint::git_error(e)))?;
        let restored: Vec<_> = touched.into_iter().map(ToString::to_string).collect();
        Ok(json!({ "ref": at.refname(), "saved": saved.at.refname(), "restored": restored }))
    })
}

fn own_session(core: &AsyncCx, called: Called, at: &CheckpointRef) -> Option<SessionId> {
    called.session.filter(|s| {
        core.read(|r| checkpoint::owns(r.editor(), *s, at))
            .unwrap_or(false)
    })
}

#[derive(Deserialize)]
struct OpenParams {
    #[serde(flatten)]
    at: Where,
    #[serde(default)]
    wait: bool,
}

fn open(core: AsyncCx, called: Called, p: Json) -> LocalBoxFuture<'static, Result<Json, RpcError>> {
    Box::pin(async move {
        let p: OpenParams = params(p, &["path", "session", "n", "wait"])?;
        let repo = repo(&core, p.at.path.as_deref()).await?;
        let session = session_name(&core, p.at.session.as_ref(), called, p.at.n.is_some())?;
        let at = checkpoint_at(&repo, session.as_deref(), p.at.n).await?;
        let id = session_of(p.at.session.as_ref()).or_else(|| own_session(&core, called, &at));
        let how = buffer::Opening {
            focus: !called.agent,
            wait: p.wait,
        };
        let (buf, summary) = buffer::open_checkpoint(&core, repo, at, id, how)
            .await
            .map_err(|e| failure(&e))?;
        let mut result = json!({ "buffer": buf.to_wire() });
        if let Some(summary) = summary {
            let summary = summary.await.unwrap_or(buffer::Summary {
                finished: false,
                kept: 0,
                rejected: 0,
                pending: 0,
                reviewed: None,
            });
            result["finished"] = json!(summary.finished);
            result["kept"] = json!(summary.kept);
            result["rejected"] = json!(summary.rejected);
            result["pending"] = json!(summary.pending);
            result["reviewed"] = json!(summary.reviewed.map(|at| at.refname()));
        }
        Ok(result)
    })
}

#[derive(Deserialize)]
struct ProposeParams {
    path: String,
    text: Option<String>,
    patch: Option<String>,
    title: Option<String>,
}

fn propose(core: AsyncCx, called: Called, p: Json) -> LocalBoxFuture<'static, Result<Json, RpcError>> {
    Box::pin(async move {
        let p: ProposeParams = params(p, &["path", "text", "patch", "title"])?;
        let path = PathBuf::from(&p.path);
        if !path.is_absolute() {
            return Err(RpcError::invalid_params("path must be absolute"));
        }
        let withheld = called.agent && {
            let dir = reach::work_dir(&core, called.session)?;
            reach::withheld(&core, dir, &path).await
        };
        let target = ProposalTarget::Path(path);
        let (text, base) = match (p.text, p.patch) {
            (Some(text), None) => (text_of(&core, text).await?, None),
            (None, Some(patch)) => {
                let base = sink::base_of(&core, &target).await.map_err(|e| failure(&e))?;
                (patched(&core, base.text.clone(), patch).await?, Some(base))
            }
            _ => return Err(RpcError::invalid_params("give the new text or a patch")),
        };
        let proposal = Proposal {
            caller: called.id,
            target,
            change: ProposalChange::Text(text),
            reason: Arc::from(p.title.as_deref().unwrap_or("review.propose")),
            writes: true,
            withheld,
        };
        let result = match base {
            Some(base) => {
                sink::review_from(
                    &core,
                    proposal,
                    base,
                    sink::Source {
                        session: called.session,
                        tab: None,
                    },
                )
                .await
            }
            None => proposal::propose(&core, proposal).await,
        }
        .map_err(|e| failure(&e))?;
        Ok(match result.outcome {
            ProposalOutcome::Accepted => json!({ "outcome": "accepted" }),
            // A partial acceptance includes the whole file.
            ProposalOutcome::Edited(_) if withheld => json!({ "outcome": "partial" }),
            ProposalOutcome::Edited(text) => core
                .services()
                .cpu
                .run(
                    Prio::Interactive,
                    CancelToken::detached(),
                    move |_| json!({ "outcome": "partial", "text": text.slice(0..text.len()).to_cow() }),
                )
                .await
                .map_err(|_| RpcError::cancelled())?,
            ProposalOutcome::Rejected => json!({ "outcome": "rejected" }),
        })
    })
}

async fn text_of(core: &AsyncCx, text: String) -> Result<Text, RpcError> {
    core.services()
        .cpu
        .run(Prio::Interactive, CancelToken::detached(), move |_| {
            Text::from(text.as_str())
        })
        .await
        .map_err(|_| RpcError::cancelled())
}

/// Applies a single-file unified diff to the original proposal snapshot, ignoring the header path.
pub(super) async fn patched(core: &AsyncCx, base: Text, patch: String) -> Result<Text, RpcError> {
    core.services()
        .cpu
        .run(Prio::Interactive, CancelToken::detached(), move |_| {
            let diff = parse(&with_git_header(patch).into_bytes().into());
            let file = match diff.files.as_slice() {
                [file] if ned_git::patch::is_text_patch(file) => file,
                [_] => return Err(RpcError::invalid_params("expected a complete unified text patch")),
                [] => return Err(RpcError::invalid_params("the patch has no file")),
                _ => return Err(RpcError::invalid_params("the patch changes more than one file")),
            };
            let hunks: Vec<usize> = (0..file.hunks.len()).collect();
            let changes = model::swap_sides(&base, file, &hunks, Side::Old).map_err(|h| {
                RpcError::new(
                    ErrorKind::Conflict,
                    format!("hunk {} of the patch does not apply", h + 1),
                )
            })?;
            let mut text = base;
            changes.apply(&mut text);
            Ok(text)
        })
        .await
        .map_err(|_| RpcError::cancelled())?
}

/// `diff -u` omits the `diff --git` line that ned-git's parser needs to start a file.
fn with_git_header(mut patch: String) -> String {
    let mut at = 0;
    for line in patch.split_inclusive('\n') {
        if line.starts_with("diff --git ") {
            break;
        }
        if line.starts_with("--- ") {
            patch.insert_str(at, "diff --git file file\n");
            break;
        }
        at += line.len();
    }
    patch
}

/// The user decides proposals in the review, so proposing needs no separate permission.
const METHODS: [(&str, &str, Policy, bool, Named, Body); 6] = [
    (
        "review.propose",
        "Proposes a file's new text (or a patch of it) for review; answers accepted, partial or rejected once the user decided.",
        Policy::Allow,
        false,
        Named::Reviewed,
        propose,
    ),
    (
        "review.open",
        "Shows the review of a checkpoint's changes (the newest checkpoint by default); with wait, answers its summary once it ends.",
        Policy::Allow,
        false,
        Named::Worktree,
        open,
    ),
    (
        "checkpoint.create",
        "Takes a checkpoint of a worktree: every file, untracked ones included, without touching the index.",
        Policy::Allow,
        false,
        Named::Worktree,
        create,
    ),
    (
        "checkpoint.list",
        "Lists a worktree's checkpoints, newest first.",
        Policy::Allow,
        false,
        Named::Worktree,
        list,
    ),
    (
        "checkpoint.diff",
        "The files changed since a checkpoint (the newest by default), and on request the patch.",
        Policy::Allow,
        false,
        Named::Worktree,
        diff,
    ),
    (
        "checkpoint.restore",
        "Puts files (every file by default) back as they were at a checkpoint.",
        Policy::Prompt,
        true,
        Named::Worktree,
        restore,
    ),
];

pub(crate) async fn call_as_user(core: &AsyncCx, name: &str, params: Json) -> Result<Json, RpcError> {
    let (.., body) = METHODS
        .iter()
        .find(|(method, ..)| *method == name)
        .ok_or_else(|| RpcError::method_not_found(name))?;
    let called = Called {
        id: CallerId::default(),
        session: None,
        agent: false,
    };
    body(core.clone(), called, params).await
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    for (name, doc, agent, mutates, path, body) in METHODS {
        reg.api_method(erase(Method {
            name,
            doc,
            agent,
            mutates,
            path,
            body,
        }));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_numeric_session_never_selects_the_default() {
        for n in [0, 7, 1u64 << 33] {
            let arg = json!({"session": n});
            assert!(params::<Where>(arg.clone(), &["session"]).is_err());
            assert!(params::<CreateParams>(arg, &["session"]).is_err());
        }
        assert!(params::<Where>(json!({"session":"7"}), &["session"]).is_ok());
    }

    #[test]
    fn a_reply_sorts_the_keys_of_every_object() {
        let file = json!({ "path": "README.md", "status": "modified", "added": 1, "removed": 0 });
        let reply = reply(json!({ "ref": "refs/x", "files": [file] })).expect("it encodes");
        assert_eq!(
            reply.to_string(),
            r#"{"files":[{"added":1,"path":"README.md","removed":0,"status":"modified"}],"ref":"refs/x"}"#
        );
    }

    #[test]
    fn a_truncated_diff_cannot_answer_a_checkpoint_request() {
        let mut diff = parse(&Default::default());
        assert!(complete_diff(&diff).is_ok());
        diff.truncated = true;
        assert!(complete_diff(&diff).is_err());
    }
}
