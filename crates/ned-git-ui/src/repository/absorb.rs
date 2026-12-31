// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Spread changes across commits since a chosen base. With nothing staged, git-autofixup
//! uses modified files directly, but git-absorb needs them staged first.

use std::ffi::OsString;

use ned_base::CancelToken;
use ned_core::command::Args;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, CmdResult, Invocation};
use ned_git::cli::Invocation as GitInvocation;
use ned_git::parse::status_v2::{Change, Code, Status, StatusEntry};
use ned_git::repo::class::Classes;
use ned_git::{RepoHandle, Scopes, WriteOp};

use crate::extras::have_tool;
use crate::log;
use crate::menus::{self, args_of, confirm, read_git, repository};
use crate::rebase;
use crate::safety::{Plan, run_git_if, staged};
use crate::suffixes::{git_path, register};
use crate::{process_buffer, sections, stash, wip};

const ABSORB_MENU: &str = "git.commit_absorb_menu";

const AUTOFIXUP_MENU: &str = "git.commit_autofixup_menu";

const CLASSES: Classes = Classes::INDEX.union(Classes::REFS);

/// Use the interactive rebase checks to require an ancestor of `HEAD` and confirm merges.
async fn base(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    plan: Plan,
) -> Result<(String, Plan), CmdError> {
    let tip = plan.tip()?;
    let merge_base = async {
        read_git(repo, &["merge-base", "@{upstream}", tip])
            .await
            .ok()
            .map(|b| b.trim().to_owned())
            .filter(|b| !b.is_empty())
    };
    let picked = log::read_commit_from(core, inv, repo, "Spread changes since commit", merge_base).await?;
    let (oid, _) = rebase::interactive_range(core, inv, repo, &plan, &picked, &[]).await?;
    let plan = plan.names(&picked, Some(&oid));
    Ok((oid, plan))
}

async fn unchanged(repo: &RepoHandle, cached: bool, cancel: &CancelToken) -> Result<bool, CmdError> {
    let args: &[&str] = if cached {
        &["diff", "--quiet", "--cached"]
    } else {
        &["diff", "--quiet"]
    };
    menus::git_test(repo, args, cancel).await
}

async fn spread(
    core: &AsyncCx,
    repo: &RepoHandle,
    args: &[String],
    plan: Plan,
    cancel: &CancelToken,
) -> CmdResult {
    cancel.check()?;
    let ran = run_git_if(core, repo, CLASSES, args, plan).await;
    core.update(|_| sections::rescan(repo, Scopes::STATUS_BUFFER))?;
    ran.map(drop)
}

async fn absorb(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    log::will_select(&core, &inv)?;
    let repo = repository(&core, &inv).await?;
    if !have_tool(&core, &repo, "git-absorb", &inv.cancel).await? {
        return Err(CmdError::user(
            "This command needs the git-absorb executable (https://github.com/tummychow/git-absorb)",
        ));
    }
    let plan = Plan::rewrite(&core, &inv, &repo, "nothing was absorbed").await?;
    let (checked, changes, _) = plan.clone().all_changes(&core, &repo, Some(false)).await?;
    let stage = !changes.1.iter().any(|(entry, _)| staged(entry));
    if stage {
        if changes.1.is_empty() {
            return Err(CmdError::user("There are no changes that could be absorbed"));
        }
        if !confirm(&core, &inv, "Nothing staged.  Absorb all unstaged changes? ").await? {
            return Err(CmdError::user("Abort"));
        }
        plan.check(&repo).await?;
        // Renew the input hold after confirmation so a typed-ahead pick waits for the log.
        log::will_select(&core, &inv)?;
    }
    let (base, mut checked) = base(&core, &inv, &repo, checked).await?;
    if stage {
        inv.cancel.check()?;
        run_git_if(&core, &repo, Classes::INDEX, &["add", "-u", "."], checked).await?;
        checked = plan;
    }
    let mut argv = vec!["absorb".to_owned()];
    argv.extend(args_of(&core, &inv, ABSORB_MENU)?);
    argv.extend(["-b".to_owned(), base]);
    spread(&core, &repo, &argv, checked, &inv.cancel).await
}

async fn autofixup(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    log::will_select(&core, &inv)?;
    let repo = repository(&core, &inv).await?;
    if !have_tool(&core, &repo, "git-autofixup", &inv.cancel).await? {
        return Err(CmdError::user(
            "This command needs the git-autofixup script (https://github.com/torbiak/git-autofixup)",
        ));
    }
    let plan = Plan::rewrite(&core, &inv, &repo, "nothing was absorbed").await?;
    if unchanged(&repo, true, &inv.cancel).await? && unchanged(&repo, false, &inv.cancel).await? {
        return Err(CmdError::user("There are no changes that could be absorbed"));
    }
    let (base, plan) = base(&core, &inv, &repo, plan).await?;
    let mut argv = vec!["autofixup".to_owned()];
    argv.extend(args_of(&core, &inv, AUTOFIXUP_MENU)?);
    argv.push(base);
    spread(&core, &repo, &argv, plan, &inv.cancel).await
}

