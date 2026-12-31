// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::ffi::OsString;

use ned_core::command::Args;
use ned_core::prompt::history;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, CmdResult, Invocation};
use ned_git::repo::class::Classes;
use ned_git::{NetworkOp, RepoHandle};

use crate::menus::{self, args_of, choose, read_config, repository, run_git};
use crate::remote;
use crate::suffixes::{arg_value, register, without};

const IMPORT_MENU: &str = "git.subtree_import";

const EXPORT_MENU: &str = "git.subtree_export";

const SUBTREE: Classes = Classes::INDEX.union(Classes::WORKTREE).union(Classes::REFS);

/// The worktree-relative prefix need not exist.
pub(crate) async fn read_prefix(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    prompt: &str,
) -> Result<String, CmdError> {
    let top = &repo.paths().worktree;
    let path = crate::suffixes::read_directory_in(core, inv, prompt, top, history::FILES).await?;
    let prefix = crate::point::relative_path(&path, top)
        .filter(|p| !p.as_bytes().is_empty())
        .ok_or_else(|| CmdError::user("Choose a directory inside the repository"))?;
    Ok(prefix.to_str_lossy().trim_end_matches('/').to_owned())
}

async fn prefix_and_args(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    menu: &str,
    prompt: &str,
) -> Result<(String, Vec<String>), CmdError> {
    let args = args_of(core, inv, menu)?;
    let prefix = match arg_value(&args, "--prefix=") {
        Some(prefix) => prefix.to_owned(),
        None => read_prefix(core, inv, repo, &format!("{prompt}: ")).await?,
    };
    if prefix.is_empty() || prefix.starts_with('/') {
        return Err(CmdError::user(format!("{prefix} isn't inside the repository")));
    }
    Ok((prefix, without(&args, &["--prefix="])))
}

async fn read_remote_or_url(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    prompt: &str,
) -> Result<String, CmdError> {
    let config = read_config(repo).await?;
    choose(
        core,
        inv,
        prompt,
        config.remotes(),
        crate::point::AtPoint::read(core, inv)?.remote(config.remotes()),
        false,
    )
    .await
}

async fn read_remote_ref(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    remote: &str,
    prompt: &str,
) -> Result<String, CmdError> {
    let point = crate::point::AtPoint::read(core, inv)?;
    let config = read_config(repo).await?;
    let default = point
        .remote_ref(config.remotes(), remote)
        .map(|(_, name)| name.into());
    let read = menus::read_literal(core, inv, &format!("{prompt}: "), default, None).await?;
    let word = read.trim();
    if word.is_empty() || word.contains(char::is_whitespace) {
        return Err(CmdError::user(format!("{prompt}: one word without spaces")));
    }
    Ok(word.to_owned())
}

fn subtree_argv(subcommand: &str, prefix: &str, args: &[String], rest: &[&str]) -> Vec<String> {
    let mut argv = vec![
        "subtree".to_owned(),
        subcommand.to_owned(),
        format!("--prefix={prefix}"),
    ];
    argv.extend(args.iter().cloned());
    argv.extend(rest.iter().map(|s| (*s).to_owned()));
    argv
}

/// Networked subtree commands also write the index and work tree, so they need the Write lane.
async fn networked(core: &AsyncCx, inv: &Invocation, repo: &RepoHandle, argv: Vec<String>) -> CmdResult {
    let argv: Vec<OsString> = argv.into_iter().map(OsString::from).collect();
    remote::network(core, inv, repo, NetworkOp::raw("", SUBTREE, argv)).await
}

async fn subtree_add(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let (prefix, args) = prefix_and_args(&core, &inv, &repo, IMPORT_MENU, "Add subtree").await?;
    let from = read_remote_or_url(&core, &inv, &repo, "From repository").await?;
    let wanted = read_remote_ref(&core, &inv, &repo, &from, "Ref").await?;
    networked(
        &core,
        &inv,
        &repo,
        subtree_argv("add", &prefix, &args, &[&from, &wanted]),
    )
    .await
}

