// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::ffi::OsString;

use ned_core::command::Args;
use ned_core::{AsyncCx, CmdError, CmdResult, Invocation};
use ned_git::repo::class::Classes;
use ned_git::{NetworkOp, RepoHandle};

use crate::branch::ref_names;
use crate::menus::{self, confirm, read_config, read_git, read_text, repository, run_git};
use crate::remote::{self, Direction::Fetch};

pub(crate) async fn read_remote(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    prompt: &str,
) -> Result<String, CmdError> {
    let ctx = remote::repo_context(repo).await?;
    remote::read_destination(core, inv, &ctx, Fetch, prompt).await
}

async fn default_branch(repo: &RepoHandle, remote: &str) -> Option<String> {
    let head = format!("refs/remotes/{remote}/HEAD");
    let out = read_git(repo, &["symbolic-ref", &head]).await.ok()?;
    out.trim_end_matches(['\r', '\n'])
        .strip_prefix(&format!("refs/remotes/{remote}/"))
        .map(str::to_owned)
}

async fn set_default_branch(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    remote: &str,
    new: &str,
    old: &str,
    rename: bool,
) -> CmdResult {
    remote::network(core, inv, repo, NetworkOp::fetch(Some(remote), &["--prune"])).await?;
    let set_head = ["remote", "set-head", "--", remote, new];
    run_git(core, repo, Classes::REFS, &set_head).await?;
    let listed = read_git(
        repo,
        &[
            "for-each-ref",
            "refs/heads",
            "--format=%(refname:strip=2)\t%(upstream)",
        ],
    )
    .await?;
    let mut branches: Vec<(String, String)> = listed
        .lines()
        .map(|line| {
            let (branch, upstream) = line.split_once('\t').unwrap_or((line, ""));
            (branch.to_owned(), upstream.to_owned())
        })
        .collect();
    let has = |name: &str, branches: &[(String, String)]| branches.iter().any(|(b, _)| b == name);
    if rename && has(old, &branches) && !has(new, &branches) {
        run_git(
            core,
            repo,
            Classes::REFS | Classes::CONFIG,
            &["branch", "--move", "--", old, new],
        )
        .await?;
        if let Some(entry) = branches.iter_mut().find(|(b, _)| b == old) {
            entry.0 = new.to_owned();
        }
    }
    // Only a bare answer denotes both the local and the remote-tracking branch.
    let qualified = !rename && (old.starts_with("refs/heads/") || old.starts_with("refs/remotes/"));
    let local_old = format!("refs/heads/{old}");
    let local_new = format!("refs/heads/{new}");
    let remote_old = format!("refs/remotes/{remote}/{old}");
    let remote_new = format!("refs/remotes/{remote}/{new}");
    let local = has(new, &branches);
    for (branch, upstream) in &branches {
        let matches = if qualified {
            upstream == old
        } else {
            *upstream == local_old || *upstream == remote_old
        };
        if !matches {
            continue;
        }
        let target = if local && upstream.starts_with("refs/heads/") {
            &local_new
        } else {
            &remote_new
        };
        // git refuses a branch as its own upstream, which would stop the loop halfway.
        if target.strip_prefix("refs/heads/") == Some(branch.as_str()) {
            continue;
        }
        run_git(
            core,
            repo,
            Classes::CONFIG,
            &["branch", "--set-upstream-to", target, "--", branch],
        )
        .await?;
    }
    Ok(())
}

