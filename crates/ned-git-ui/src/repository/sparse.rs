// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::rc::Rc;
use std::sync::Arc;

use ned_complete::session::{SessionSpec, SortOrder, pick_paths};
use ned_complete::source::fixed::StaticSource;
use ned_complete::source::{Candidate, Category};
use ned_core::command::{Args, StaticPlace};
use ned_core::prompt::Asker;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, CmdResult, Invocation};
use ned_git::RepoHandle;
use ned_git::Scopes;
use ned_git::repo::class::Classes;

use crate::menus::{self, args_of, read_config, read_git, repository, run_git};
use crate::sections;
use crate::suffixes::register;

const MENU: &str = "git.sparse_checkout";

const CLASSES: Classes = Classes::WORKTREE.union(Classes::INDEX).union(Classes::CONFIG);

async fn sparse_checkout(core: &AsyncCx, repo: &RepoHandle, args: &[String]) -> CmdResult {
    let mut argv = vec!["sparse-checkout".to_owned()];
    argv.extend_from_slice(args);
    let ran = run_git(core, repo, CLASSES, &argv).await;
    core.update(|_| sections::rescan(repo, Scopes::STATUS_BUFFER))?;
    ran.map(drop)
}

async fn change_directories(core: &AsyncCx, repo: &RepoHandle, args: &[&str], dirs: &[String]) -> CmdResult {
    let argv = std::iter::once("sparse-checkout")
        .chain(args.iter().copied())
        .map(Into::into)
        .collect();
    let op = ned_git::WriteOp::sparse_checkout(CLASSES, argv, dirs);
    let ran = crate::process_buffer::run(core, repo, crate::process_buffer::GitRun::Write(op)).await;
    core.update(|_| sections::rescan(repo, Scopes::STATUS_BUFFER))?;
    ran.map(drop)
}

/// Directory selection needs cone mode. A fresh sparse checkout can enable it with `set --cone`.
async fn cone_enabled(repo: &RepoHandle) -> Result<bool, CmdError> {
    let config = read_config(repo).await?;
    if !config.sparse_directories() {
        return Err(CmdError::user("Sparse directory selection needs cone mode"));
    }
    Ok(config.sparse_checkout())
}

async fn head_directories(repo: &RepoHandle) -> Result<Vec<String>, CmdError> {
    let out = read_git(repo, &["ls-tree", "-d", "-r", "-z", "--name-only", "HEAD"]).await?;
    Ok(out.split_terminator('\0').map(|d| format!("{d}/")).collect())
}

async fn listed_directories(repo: &RepoHandle) -> Vec<String> {
    read_git(repo, &["sparse-checkout", "list"])
        .await
        .map(|out| {
            out.lines()
                .map(|d| format!("{}/", d.trim_end_matches('/')))
                .collect()
        })
        .unwrap_or_default()
}

async fn read_directories(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: &str,
    choices: Vec<String>,
) -> Result<Vec<String>, CmdError> {
    let candidates = choices.iter().cloned().map(Candidate::new).collect();
    let source = Rc::new(StaticSource::new(
        "Directories",
        Category::Custom(Arc::from("git")),
        candidates,
    ));
    let spec = SessionSpec {
        sort: SortOrder::Store,
        starts_unselected: true,
        ..SessionSpec::new(prompt, source)
    };
    let (answer, completed) = pick_paths(core, Asker::of(inv), spec).await?;
    Ok(crate::worktree::directory_list(&answer, completed, &choices))
}

async fn init(core: &AsyncCx, inv: &Invocation, repo: &RepoHandle) -> CmdResult {
    let mut args = vec!["init".to_owned(), "--cone".to_owned()];
    args.extend(args_of(core, inv, MENU)?);
    sparse_checkout(core, repo, &args).await
}

async fn enable(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    init(&core, &inv, &repo).await
}

async fn set(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let choices = head_directories(&repo).await?;
    let dirs = read_directories(&core, &inv, "Include these directories: ", choices).await?;
    let mut args = vec!["set", "--cone"];
    let options = args_of(&core, &inv, MENU)?;
    if !cone_enabled(&repo).await? {
        args.extend(options.iter().map(String::as_str));
    }
    change_directories(&core, &repo, &args, &dirs).await
}

async fn add(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let held = listed_directories(&repo).await;
    let choices = head_directories(&repo)
        .await?
        .into_iter()
        .filter(|d| !held.iter().any(|h| d.starts_with(h.as_str())))
        .collect();
    let dirs = read_directories(&core, &inv, "Add these directories: ", choices).await?;
    if !cone_enabled(&repo).await? {
        // Reuse any saved directory selection before adding to it.
        init(&core, &inv, &repo).await?;
    }
    change_directories(&core, &repo, &["add"], &dirs).await
}

async fn reapply(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    sparse_checkout(&core, &repo, &["reapply".to_owned()]).await
}

/// Git keeps the directory selection for the next `init`.
async fn disable(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    sparse_checkout(&core, &repo, &["disable".to_owned()]).await
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    register(
        reg,
        &[(
            MENU,
            "Show the sparse checkout menu: the directories the work tree checks out.",
            |c, i, _| Box::pin(async move { menus::open(&c, &i, MENU).await }),
        )],
    )?;
    crate::suffixes::register_in(
        reg,
        StaticPlace::States(&["menu:git.sparse_checkout"]),
        &[
            (
                "git.sparse_checkout_enable",
                "In the sparse checkout menu (`git.sparse_checkout`): turn a cone-mode sparse checkout on.",
                |c, i, a| Box::pin(enable(c, i, a)),
            ),
            (
                "git.sparse_checkout_set",
                "In the sparse checkout menu (`git.sparse_checkout`): check out only the directories read.",
                |c, i, a| Box::pin(set(c, i, a)),
            ),
            (
                "git.sparse_checkout_add",
                "In the sparse checkout menu (`git.sparse_checkout`): check the directories read out too.",
                |c, i, a| Box::pin(add(c, i, a)),
            ),
            (
                "git.sparse_checkout_reapply",
                "In the sparse checkout menu (`git.sparse_checkout`): apply the rules again after a merge or a \
                 rebase checked other files out.",
                |c, i, a| Box::pin(reapply(c, i, a)),
            ),
            (
                "git.sparse_checkout_disable",
                "In the sparse checkout menu (`git.sparse_checkout`): check every file out again; the \
                 directories stay for the next enable.",
                |c, i, a| Box::pin(disable(c, i, a)),
            ),
        ],
    )
}
