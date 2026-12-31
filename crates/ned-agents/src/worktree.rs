// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Checkpoint and review commands for an agent's worktree.

use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use ned_base::SessionId;
use ned_complete::source::Candidate;
use ned_core::command::args::{ArgSpec, ArgValue, Initial};
use ned_core::command::def::{CmdResult, CommandDef, Handler};
use ned_core::command::invocation::{Invocation, Prefix};
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, Cx};
use ned_git::checkpoint::{Checkpoint, CheckpointRef};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::hub;
use crate::review::buffer::{self as review, Opening};
use crate::review::checkpoint::{self, USER_SESSION};

fn age(now: SystemTime, created: SystemTime) -> String {
    crate::list::row::age_text(now.duration_since(created).unwrap_or(Duration::ZERO))
}

fn line(c: &Checkpoint, now: SystemTime) -> String {
    let owner = c
        .owner
        .as_deref()
        .map_or_else(|| Cow::from(c.at.session_label()), Cow::from);
    format!("{owner} #{}  {}  ({} ago)", c.at.n, c.label, age(now, c.created))
}

#[derive(Default)]
struct Choices {
    listed: Vec<Checkpoint>,
    dirs: FxHashMap<Arc<str>, Arc<str>>,
}

async fn pick(
    core: &AsyncCx,
    inv: &Invocation,
    choices: Choices,
    title: &str,
) -> Result<Checkpoint, CmdError> {
    let now = SystemTime::now();
    let rows = choices
        .listed
        .iter()
        .map(|c| {
            let row = Candidate::new(line(c, now)).with_annotation(c.at.refname());
            if choices.dirs.len() > 1
                && let Some(dir) = choices.dirs.get(&c.at.worktree)
            {
                row.with_dir(Arc::clone(dir))
            } else {
                row
            }
        })
        .collect();
    let chosen = ned_complete::session::pick_row(core, Asker::of(inv), title, rows).await?;
    choices.listed.into_iter().nth(chosen).ok_or(CmdError::Quit)
}

async fn session_checkpoints(core: &AsyncCx, id: SessionId, picking: bool) -> Result<Choices, CmdError> {
    // A restored ref names its checkout, but the hub's directory cache starts empty.
    let base = core.read(|r| {
        let ed = r.editor();
        let base = hub::review_base(ed, id);
        let at = if picking || hub::needs_review_base(ed, id) {
            base.ok()
        } else {
            Some(base?)
        };
        Ok::<_, CmdError>(at.filter(|at| hub::checkpoint_root(ed, id, at).is_none()))
    })??;
    if let Some(at) = base {
        match checkpoint::repo_of_session(core, id, &at).await {
            Ok(repo) => {
                core.update(|cx| hub::remember_worktree(cx.editor(), id, &at, &repo.paths().worktree))?
            }
            Err(CmdError::Cancelled) => return Err(CmdError::Cancelled),
            Err(err) if !picking => return Err(err),
            // An explicit choice can still reach the project's other checkpoints.
            Err(_) => {}
        }
    }
    let (label, mut roots) = core
        .read(|r| {
            let ed = r.editor();
            Some((hub::name_of(ed, id)?, hub::checkpoint_roots(ed, id, picking)?))
        })?
        .ok_or_else(hub::gone)?;
    if roots.is_empty() {
        return Err(CmdError::user(format!("{label} has no project")));
    }
    let mut choices = Choices::default();
    let mut failed = None;
    while let Some(root) = roots.pop() {
        let read = async {
            let repo = checkpoint::repo_for(core, &root).await?;
            let worktree = &repo.paths().worktree;
            if &root != worktree {
                roots.retain(|dir| dir != worktree);
            }
            let mut batch = repo
                .checkpoints()
                .list(None)
                .await
                .map_err(checkpoint::git_error)?;
            core.update(|cx| {
                let ed = cx.editor();
                batch.retain(|c| checkpoint::owns(ed, id, &c.at));
                if let Some(first) = batch.first() {
                    hub::remember_worktree(ed, id, &first.at, worktree);
                }
            })?;
            if let Some(first) = batch.first()
                && (!roots.is_empty() || !choices.listed.is_empty())
            {
                let dir = ned_platform::path::shown(worktree);
                choices
                    .dirs
                    .insert(Arc::clone(&first.at.worktree), Arc::from(dir.as_ref()));
            }
            Ok(batch)
        };
        match read.await {
            Ok(batch) if choices.listed.is_empty() => choices.listed = batch,
            Ok(batch) => choices.listed.extend(batch),
            Err(CmdError::Cancelled) => return Err(CmdError::Cancelled),
            Err(err) => {
                // A removed worktree must not hide checkpoints in the others.
                failed.get_or_insert(err);
            }
        }
    }
    if choices.listed.is_empty() {
        return Err(failed.unwrap_or_else(|| CmdError::user(format!("{label} has no checkpoint yet"))));
    }
    if !choices.dirs.is_empty() {
        let mut seen = FxHashSet::default();
        choices.listed.retain(|c| seen.insert(c.at.clone()));
        choices
            .listed
            .sort_by(|a, b| b.created.cmp(&a.created).then(b.at.n.cmp(&a.at.n)));
    }
    Ok(choices)
}