/// Upstreams may still need retargeting when the new local branch already exists.
pub(super) async fn update_default_branch(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let config = read_config(&repo).await?;
    let remote = config
        .primary_fetch_remote()
        .ok_or_else(|| CmdError::user("Cannot determine primary remote"))?;
    let old = default_branch(&repo, remote).await;
    core.update(|cx| cx.editor().message("Determining default branch..."))?;
    let args = ["ls-remote", "--symref", "--", remote, "HEAD"].map(OsString::from);
    let op = NetworkOp::raw(remote, Classes::empty(), args.into());
    let listed = remote::network_outcome(&core, &inv, &repo, op).await?;
    core.update(|cx| cx.editor().message("Determining default branch...done"))?;
    let listing = String::from_utf8_lossy(&listed.output.stdout);
    let new = listing
        .lines()
        .find_map(|line| line.strip_prefix("ref: refs/heads/")?.strip_suffix("\tHEAD"))
        .ok_or_else(|| CmdError::user("Cannot determine new default branch"))?;
    if old.as_deref() == Some(new) {
        let prompt = format!(
            "Name of default branch is still `{new}', but the upstreams of some local branches might need \
             updating. Name of upstream branches to replace with `{new}': "
        );
        let point = crate::point::AtPoint::read(&core, &inv)?;
        let old_branch = point
            .reference
            .as_ref()
            .and_then(|(kind, name)| match kind {
                crate::status::RefKind::Local | crate::status::RefKind::Head => Some(name.as_ref()),
                crate::status::RefKind::Remote => name.strip_prefix(&format!("{remote}/")),
                crate::status::RefKind::Tag => None,
            })
            .filter(|old| *old != new);
        let replaced = match old_branch {
            Some(old) => menus::read_literal(&core, &inv, &prompt, Some(old.into()), None).await?,
            None => read_text(&core, &inv, &prompt, "", None).await?,
        };
        let replaced = replaced.trim_ascii();
        if replaced.is_empty() {
            return Ok(());
        }
        let qualified = crate::branch::split_remote_branch(replaced, config.remotes())
            .map(|_| format!("refs/remotes/{replaced}"));
        let old = qualified.as_deref().unwrap_or(replaced);
        return set_default_branch(&core, &inv, &repo, remote, new, old, false).await;
    }
    let old = match old {
        Some(old) => old,
        None => {
            let names = ref_names(&repo).await?;
            let others: Vec<String> = names.local.iter().filter(|b| **b != new).cloned().collect();
            let prompt = format!("Name of old default branch to be renamed to `{new}'");
            menus::choose_ref(
                &core,
                &inv,
                &prompt,
                &others,
                Some("master"),
                menus::RefInput::Branch { allow_new: true },
            )
            .await?
        }
    };
    let question =
        format!("Default branch changed from `{old}' to `{new}' on {remote}.  Do the same locally? ");
    if !confirm(&core, &inv, &question).await? {
        return Err(CmdError::user("Abort"));
    }
    set_default_branch(&core, &inv, &repo, remote, new, &old, true).await
}

/// `--unshallow` deepens history but leaves a single-branch fetch refspec in place.
pub(super) async fn remote_unshallow(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let ctx = remote::repo_context(&repo).await?;
    let remote = match ctx.fetch_remote() {
        Some(remote) => remote.to_owned(),
        None => remote::read_destination(&core, &inv, &ctx, Fetch, "Unshallow remote").await?,
    };
    let key = format!("remote.{remote}.fetch");
    let standard = format!("+refs/heads/*:refs/remotes/{remote}/*");
    let specs = ctx.config.all(&key);
    let mut args = vec!["--unshallow".to_owned()];
    if let [only] = specs
        && !only.contains('*')
        && !only.starts_with('^')
        && ctx.local.all(&key) == specs
    {
        let question = format!("Also replace refspec {only} with {standard}? ");
        if confirm(&core, &inv, &question).await? {
            // Otherwise Git also updates the destination of the mapping being replaced.
            args.push("--refmap=".to_owned());
            let fetch = remote::fetch_op(&args, Some(&remote), &[&standard]);
            remote::network(&core, &inv, &repo, fetch).await?;
            return remote::set_default_refspec(&core, &repo, &key, specs, &standard).await;
        }
    }
    remote::network(&core, &inv, &repo, remote::fetch_op(&args, Some(&remote), &[])).await
}