/// A fixup can record a new submodule commit, but cannot include edits inside its checkout.
fn modified_modules(status: &Status) -> Vec<&StatusEntry> {
    status
        .entries
        .iter()
        .filter(|entry| match &entry.change {
            Change::Tracked {
                modes: [0o160000, 0o160000, _],
                index,
                submodule,
                ..
            } => {
                *index == Code::Modified
                    || *index == Code::Unmodified && submodule.is_some_and(|s| s.commit_changed)
            }
            _ => false,
        })
        .collect()
}

/// A path-limited commit reads the checkout, which may already be past the staged gitlink.
async fn commit_module(
    core: &AsyncCx,
    repo: &RepoHandle,
    entry: &StatusEntry,
    mut argv: Vec<OsString>,
    plan: Plan,
) -> CmdResult {
    let path = &entry.path;
    let stages = crate::apply::tracked_entries(entry).ok_or(CmdError::Cancelled)?;
    let oid = stages.first().ok_or(CmdError::Cancelled)?.oid.clone();
    let plan = plan.index(std::slice::from_ref(path), [(path.clone(), stages)].into());
    if !staged(entry) {
        argv.extend(["--only".into(), "--".into(), path.to_os_string()]);
        return run_git_if(core, repo, CLASSES, &argv, plan).await.map(drop);
    }
    wip::on_temp_index(core, repo, async |index| {
        stash::plumb(repo, Some(index), &["read-tree", plan.tip()?], None).await?;
        let mut info = format!("160000 {oid}\t").into_bytes();
        info.extend_from_slice(path.as_bytes());
        info.push(0);
        let update = ["update-index", "-z", "--index-info"];
        stash::plumb(repo, Some(index), &update, Some(info.into())).await?;
        let temp = git_path(&repo.paths().worktree, index)?;
        let git = GitInvocation::new(CLASSES, argv).env("GIT_INDEX_FILE", Some(temp));
        let op = WriteOp::raw(git).only_if(plan.still(repo));
        process_buffer::run(core, repo, process_buffer::GitRun::Write(op))
            .await
            .map(drop)
    })
    .await
}

async fn absorb_modules(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let args = crate::commit::menu_args(&core, &inv)?;
    log::will_select(&core, &inv)?;
    let Some((repo, _origin)) = crate::commit::begin_commit(&core, &inv).await? else {
        return Ok(());
    };
    let plan = Plan::rewrite(&core, &inv, &repo, "nothing was committed").await?;
    let snapshot = log::wait_for_git(&inv, repo.refreshed(Scopes::STATUS))
        .await?
        .map_err(sections::git_error)?;
    if let Some(error) = snapshot.error_for(Scopes::STATUS) {
        return Err(sections::git_error(error.clone()));
    }
    let modules = modified_modules(&snapshot.status);
    if modules.is_empty() {
        return Err(CmdError::user(
            "There are no modified modules that could be absorbed",
        ));
    }
    let (base, mut plan) = base(&core, &inv, &repo, plan).await?;
    let since = format!("{base}..{}", plan.tip()?);
    let mut modules = modules.into_iter().peekable();
    while let Some(module) = modules.next() {
        let mut log = ["log", "-1", "--format=%H", &since, "--"]
            .map(OsString::from)
            .to_vec();
        log.push(module.path.to_os_string());
        let target = read_git(&repo, &log).await?;
        if target.is_empty() {
            continue;
        }
        let mut argv = vec![
            OsString::from("commit"),
            format!("--fixup={}", target.trim()).into(),
        ];
        argv.extend(args.iter().map(OsString::from));
        commit_module(&core, &repo, module, argv, plan.clone()).await?;
        if modules.peek().is_some() {
            plan = plan
                .after_commit(&repo, "no further modules were committed")
                .await?;
        }
    }
    core.update(|_| sections::rescan(&repo, Scopes::STATUS_BUFFER))?;
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    register(
        reg,
        &[
            (
                "git.commit_absorb",
                "Spread the staged changes across the recent commits they belong to, as fixup commits made by \
                 git-absorb. The base defaults to the commit at point, then the upstream merge base.",
                |c, i, a| Box::pin(absorb(c, i, a)),
            ),
            (
                ABSORB_MENU,
                "Show git-absorb's menu: its arguments, then absorb.",
                |c, i, _| Box::pin(async move { menus::open(&c, &i, ABSORB_MENU).await }),
            ),
            (
                "git.commit_autofixup",
                "Spread the staged or else the modified changes across the recent commits they belong to, as \
                 fixup commits made by git-autofixup. The base defaults to the commit at point, then the upstream merge base.",
                |c, i, a| Box::pin(autofixup(c, i, a)),
            ),
            (
                AUTOFIXUP_MENU,
                "Show git-autofixup's menu: its arguments, then absorb.",
                |c, i, _| Box::pin(async move { menus::open(&c, &i, AUTOFIXUP_MENU).await }),
            ),
            (
                "git.commit_absorb_modules",
                "Commit each modified submodule as a fixup of the last recent commit that changed it. The base defaults to the commit at point, then the upstream merge base.",
                |c, i, a| Box::pin(absorb_modules(c, i, a)),
            ),
        ],
    )
}