fn default_checkpoint(
    cx: &mut Cx<'_>,
    id: SessionId,
    listed: &[Checkpoint],
) -> Result<CheckpointRef, CmdError> {
    let ed = cx.editor();
    let base = if hub::needs_review_base(ed, id) {
        hub::review_base(ed, id).ok()
    } else {
        let at = hub::review_base(ed, id)?;
        if listed.iter().any(|c| c.at == at) {
            return Ok(at);
        }
        Some(at)
    };
    // A first capture can arrive while Git lists the resumed directory. Stay in its checkout
    // even then, and apply the same constraint if retention removed a saved checkpoint.
    let oldest = listed
        .iter()
        .rev()
        .find(|c| {
            base.as_ref()
                .is_none_or(|at| c.at.worktree == at.worktree && c.at.session == at.session)
        })
        .ok_or_else(|| CmdError::user("No checkpoint in this repository"))?;
    // Before the first capture the resumed directory is only a starting guess.
    // Finishing the review will pin its checkout even if no prompt has run.
    if base.is_some() {
        hub::set_review_base(cx, id, &oldest.at);
    }
    Ok(oldest.at.clone())
}

async fn review_command(core: AsyncCx, inv: Invocation) -> CmdResult {
    let id = crate::context::target(&core, &inv).await?;
    let picking = inv.prefix != Prefix::None;
    let choices = core
        .interruptible(&inv, Box::pin(session_checkpoints(&core, id, picking)))
        .await??;
    let at = if picking {
        pick(&core, &inv, choices, "Review since checkpoint: ").await?.at
    } else {
        core.update(|cx| default_checkpoint(cx, id, &choices.listed))??
    };
    review::review_checkpoint(&core, id, at).await?;
    Ok(())
}

fn default_label() -> String {
    match ned_platform::time::local_time_of_day(SystemTime::now()) {
        Some((h, m, _)) => format!("manual {h:02}:{m:02}"),
        None => "manual".to_owned(),
    }
}

/// Don't prompt for an agent here. The checkpoint can belong to the user.
fn subject(core: &AsyncCx, inv: &Invocation) -> Result<(Option<SessionId>, PathBuf), CmdError> {
    core.update(|cx| {
        let ed = cx.editor();
        let id = hub::project_target(ed, inv.view, inv.buffer)?
            .or_else(|| hub::automatic(ed, inv.view, inv.buffer));
        let project = id.and_then(|id| hub::session_ref(ed, id)?.project.clone());
        let dir = project.or_else(|| inv.directory(ed)).unwrap_or_default();
        Ok((id, dir))
    })?
}

async fn create_command(core: AsyncCx, inv: Invocation) -> CmdResult {
    let (session, dir) = subject(&core, &inv)?;
    let default = default_label();
    let spec = ArgSpec::Text {
        prompt: Arc::from(format!("Checkpoint label (default {default}): ")),
        history: Some(Arc::from("checkpoint")),
        initial: Initial::Empty,
    };
    let label = match prompt::ask(&core, Asker::of(&inv), &spec, None).await? {
        ArgValue::Text(text) if !text.trim().is_empty() => text.trim().to_owned(),
        _ => default,
    };
    // Let Git stop preparation itself. Dropping the future could lose a published ref's receipt.
    let _interrupt = core.keep_interruptible(&inv.cancel);
    let service = core.update(checkpoint::git_service)?;
    let repo = service
        .open_cancellable(&dir, &inv.cancel)
        .await
        .map_err(checkpoint::git_error)?;
    let taken = checkpoint::take(&core, &repo, session, &label, inv.cancel.clone()).await?;
    let owner = match session {
        Some(id) => core.read(|r| hub::name_of(r.editor(), id))?.unwrap_or_default(),
        None => USER_SESSION.to_owned(),
    };
    core.update(|cx| {
        cx.editor().message_literal(format!(
            "Checkpoint {owner} #{} taken: {}",
            taken.at.n, taken.label
        ));
    })?;
    Ok(())
}

async fn list_command(core: AsyncCx, inv: Invocation) -> CmdResult {
    let (session, dir) = subject(&core, &inv)?;
    let repo = checkpoint::repo_for(&core, &dir).await?;
    let listed = repo
        .checkpoints()
        .list(None)
        .await
        .map_err(checkpoint::git_error)?;
    if listed.is_empty() {
        return Err(CmdError::user("No checkpoint in this repository"));
    }
    let choices = Choices {
        listed,
        ..Choices::default()
    };
    let picked = pick(&core, &inv, choices, "Checkpoint: ").await?;
    let owner = core.read(|r| session.filter(|id| checkpoint::owns(r.editor(), *id, &picked.at)))?;
    review::open_checkpoint(&core, repo, picked.at, owner, Opening::default()).await?;
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let commands: [(&str, &str, Handler); 3] = [
        (
            "agents.review",
            "Review changes since the last finished review or the agent session's first checkpoint. Your own edits are included and can be rejected too. If the checkpoint has expired, use the oldest one left. Use \\[prefix.universal] to choose a checkpoint.",
            Handler::Async(|core, inv, _| Box::pin(review_command(core, inv))),
        ),
        (
            "checkpoint.create",
            "Take a checkpoint now, for the current agent or yourself, of the worktree of that agent's project, else of this buffer's directory.",
            Handler::Async(|core, inv, _| Box::pin(create_command(core, inv))),
        ),
        (
            "checkpoint.list",
            "Pick a checkpoint of the worktree of the current agent's project, else of this buffer's directory, and review the changes since it.",
            Handler::Async(|core, inv, _| Box::pin(list_command(core, inv))),
        ),
    ];
    for (name, doc, handler) in commands {
        reg.command(CommandDef::anywhere(name, doc, handler))?;
    }
    Ok(())
}