async fn subtree_add_commit(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let (prefix, args) = prefix_and_args(&core, &inv, &repo, IMPORT_MENU, "Add subtree").await?;
    let commit = crate::revision::read_rev(&core, &inv, &repo, "Commit: ", None).await?;
    let argv = subtree_argv("add", &prefix, &args, &[&commit]);
    run_git(&core, &repo, SUBTREE, &argv).await.map(drop)
}

async fn subtree_merge(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let (prefix, args) = prefix_and_args(&core, &inv, &repo, IMPORT_MENU, "Merge into subtree").await?;
    let commit = crate::revision::read_rev(&core, &inv, &repo, "Commit: ", None).await?;
    let argv = subtree_argv("merge", &prefix, &args, &[&commit]);
    run_git(&core, &repo, SUBTREE, &argv).await.map(drop)
}

async fn subtree_pull(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let (prefix, args) = prefix_and_args(&core, &inv, &repo, IMPORT_MENU, "Pull into subtree").await?;
    let from = read_remote_or_url(&core, &inv, &repo, "From repository").await?;
    let wanted = read_remote_ref(&core, &inv, &repo, &from, "Ref").await?;
    networked(
        &core,
        &inv,
        &repo,
        subtree_argv("pull", &prefix, &args, &[&from, &wanted]),
    )
    .await
}

async fn subtree_push(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let (prefix, args) = prefix_and_args(&core, &inv, &repo, EXPORT_MENU, "Push subtree").await?;
    let to = read_remote_or_url(&core, &inv, &repo, "To repository").await?;
    let wanted = read_remote_ref(&core, &inv, &repo, &to, "To reference").await?;
    networked(
        &core,
        &inv,
        &repo,
        subtree_argv("push", &prefix, &args, &[&to, &wanted]),
    )
    .await
}

async fn subtree_split(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let (prefix, args) = prefix_and_args(&core, &inv, &repo, EXPORT_MENU, "Split subtree").await?;
    let commit = crate::revision::read_rev(&core, &inv, &repo, "Commit: ", None).await?;
    let argv = subtree_argv("split", &prefix, &args, &[&commit]);
    run_git(&core, &repo, SUBTREE, &argv).await.map(drop)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    register(
        reg,
        &[
            (
                "git.subtree",
                "Show the subtree menu: import or export subtrees.",
                |c, i, _| Box::pin(async move { menus::open(&c, &i, "git.subtree").await }),
            ),
            (
                "git.subtree_add",
                "Add a repository's ref as a new subtree. The remote and ref prompts default to the remote or ref \
             at point.",
                |c, i, a| Box::pin(subtree_add(c, i, a)),
            ),
            (
                "git.subtree_add_commit",
                "Add a commit as a new subtree. The revision defaults to the ref or commit at point.",
                |c, i, a| Box::pin(subtree_add_commit(c, i, a)),
            ),
            (
                "git.subtree_merge",
                "Merge a commit into a subtree. The revision defaults to the ref or commit at point.",
                |c, i, a| Box::pin(subtree_merge(c, i, a)),
            ),
            (
                "git.subtree_pull",
                "Pull a repository's ref into a subtree. The remote and ref prompts default to the remote or ref at point.",
                |c, i, a| Box::pin(subtree_pull(c, i, a)),
            ),
            (
                "git.subtree_push",
                "Push a subtree's history to a repository's ref. The remote and ref prompts default to the remote \
             or ref at point.",
                |c, i, a| Box::pin(subtree_push(c, i, a)),
            ),
            (
                "git.subtree_split",
                "Split a subtree's history off as a commit. The commit prompt defaults to the revision at point.",
                |c, i, a| Box::pin(subtree_split(c, i, a)),
            ),
        ],
    )
}
