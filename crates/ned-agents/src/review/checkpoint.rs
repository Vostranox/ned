// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Turn checkpoints for agent sessions, the editor's side of `ned_git::checkpoint`.
//! The hub fixes the checkpoint key on first lookup. Reopenable ACP conversations use a hash
//! of the adapter kind and session id. One-off ACP connections get distinct keys.

use std::path::Path;
use std::sync::Arc;

use ned_base::{CancelToken, SessionId};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::{AsyncCx, CmdError, Editor};
use ned_git::checkpoint::{Capture, Checkpoint, CheckpointRef, RETENTION};
use ned_git::worktree::WorktreesQuery;
use ned_git::{GitError, RepoHandle};

use super::buffer::{ReviewState, Subject};
use crate::hub;

pub use ned_git::checkpoint::USER_SESSION;

pub use ned_complete::pickers::files::{git_error, git_service};

pub async fn repo_for(core: &AsyncCx, dir: &Path) -> Result<RepoHandle, CmdError> {
    let service = core.update(git_service)?;
    service.open(dir).await.map_err(git_error)
}

pub fn session_key(ed: &Editor, id: SessionId) -> Result<Arc<str>, CmdError> {
    hub::checkpoint_key(ed, id).ok_or_else(hub::gone)
}

/// The native ID can arrive after the session has chosen its checkpoint key.
pub(crate) fn owns(ed: &Editor, id: SessionId, at: &CheckpointRef) -> bool {
    hub::checkpoint_key(ed, id).is_some_and(|key| key == at.session)
        || hub::session_ref(ed, id)
            .is_some_and(|s| s.cli_session_id() == Some(&at.session) || s.checkpoints.contains(at))
}

pub async fn take(
    core: &AsyncCx,
    repo: &RepoHandle,
    session: Option<SessionId>,
    label: &str,
    cancel: CancelToken,
) -> Result<Checkpoint, CmdError> {
    let key = match session {
        Some(id) => core.read(|r| session_key(r.editor(), id))??,
        None => Arc::from(USER_SESSION),
    };
    take_in(core, repo, &key, session, label, cancel).await
}

/// An unchanged snapshot reuses the newest checkpoint without recording it twice.
/// Pruning runs in the background so the next turn need not wait for it.
pub async fn take_in(
    core: &AsyncCx,
    repo: &RepoHandle,
    key: &str,
    session: Option<SessionId>,
    label: &str,
    cancel: CancelToken,
) -> Result<Checkpoint, CmdError> {
    take_if(core, repo, key, session, label, cancel, (Capture::Turn, None)).await
}

pub(super) async fn take_if(
    core: &AsyncCx,
    repo: &RepoHandle,
    key: &str,
    session: Option<SessionId>,
    label: &str,
    cancel: CancelToken,
    (capture, turn): (Capture<'_>, Option<hub::ReviewTurn>),
) -> Result<Checkpoint, CmdError> {
    let check_turn = |ed: &Editor| {
        if let (Some(id), Some(turn)) = (session, turn)
            && hub::review_turn(ed, id) != Some(turn)
        {
            return Err(CmdError::user(
                "The agent started another turn. Refresh the review first",
            ));
        }
        Ok(())
    };
    let checkpoints = repo.checkpoints();
    let owner = core.read(|r| {
        check_turn(r.editor())?;
        Ok::<_, CmdError>(session.and_then(|id| hub::name_of(r.editor(), id)))
    })??;
    let taken = checkpoints
        .create_matching(key, owner.as_deref(), label, capture, cancel.child())
        .await
        .map_err(git_error)?;
    let at = taken.at.clone();
    core.update(|cx| {
        check_turn(cx.editor())?;
        if let Some(id) = session {
            hub::remember_worktree(cx.editor(), id, &at, &repo.paths().worktree);
            hub::record_checkpoint(cx, id, at);
        }
        cx.spawn(TaskScope::Detached, "checkpoint.prune", move |core| {
            Box::pin(async move {
                let protected = || {
                    core.read(|r| {
                        let ed = r.editor();
                        // A checkpoint opened from the picker can outlive its agent.
                        let reviews = ed.buffers.iter().filter_map(|(_, buffer)| {
                            match &buffer.ext.get::<ReviewState>()?.subject {
                                Subject::Checkpoint(c) => Some(c.at.clone()),
                                Subject::Proposal(_) => None,
                            }
                        });
                        reviews.chain(hub::review_bases(ed)).collect()
                    })
                    .map_err(|_| GitError::Closed)
                };
                if let Err(err) = checkpoints.prune(RETENTION, protected).await {
                    tracing::warn!(target: "ned_agents", "pruning checkpoints failed: {err}");
                }
            })
        });
        Ok::<_, CmdError>(())
    })??;
    // A quit during publication must not leave the session unaware of its first checkpoint.
    cancel.check()?;
    Ok(taken)
}

/// An agent may use a different worktree of the project's repository.
pub async fn repo_of_session(
    core: &AsyncCx,
    session: SessionId,
    at: &CheckpointRef,
) -> Result<RepoHandle, CmdError> {
    let project = core
        .read(|r| {
            hub::session_ref(r.editor(), session)
                .map(|s| hub::checkpoint_root(r.editor(), session, at).or_else(|| s.project.clone()))
        })?
        .ok_or_else(hub::gone)?
        .ok_or_else(|| CmdError::user("The session has no project: its checkpoints cannot be found"))?;
    let repo = repo_for(core, &project).await?;
    if repo.checkpoints().worktree_name() == at.worktree {
        return Ok(repo);
    }
    let worktrees = repo
        .read(WorktreesQuery, CancelToken::detached())
        .await
        .map_err(git_error)?;
    let mut failed = None;
    for worktree in worktrees
        .iter()
        .filter(|w| !w.bare && w.prunable.is_none() && w.path != repo.paths().worktree)
    {
        let other = match repo_for(core, &worktree.path).await {
            Ok(repo) => repo,
            Err(err) => {
                failed.get_or_insert(err);
                continue;
            }
        };
        if other.checkpoints().worktree_name() == at.worktree {
            return Ok(other);
        }
    }
    if let Some(err) = failed {
        return Err(err);
    }
    Err(CmdError::user(format!(
        "No worktree of {} holds checkpoint {}",
        project.display(),
        at.refname()
    )))
}

/// `review::api` registers the checkpoint methods.
pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
