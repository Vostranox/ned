// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Fetch and push use the remote's network lane. Pull uses the write lane. A session without a
//! controlling terminal lets Git and SSH ask for credentials through ned's askpass helper.
//! Once a job runs in the background, quit leaves it running. `git.process_kill` still stops it.

use std::ffi::OsString;
use std::sync::Arc;

use ned_base::CancelToken;
use ned_complete::session::Choice;
use ned_core::command::args::{ArgSpec, ArgValue, Args};
use ned_core::prompt::{Asker, ask};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Handler, Invocation};
use ned_git::parse::progress::{Progress, ProgressEvent};
use ned_git::repo::class::Classes;
use ned_git::{GitError, NetworkOp, RepoHandle, Scopes, WriteOutcome};
use rustc_hash::FxHashSet;
use tokio::sync::watch;

use self::Direction::{Fetch, Push};
use crate::AsyncRun;
use crate::branch;
use crate::menus::RefInput;
use crate::menus::{
    self, MenuContext, RepoConfig, args_of, choose_ref, confirm, read_git, read_text, repository, run_git,
};
use crate::process_buffer::{self, GitRun};
use crate::safety::{self, Plan, run_git_if};
use crate::sections;
use crate::status::RefKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Fetch,
    Push,
}

pub(crate) fn progress_text(remote: &str, p: &Progress) -> String {
    let mut text = String::new();
    if !remote.is_empty() {
        text.push_str(remote);
        text.push_str(": ");
    }
    if p.remote {
        text.push_str("remote: ");
    }
    text.push_str(&p.phase);
    text.push_str(": ");
    match (p.percent, p.total) {
        (Some(percent), Some(total)) => text.push_str(&format!("{percent:>3}% ({}/{total})", p.current)),
        _ => text.push_str(&p.current.to_string()),
    }
    let transfer: Vec<&str> = [p.bytes.as_deref(), p.rate.as_deref()]
        .into_iter()
        .flatten()
        .collect();
    if !transfer.is_empty() {
        text.push_str(", ");
        text.push_str(&transfer.join(" | "));
    }
    if p.done {
        text.push_str(", done.");
    }
    text
}

/// Echoes the latest progress from this job until it exits. Polling both together keeps queued
/// progress from overwriting the closing line, including when two jobs use the same remote.
pub(super) async fn with_progress<T>(core: &AsyncCx, run: impl AsyncFnOnce(watch::Sender<String>) -> T) -> T {
    let (progress, mut updates) = watch::channel(String::new());
    let job = run(progress);
    tokio::pin!(job);
    let mut last = None;
    loop {
        tokio::select! {
            biased;
            result = &mut job => {
                if let Some(text) = last {
                    let _ = core.update(|cx| cx.editor().clear_echo_if(&text));
                }
                return result;
            }
            Ok(()) = updates.changed() => {
                let text: Arc<str> = Arc::from(updates.borrow_and_update().as_str());
                let _ = core.update(|cx| cx.editor().echo_progress(Arc::clone(&text)));
                last = Some(text);
            }
        }
    }
}

pub(super) async fn run_with_progress(
    core: &AsyncCx,
    repo: &RepoHandle,
    op: NetworkOp,
    cancel: CancelToken,
) -> Result<WriteOutcome, GitError> {
    let remote = ned_git::cli::display::operand(op.remote());
    with_progress(core, async move |updates| {
        let report = Arc::new(move |event: &ProgressEvent| {
            if let ProgressEvent::Progress(p) = event {
                updates.send_replace(progress_text(&remote, p));
            }
        });
        repo.network(op, report, cancel).await
    })
    .await
}

pub(crate) async fn network(core: &AsyncCx, inv: &Invocation, repo: &RepoHandle, op: NetworkOp) -> CmdResult {
    network_outcome(core, inv, repo, op).await.map(drop)
}

pub(crate) async fn network_outcome(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    op: NetworkOp,
) -> Result<WriteOutcome, CmdError> {
    process_buffer::run(core, repo, GitRun::Network(op, inv.cancel.clone())).await
}

pub(crate) async fn repo_context(repo: &RepoHandle) -> Result<MenuContext, CmdError> {
    let mut ctx = MenuContext::default();
    menus::read_repository(repo, &mut ctx, false).await?;
    Ok(ctx)
}

/// Refuse if the branch or targets changed since the menu opened.
async fn shown_target(
    core: &AsyncCx,
    inv: &Invocation,
    refused: &str,
) -> Result<(RepoHandle, MenuContext), CmdError> {
    let shown = core.read(|r| menus::pressed_context(r.editor(), inv))?;
    let repo = repository(core, inv).await?;
    let ctx = repo_context(&repo).await?;
    if let Some(shown) = shown {
        let plan = Plan::new(refused).on(shown.branch.as_deref());
        plan.check(&repo).await?;
        if targets_changed(&shown, &ctx) {
            let branch = shown.branch.as_deref().unwrap_or("HEAD");
            return Err(CmdError::UserLiteral(
                format!("The targets of {branch} changed meanwhile: {refused}").into(),
            ));
        }
    }
    Ok((repo, ctx))
}

pub(crate) fn targets_changed(shown: &MenuContext, ctx: &MenuContext) -> bool {
    shown.branch != ctx.branch
        || [Fetch, Push].into_iter().any(|direction| {
            shown.known_push_remote(direction) != ctx.known_push_remote(direction)
                || shown.valid_upstream(direction) != ctx.valid_upstream(direction)
        })
        || upstreams(shown) != upstreams(ctx)
}

fn current_branch(ctx: &MenuContext) -> Result<String, CmdError> {
    ctx.branch
        .clone()
        .ok_or_else(|| CmdError::user("No branch is checked out"))
}

pub(crate) async fn choose_remote(
    core: &AsyncCx,
    inv: &Invocation,
    remotes: &[String],
    prompt: &str,
    default: Option<&str>,
) -> Result<String, CmdError> {
    choose_remote_as(core, inv, Asker::of(inv), remotes, prompt, default).await
}

async fn choose_remote_as(
    core: &AsyncCx,
    inv: &Invocation,
    asker: Asker,
    remotes: &[String],
    prompt: &str,
    default: Option<&str>,
) -> Result<String, CmdError> {
    if remotes.is_empty() {
        return Err(CmdError::user("No remote configured"));
    }
    let point = crate::point::AtPoint::read(core, inv)?;
    let default = default.filter(|name| remotes.iter().any(|r| r == name));
    menus::choose_with_history(
        core,
        asker,
        prompt,
        remotes,
        point.remote(remotes).or(default),
        true,
        None,
    )
    .await
}

pub(crate) async fn read_destination(
    core: &AsyncCx,
    inv: &Invocation,
    ctx: &MenuContext,
    direction: Direction,
    prompt: &str,
) -> Result<String, CmdError> {
    read_destination_as(core, inv, Asker::of(inv), ctx, direction, prompt).await
}

pub(crate) async fn read_destination_as(
    core: &AsyncCx,
    inv: &Invocation,
    asker: Asker,
    ctx: &MenuContext,
    direction: Direction,
    prompt: &str,
) -> Result<String, CmdError> {
    let remotes: Vec<_> = ctx.config.destinations(direction).cloned().collect();
    choose_remote_as(core, inv, asker, &remotes, prompt, ctx.remote()).await
}

async fn push_remote(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    ctx: &MenuContext,
    direction: Direction,
    action: &str,
) -> Result<String, CmdError> {
    if let Some(remote) = ctx.known_push_remote(direction) {
        return Ok(remote.to_owned());
    }
    let branch = current_branch(ctx)?;
    let key = format!("branch.{branch}.pushRemote");
    let prompt = format!("Set {key} and {action}");
    let remote = read_destination(core, inv, ctx, direction, &prompt).await?;
    let had = !ctx.config.all(&key).is_empty();
    menus::write_config(core, repo, &key, had, &[remote.as_str()]).await?;
    Ok(remote)
}

/// A rename rewrites the destination prefix of fetch mappings. A branch setting
/// alone must never redirect a fetch, even when both remotes have the same URL.
fn fetch_target<'a>(shown: &RepoConfig, name: &'a str, live: &'a RepoConfig) -> Option<&'a str> {
    let original = |key: &str| shown.all(&format!("remote.{name}.{key}"));
    let matches = |other: &str| {
        let current = |key: &str| live.all(&format!("remote.{other}.{key}"));
        if original("url") != current("url") || original("vcs") != current("vcs") {
            return false;
        }
        if name == other {
            return original("fetch") == current("fetch");
        }
        let from = format!(":refs/remotes/{name}/");
        let to = format!(":refs/remotes/{other}/");
        original("fetch")
            .iter()
            .map(|s| s.replacen(&from, &to, 1))
            .eq(current("fetch").iter().map(String::as_str))
    };
    if matches(name) {
        return Some(name);
    }
    let mut renamed = live
        .remotes()
        .iter()
        .filter(|r| !shown.is_remote(r) && matches(r));
    let remote = renamed.next()?;
    renamed.next().is_none().then_some(remote)
}

async fn fetch_named(core: AsyncCx, inv: Invocation, from_push_remote: bool) -> CmdResult {
    let shown = core.read(|r| menus::pressed_context(r.editor(), &inv))?;
    let repo = repository(&core, &inv).await?;
    if let Some(card) = shown {
        let name = if from_push_remote {
            card.known_push_remote(Fetch)
        } else {
            card.fetch_remote()
        };
        if let Some(name) = name {
            let live = menus::read_config(&repo).await?;
            let remote = fetch_target(&card.config, name, &live).ok_or(CmdError::Cancelled)?;
            return fetch(&core, &inv, &repo, Some(remote), &[]).await;
        }
    }
    let ctx = repo_context(&repo).await?;
    let remote = if from_push_remote {
        push_remote(&core, &inv, &repo, &ctx, Fetch, "fetch from there").await?
    } else {
        ctx.fetch_remote()
            .ok_or_else(|| CmdError::user("No upstream remote"))?
            .to_owned()
    };
    fetch(&core, &inv, &repo, Some(&remote), &[]).await
}

async fn fetch_elsewhere(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let ((repo, ctx), asker) = menus::lookup_choices(&core, &inv, "Reading fetch remotes", async {
        let repo = repository(&core, &inv).await?;
        let ctx = repo_context(&repo).await?;
        Ok((repo, ctx))
    })
    .await?;
    let remote = read_destination_as(&core, &inv, asker, &ctx, Fetch, "Fetch remote").await?;
    fetch(&core, &inv, &repo, Some(&remote), &[]).await
}

async fn fetch_all(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let args = args_of(&core, &inv, "git.fetch")?;
    network(&core, &inv, &repo, fetch_all_op(&args)).await
}

pub(crate) fn fetch_all_op(args: &[String]) -> NetworkOp {
    let args: Vec<&str> = std::iter::once("--all")
        .chain(args.iter().map(String::as_str))
        .collect();
    NetworkOp::fetch(None, &args)
}

/// Spell option-like branch names in full.
pub(crate) fn fetch_argv(args: &[String], remote: &str, refs: &[&str]) -> Vec<OsString> {
    ["fetch", "--progress"]
        .into_iter()
        .map(OsString::from)
        .chain(args.iter().map(OsString::from))
        .chain(remote.starts_with('-').then(|| OsString::from("--")))
        .chain(std::iter::once(OsString::from(remote)))
        .chain(refs.iter().map(|name| OsString::from(&*branch::branch_rev(name))))
        .collect()
}

async fn fetch(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    remote: Option<&str>,
    refs: &[&str],
) -> CmdResult {
    let args = args_of(core, inv, "git.fetch")?;
    network(core, inv, repo, fetch_op(&args, remote, refs)).await
}

pub(crate) fn fetch_op(args: &[String], remote: Option<&str>, refs: &[&str]) -> NetworkOp {
    match remote {
        Some(remote) => NetworkOp::raw(remote, Classes::REFS, fetch_argv(args, remote, refs)),
        None => {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            NetworkOp::fetch(None, &args)
        }
    }
}

/// Returns the local upstream, its remote and its merge ref there.
/// Git spells the remote `.` when one local branch tracks another.
pub(crate) fn upstreams(ctx: &MenuContext) -> Option<(&str, &str, &str)> {
    let (_, merge) = ctx.valid_upstream(Fetch).filter(|(remote, _)| *remote == ".")?;
    let local = merge.strip_prefix("refs/heads/")?;
    let get = |name: &str| ctx.config.get(&format!("branch.{local}.{name}"));
    let remote = get("remote").filter(|remote| *remote != "." && ctx.config.usable(remote, Fetch))?;
    Some((local, remote, get("merge")?))
}

/// An unforced fetch fast-forwards the local upstream without checking it out.
/// Git refuses the update if a worktree has that branch checked out.
async fn pull_into_upstream(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    const REFUSED: &str = "nothing was pulled";
    let (repo, ctx) = shown_target(&core, &inv, REFUSED).await?;
    let (local, remote, merge) = upstreams(&ctx)
        .ok_or_else(|| CmdError::user("Cannot perform background update of upstream branch"))?;
    let tip = safety::tip_of(&repo, &format!("refs/heads/{local}")).await?;
    let refspec = if merge.starts_with("refs/") {
        format!("{merge}:refs/heads/{local}")
    } else {
        to_branch(merge, local)
    };
    let op = NetworkOp::raw(remote, Classes::REFS, fetch_argv(&[], remote, &[&refspec]))
        .only_if(Plan::new(REFUSED).free(local, &tip).still(&repo));
    network(&core, &inv, &repo, op).await?;
    core.update(|_| sections::rescan(&repo, Scopes::STATUS_BUFFER))?;
    Ok(())
}

async fn fetch_branch(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let ctx = repo_context(&repo).await?;
    let remote = read_destination(&core, &inv, &ctx, Fetch, "Fetch from remote").await?;
    let names = branch::ref_names(&repo).await?;
    let candidates = names
        .remote
        .iter()
        .filter_map(|r| branch::split_remote_branch(r, ctx.config.remotes()))
        .filter(|(name, _)| *name == remote)
        .map(|(_, branch)| branch.to_owned())
        .collect::<Vec<_>>();
    let point = crate::point::AtPoint::read(&core, &inv)?;
    let at_point = point
        .remote_ref(ctx.config.remotes(), &remote)
        .filter(|(kind, _)| *kind != RefKind::Tag);
    let default = at_point.map(|(_, name)| name);
    let choice = menus::pick_with_history(
        &core,
        Asker::of(&inv),
        &format!("Fetch branch from {remote}"),
        &candidates,
        default,
        false,
        None,
    )
    .await?;
    let source = match choice {
        Choice::Candidate(c)
            if candidates.iter().any(|r| r == &*c.text) || at_point == Some((RefKind::Remote, &*c.text)) =>
        {
            tracked_ref(&ctx.config, &remote, &c.text, Fetch)
        }
        Choice::Candidate(c) => branch_ref(&c.text),
        Choice::Input(text) => {
            let branch = text.trim();
            checked_branch_ref(branch.strip_prefix("refs/heads/").unwrap_or(branch))?
        }
    };
    fetch(&core, &inv, &repo, Some(&remote), &[&source]).await
}

/// A tracking branch supplies a default only for its own remote.
async fn read_refspecs(
    core: &AsyncCx,
    inv: &Invocation,
    config: &RepoConfig,
    remote: &str,
    direction: Direction,
) -> Result<String, CmdError> {
    let push = direction == Push;
    let prompt = if push {
        format!("Push refspecs to {remote}")
    } else {
        format!("Fetch using refspec from {remote}")
    };
    let point = crate::point::AtPoint::read(core, inv)?;
    let default = point
        .remote_ref(config.remotes(), remote)
        .map(|(kind, name)| match kind {
            RefKind::Tag => tag_ref(name),
            RefKind::Remote => {
                let source = tracked_ref(config, remote, name, direction);
                if push { format!("HEAD:{source}") } else { source }
            }
            _ => branch_ref(name),
        });
    menus::read_literal(core, inv, &format!("{prompt}: "), default.map(Into::into), None).await
}

async fn fetch_refspec(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let ctx = repo_context(&repo).await?;
    let remote = read_destination(&core, &inv, &ctx, Fetch, "Fetch from remote").await?;
    let refspecs = read_refspecs(&core, &inv, &ctx.config, &remote, Fetch).await?;
    let refspecs: Vec<&str> = refspecs.split_ascii_whitespace().collect();
    if refspecs.is_empty() {
        return Err(CmdError::user("No refspec given"));
    }
    fetch(&core, &inv, &repo, Some(&remote), &refspecs).await
}

async fn fetch_modules(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    // Walk each checkout once, even if the superproject has no remote.
    let mut args = crate::submodule::foreach_args(
        true,
        &["git", "fetch", "--all", "--progress", "--no-recurse-submodules"],
    );
    args.extend(args_of(&core, &inv, "git.fetch")?);
    let repo = repository(&core, &inv).await?;
    crate::submodule::transfer(&core, &inv, &repo, args).await
}

async fn pull(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    ctx: &MenuContext,
    remote: &str,
    merge_ref: &str,
) -> CmdResult {
    let args = args_of(core, inv, "git.pull")?;
    let plan = Plan::new("nothing was pulled").on(ctx.branch.as_deref());
    let op = pull_op(&args, remote, merge_ref).only_if(plan.still(repo));
    network(core, inv, repo, op).await
}

pub(crate) fn pull_op(args: &[String], remote: &str, merge_ref: &str) -> NetworkOp {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    NetworkOp::pull(Some(remote), Some(&branch::branch_rev(merge_ref)), &args)
}

/// A branch name in a refspec. A leading `+` on its own would request a forced update.
fn branch_ref(branch: &str) -> String {
    format!("refs/heads/{branch}")
}

fn checked_branch_ref(branch: &str) -> Result<String, CmdError> {
    let full = branch_ref(branch);
    if !ned_git::worktree::valid_branch_ref(&full) {
        return Err(CmdError::user(format!("Invalid branch or revision: {branch}")));
    }
    Ok(full)
}

fn tracked_ref(config: &RepoConfig, remote: &str, branch: &str, direction: Direction) -> String {
    let specs = config.all(&format!("remote.{remote}.fetch"));
    tracking_source(specs, &format!("refs/remotes/{remote}/{branch}"), direction)
        .unwrap_or_else(|| branch_ref(branch))
}

async fn pull_push_remote(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let (repo, ctx) = shown_target(&core, &inv, "nothing was pulled").await?;
    let branch = current_branch(&ctx)?;
    let remote = push_remote(&core, &inv, &repo, &ctx, Fetch, "pull from there").await?;
    pull(&core, &inv, &repo, &ctx, &remote, &branch_ref(&branch)).await
}

async fn upstream(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    ctx: &MenuContext,
) -> Result<(String, String), CmdError> {
    let branch = current_branch(ctx)?;
    if let Some((remote, merge)) = ctx.valid_upstream(Fetch) {
        return Ok((remote.to_owned(), merge.to_owned()));
    }
    branch::set_upstream(core, inv, repo, &branch).await?;
    let ctx = repo_context(repo).await?;
    ctx.valid_upstream(Fetch)
        .map(|(remote, merge)| (remote.to_owned(), merge.to_owned()))
        .ok_or_else(|| CmdError::user(format!("{branch} has no upstream")))
}

async fn pull_upstream(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let (repo, ctx) = shown_target(&core, &inv, "nothing was pulled").await?;
    let (remote, merge) = upstream(&core, &inv, &repo, &ctx).await?;
    pull(&core, &inv, &repo, &ctx, &remote, &merge).await
}

async fn read_remote_branch(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    prompt: &str,
    default: Option<&str>,
    direction: Direction,
) -> Result<(String, String), CmdError> {
    let (mut names, config) = futures_util::try_join!(branch::ref_names(repo), menus::read_config(repo))?;
    let remotes: FxHashSet<_> = config.destinations(direction).map(String::as_str).collect();
    if remotes.is_empty() {
        return Err(CmdError::user("No remote configured"));
    }
    let usable = |name: &str| {
        branch::split_remote_branch(name, config.remotes()).is_some_and(|(r, _)| remotes.contains(r))
    };
    if remotes.len() != config.remotes().len() {
        names.remote.retain(|r| usable(r));
    }
    let point = crate::point::AtPoint::read(core, inv)?;
    let default = match &point.reference {
        Some((RefKind::Remote, name)) if names.remote.iter().any(|r| r == &**name) => Some(&**name),
        _ => default.filter(|r| usable(r)),
    };
    let choice = menus::pick_with_history(
        core,
        Asker::of(inv),
        prompt,
        &names.remote,
        default,
        false,
        Some(menus::REVISION_HISTORY),
    )
    .await?;
    let (chosen, selected) = match &choice {
        Choice::Candidate(c) => (&*c.text, true),
        Choice::Input(text) => (text.trim(), false),
    };
    let (remote, branch) = branch::split_remote_branch(chosen, config.remotes())
        .filter(|(remote, _)| remotes.contains(*remote))
        .ok_or_else(|| CmdError::user(format!("{chosen} names no remote")))?;
    let target = if selected && names.remote.iter().any(|r| r == chosen) {
        tracked_ref(&config, remote, branch, direction)
    } else {
        checked_branch_ref(branch)?
    };
    Ok((remote.to_owned(), target))
}

async fn pull_elsewhere(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let (repo, ctx) = shown_target(&core, &inv, "nothing was pulled").await?;
    let (remote, branch) = read_remote_branch(&core, &inv, &repo, "Pull", None, Fetch).await?;
    pull(&core, &inv, &repo, &ctx, &remote, &branch).await
}

async fn push(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    remote: &str,
    refspecs: &[&str],
    extra: &[&str],
) -> CmdResult {
    let args = args_of(core, inv, "git.push")?;
    network(core, inv, repo, push_op(&args, remote, refspecs, extra)).await
}

pub(crate) fn push_op(args: &[String], remote: &str, refspecs: &[&str], extra: &[&str]) -> NetworkOp {
    let args: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .chain(extra.iter().copied())
        .collect();
    NetworkOp::push(remote, refspecs, &args)
}

/// Qualify the source so a leading `+` in a branch name can't force the push.
fn to_upstream(branch: &str, merge: &str) -> String {
    format!("refs/heads/{branch}:{merge}")
}

fn to_branch(branch: &str, target: &str) -> String {
    to_upstream(branch, &branch_ref(target))
}

async fn push_push_remote(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let (repo, ctx) = shown_target(&core, &inv, "nothing was pushed").await?;
    let branch = current_branch(&ctx)?;
    let remote = push_remote(&core, &inv, &repo, &ctx, Push, "push there").await?;
    push(&core, &inv, &repo, &remote, &[&to_branch(&branch, &branch)], &[]).await
}

async fn push_upstream(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let (repo, ctx) = shown_target(&core, &inv, "nothing was pushed").await?;
    let branch = current_branch(&ctx)?;
    if let Some((remote, merge)) = ctx.valid_upstream(Push) {
        return push(&core, &inv, &repo, remote, &[&to_upstream(&branch, merge)], &[]).await;
    }
    let default = ctx.remote().map(|r| format!("{r}/{branch}"));
    let (remote, target) = read_remote_branch(
        &core,
        &inv,
        &repo,
        &format!("Set upstream of {branch} and push there"),
        default.as_deref(),
        Push,
    )
    .await?;
    let refspec = to_upstream(&branch, &target);
    push(&core, &inv, &repo, &remote, &[&refspec], &["--set-upstream"]).await
}

async fn push_elsewhere(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let (repo, ctx) = shown_target(&core, &inv, "nothing was pushed").await?;
    let branch = current_branch(&ctx)?;
    let prompt = format!("Push {branch} to");
    let (remote, target) = read_remote_branch(&core, &inv, &repo, &prompt, None, Push).await?;
    let refspec = to_upstream(&branch, &target);
    push(&core, &inv, &repo, &remote, &[&refspec], &[]).await
}

async fn push_other(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let names = branch::ref_names(&repo).await?;
    let source = choose_ref(
        &core,
        &inv,
        "Push",
        &names.all(),
        names.current.as_deref(),
        RefInput::AnyRevision,
    )
    .await?;
    let prompt = format!("Push {source} to");
    let (remote, target) = read_remote_branch(&core, &inv, &repo, &prompt, None, Push).await?;
    let source = if names.local.contains(&source) {
        format!("refs/heads/{source}")
    } else if source.starts_with(['+', '-']) || source.contains('*') {
        // Pass one revision even when its spelling suggests a force, option or wildcard.
        read_git(&repo, &["rev-parse", "--verify", "--end-of-options", &source])
            .await?
            .trim_end()
            .to_owned()
    } else {
        source
    };
    let refspec = format!("{source}:{target}");
    push(&core, &inv, &repo, &remote, &[&refspec], &[]).await
}

async fn push_refspecs(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let ctx = repo_context(&repo).await?;
    let remote = read_destination(&core, &inv, &ctx, Push, "Push to remote").await?;
    let refspecs = read_refspecs(&core, &inv, &ctx.config, &remote, Push).await?;
    let refspecs: Vec<&str> = refspecs.split_ascii_whitespace().collect();
    push(&core, &inv, &repo, &remote, &refspecs, &["--"]).await
}

/// The refspec `:` pushes only branches that exist on both sides.
async fn push_matching(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let ctx = repo_context(&repo).await?;
    let remote = read_destination(&core, &inv, &ctx, Push, "Push matching branches to").await?;
    push(&core, &inv, &repo, &remote, &[":"], &[]).await
}

/// A single source ref lets Git apply the remote's configured push destination.
fn tag_ref(tag: &str) -> String {
    format!("refs/tags/{tag}")
}

async fn push_tag(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let names = branch::ref_names(&repo).await?;
    if names.tags.is_empty() {
        return Ok(());
    }
    let tag = choose_ref(
        &core,
        &inv,
        "Push tag",
        &names.tags,
        None,
        RefInput::Tag { allow_new: false },
    )
    .await?;
    let ctx = repo_context(&repo).await?;
    let remote = read_destination(&core, &inv, &ctx, Push, &format!("Push {tag} to remote")).await?;
    push(&core, &inv, &repo, &remote, &[&tag_ref(&tag)], &[]).await
}

async fn push_tags(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let ctx = repo_context(&repo).await?;
    let remote = read_destination(&core, &inv, &ctx, Push, "Push tags to remote").await?;
    push(&core, &inv, &repo, &remote, &[], &["--tags"]).await
}

pub(crate) fn preview_op(name: &str, args: &[String], ctx: &MenuContext) -> Option<NetworkOp> {
    let asked = |what: &str| format!("<{what}>");
    let remote = asked("remote");
    let branch = ctx.branch.clone().unwrap_or_else(|| asked("branch"));
    let direction = if name.starts_with("git.push_") {
        Push
    } else {
        Fetch
    };
    let push_remote = ctx.known_push_remote(direction).unwrap_or(&remote);
    let current = ctx.fetch_remote().unwrap_or(&remote);
    let upstream = ctx.valid_upstream(direction);
    let elsewhere = to_branch(&branch, &asked("branch"));
    Some(match name {
        "git.fetch_push_remote" => fetch_op(args, Some(push_remote), &[]),
        "git.fetch_upstream" => fetch_op(args, Some(current), &[]),
        "git.fetch_elsewhere" => fetch_op(args, Some(&remote), &[]),
        "git.fetch_all" => fetch_all_op(args),
        "git.fetch_branch" => fetch_op(args, Some(&remote), &[&asked("source")]),
        "git.fetch_refspec" => fetch_op(args, Some(&remote), &[&asked("refspec")]),
        "git.pull_push_remote" => pull_op(args, push_remote, &branch_ref(&branch)),
        "git.pull_upstream" => match upstream {
            Some((remote, merge)) => pull_op(args, remote, merge),
            None => pull_op(args, &remote, &asked("branch")),
        },
        "git.pull_elsewhere" => pull_op(args, &remote, &branch_ref(&asked("branch"))),
        "git.push_push_remote" => push_op(args, push_remote, &[&to_branch(&branch, &branch)], &[]),
        "git.push_upstream" => match upstream {
            Some((remote, merge)) => push_op(args, remote, &[&to_upstream(&branch, merge)], &[]),
            None => push_op(args, &remote, &[&elsewhere], &["--set-upstream"]),
        },
        "git.push_elsewhere" => push_op(args, &remote, &[&elsewhere], &[]),
        "git.push_other" => {
            let refspec = format!("{}:refs/heads/{}", asked("source"), asked("branch"));
            push_op(args, &remote, &[&refspec], &[])
        }
        "git.push_refspecs" => push_op(args, &remote, &[&asked("refspecs")], &["--"]),
        "git.push_matching" => push_op(args, &remote, &[":"], &[]),
        "git.push_tag" => push_op(args, &remote, &[&tag_ref(&asked("tag"))], &[]),
        "git.push_tags" => push_op(args, &remote, &[], &["--tags"]),
        _ => return None,
    })
}

/// The remote must still have `tip` at deletion time.
pub(crate) async fn delete_remote_branch(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    remote: &str,
    branch: &str,
    tip: &str,
) -> CmdResult {
    let name = format!("refs/heads/{branch}");
    network(core, inv, repo, NetworkOp::delete_ref_at(remote, &name, tip)).await
}

pub(crate) fn suggested_url(origin: Option<&str>, name: &str) -> String {
    let Some(url) = origin else {
        return String::new();
    };
    let Some(slash) = url.rfind('/') else {
        return url.to_owned();
    };
    let (owner_part, repo_part) = url.split_at(slash);
    let owner_start = owner_part.rfind([':', '/']).map_or(0, |i| i + 1);
    format!("{}{name}{repo_part}", &owner_part[..owner_start])
}

async fn remote_add(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let config = menus::read_config(&repo).await?;
    let name = read_text(&core, &inv, "Remote name: ", "", None).await?;
    if name.is_empty() {
        return Err(CmdError::user("No name for the remote"));
    }
    let initial = suggested_url(config.get("remote.origin.url"), &name);
    let url = read_text(&core, &inv, "Remote url: ", &initial, None).await?;
    let fetch = args_of(&core, &inv, "git.remote")?.iter().any(|a| a == "--fetch");
    let set_default = config.get("remote.pushDefault").is_none()
        && confirm(&core, &inv, &format!("Set `remote.pushDefault' to \"{name}\"? ")).await?;
    let mut argv = vec!["remote", "add"];
    // Git's nested fetch does not insert an option separator before the name.
    let nested = fetch && !name.starts_with('-');
    if nested {
        argv.push("--fetch");
    }
    argv.extend(["--", name.as_str(), url.as_str()]);
    let classes = Classes::CONFIG | Classes::REFS;
    if nested {
        let op = NetworkOp::raw(&name, classes, argv.iter().map(Into::into).collect());
        network(&core, &inv, &repo, op).await?;
    } else {
        run_git(&core, &repo, classes, &argv).await?;
        if fetch {
            network(&core, &inv, &repo, NetworkOp::fetch(Some(&name), &[])).await?;
        }
    }
    if set_default {
        menus::write_config(&core, &repo, "remote.pushDefault", false, &[name.as_str()]).await?;
    }
    Ok(())
}

async fn remote_rename(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let ctx = repo_context(&repo).await?;
    let old = choose_remote(&core, &inv, ctx.config.remotes(), "Rename remote", ctx.remote()).await?;
    let new = read_text(&core, &inv, &format!("Rename {old} to: "), "", None).await?;
    if new.is_empty() || new == old {
        return Err(CmdError::user("Remote name unchanged"));
    }
    run_git(
        &core,
        &repo,
        Classes::CONFIG | Classes::REFS,
        &["remote", "rename", "--", &old, &new],
    )
    .await
    .map(drop)
}

async fn remote_remove(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let ctx = repo_context(&repo).await?;
    let remote = choose_remote(&core, &inv, ctx.config.remotes(), "Delete remote", ctx.remote()).await?;
    run_git(
        &core,
        &repo,
        Classes::CONFIG | Classes::REFS,
        &["remote", "remove", "--", &remote],
    )
    .await
    .map(drop)
}

async fn remote_prune(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let ctx = repo_context(&repo).await?;
    let remote = read_destination(&core, &inv, &ctx, Fetch, "Prune stale branches of remote").await?;
    let op = NetworkOp::raw(
        &remote,
        Classes::REFS,
        vec![
            "remote".into(),
            "prune".into(),
            "--".into(),
            remote.clone().into(),
        ],
    );
    network(&core, &inv, &repo, op).await
}

/// Only the tab separates columns. A ref name can contain Unicode whitespace.
pub(crate) fn listed_refs(ls_remote: &str) -> impl Iterator<Item = &str> {
    ls_remote
        .lines()
        .filter_map(|line| line.split_once('\t').map(|(_, name)| name))
}

/// Peeled tags (`refs/tags/v1^{}`) are not separate refs.
fn advertised(ls_remote: &str) -> Vec<&str> {
    listed_refs(ls_remote).filter(|r| !r.ends_with("^{}")).collect()
}

/// The part substituted for `*` on the other side of a refspec, empty for an exact match.
fn match_side<'a>(pattern: &str, name: &'a str) -> Option<&'a str> {
    match pattern.split_once('*') {
        Some((before, after)) => name.strip_prefix(before)?.strip_suffix(after),
        None => (name == pattern).then_some(""),
    }
}

fn source(refspec: &str) -> &str {
    let spec = refspec.strip_prefix('+').unwrap_or(refspec);
    match spec.split_once(':').map_or(spec, |(s, _)| s) {
        "" => "HEAD",
        name => name,
    }
}

fn destination(refspec: &str) -> Option<&str> {
    refspec.split_once(':').map(|(_, d)| d).filter(|d| !d.is_empty())
}

/// Exclusions constrain other refspecs, even when no advertised ref matches them.
fn fetch_mappings(specs: &[String]) -> impl Iterator<Item = &String> {
    specs.iter().filter(|spec| !spec.starts_with('^'))
}

/// A fetch can choose the most specific pattern. Only an unambiguous mapping to a
/// branch can change the destination of a branch push.
fn tracking_source(specs: &[String], name: &str, direction: Direction) -> Option<String> {
    let mut sources = fetch_mappings(specs)
        .filter_map(|spec| {
            let dest = destination(spec)?;
            Some((dest, source(spec).replace('*', match_side(dest, name)?)))
        })
        .filter(|(_, src)| {
            !specs
                .iter()
                .filter_map(|s| s.strip_prefix('^'))
                .any(|pattern| match_side(pattern, src).is_some())
        });
    if direction == Push {
        let (_, src) = sources.next()?;
        return (ned_git::worktree::valid_branch_ref(&src) && sources.all(|(_, other)| other == src))
            .then_some(src);
    }
    let (_, src) = sources.min_by_key(|(dest, _)| (dest.contains('*'), std::cmp::Reverse(dest.len())))?;
    // After removing the force marker, a second plus belongs to the name.
    Some(if src.starts_with('+') {
        branch_ref(&src)
    } else {
        src
    })
}

/// Git expands short source names, but matches patterns against full ref names.
fn has_source(refs: &[&str], source: &str) -> bool {
    if source.contains('*') {
        return refs.iter().any(|name| match_side(source, name).is_some());
    }
    // A pinned object need not be the tip of any advertised ref.
    if crate::revision::is_full_oid(source) || refs.contains(&source) {
        return true;
    }
    if source.starts_with("refs/") {
        return false;
    }
    [
        format!("refs/{source}"),
        tag_ref(source),
        branch_ref(source),
        format!("refs/remotes/{source}"),
        format!("refs/remotes/{source}/HEAD"),
    ]
    .iter()
    .any(|name| refs.contains(&name.as_str()))
}

fn split_refspecs(refspecs: &[String], refs: &[&str]) -> (Vec<String>, Vec<String>) {
    fetch_mappings(refspecs)
        .cloned()
        .partition(|spec| !has_source(refs, source(spec)))
}

/// A surviving wildcard protects only the destinations of advertised refs.
fn live_destinations(live: &[String], refs: &[&str]) -> FxHashSet<String> {
    let mut kept = FxHashSet::default();
    for spec in live {
        let Some(dest) = destination(spec) else {
            continue;
        };
        if dest.contains('*') {
            let src = source(spec);
            for part in refs.iter().filter_map(|name| match_side(src, name)) {
                kept.insert(dest.replace('*', part));
            }
        } else {
            kept.insert(dest.to_owned());
        }
    }
    kept
}

enum PruneScope {
    Tracking {
        remote: String,
        remotes: Vec<String>,
        kept: FxHashSet<String>,
    },
    // Git chooses which refs to delete with the remote. Recheck every matching destination.
    RemoveRemote,
}

/// The same names and object ids drive the question, the write checks and the deletions.
fn made_by<'a>(refspecs: &[String], listed: &'a str, scope: &PruneScope) -> Vec<(&'a str, &'a str)> {
    listed
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(name, _)| match scope {
            PruneScope::Tracking {
                remote,
                remotes,
                kept,
            } => name
                .strip_prefix("refs/remotes/")
                .and_then(|short| branch::split_remote_branch(short, remotes))
                .is_some_and(|(owner, _)| owner == remote && !kept.contains(*name)),
            PruneScope::RemoveRemote => true,
        })
        .filter(|(name, _)| {
            refspecs
                .iter()
                .filter_map(|s| destination(s))
                .any(|dest| match_side(dest, name).is_some())
        })
        .filter_map(|(name, value)| {
            let (oid, target) = value.split_once(' ').unwrap_or((value, ""));
            if let PruneScope::Tracking { kept, .. } = scope
                && kept.contains(target)
            {
                // A stale wildcard can also match the remote's live default-branch alias.
                return None;
            }
            Some((name, oid))
        })
        .collect()
}

/// `for-each-ref` matches whole path components, so cut the literal prefix at a slash.
fn listing_pattern(dest: &str) -> &str {
    match dest.find('*') {
        Some(star) => dest[..star].rsplit_once('/').map_or("", |(dir, _)| dir),
        None => dest,
    }
}

async fn refspec_listing(repo: &RepoHandle, stale: &[String]) -> Result<String, CmdError> {
    let mut listing = vec!["for-each-ref", "--format=%(refname) %(objectname) %(symref)"];
    listing.extend(
        stale
            .iter()
            .filter_map(|s| destination(s))
            .map(listing_pattern)
            .filter(|p| !p.is_empty()),
    );
    if listing.len() > 2 {
        read_git(repo, &listing).await
    } else {
        Ok(String::new())
    }
}

/// The tracking refs at risk, whether Git deletes them explicitly or with their remote.
fn pruning(stale: &[String], listed: String, scope: PruneScope, refused: &str) -> Plan {
    let expected = Arc::new((stale.to_vec(), listed, scope));
    Plan::new(refused).also(move |repo| {
        let expected = Arc::clone(&expected);
        Box::pin(async move {
            let (stale, listed, scope) = &*expected;
            let now = refspec_listing(&repo, stale).await?;
            if made_by(stale, &now, scope) != made_by(stale, listed, scope) {
                return Err(CmdError::user("The branches to prune changed meanwhile"));
            }
            Ok(())
        })
    })
}

/// Each write expects the fetch mappings left by the previous one.
fn with_refspecs(plan: Plan, key: &str, specs: &[String], editing: Option<&str>) -> Plan {
    let expected = Arc::new((key.to_owned(), specs.to_vec(), editing.map(str::to_owned)));
    plan.also(move |repo| {
        let expected = Arc::clone(&expected);
        Box::pin(async move {
            let (key, specs, editing) = &*expected;
            let (config, local) = menus::read_scoped_config(&repo).await?;
            // A value filter with no local match makes --replace-all append a new mapping.
            if config.all(key) != specs.as_slice()
                || editing.as_ref().is_some_and(|s| !local.all(key).contains(s))
            {
                return Err(CmdError::UserLiteral(format!("{key} changed meanwhile").into()));
            }
            Ok(())
        })
    })
}

/// Remove only the exact values that were confirmed. One unset removes duplicate values too.
/// Replace the last stale mapping with the default in one write, keeping any exclusions.
async fn prune_mappings(
    core: &AsyncCx,
    repo: &RepoHandle,
    key: &str,
    specs: &[String],
    stale: &[String],
    plan: &Plan,
    default: Option<&str>,
) -> Result<Vec<String>, CmdError> {
    let mut left = specs.to_vec();
    for spec in fetch_mappings(stale) {
        let Some(index) = left.iter().position(|value| value == spec) else {
            continue;
        };
        let agreed = with_refspecs(plan.clone(), key, &left, Some(spec));
        left.retain(|value| value != spec);
        let mut args = vec!["config", "--local", "--fixed-value"];
        if let Some(default) = default.filter(|_| fetch_mappings(&left).next().is_none()) {
            args.extend(["--replace-all", key, default, spec]);
            left.insert(index, default.to_owned());
        } else {
            args.extend(["--unset-all", key, spec]);
        }
        run_git_if(core, repo, Classes::CONFIG, &args, agreed).await?;
    }
    Ok(left)
}

/// Write the config first so a failure leaves tracking branches intact.
/// Each write must still see the branch names and object ids the user confirmed.
async fn remote_prune_refspecs(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let ctx = repo_context(&repo).await?;
    let remote = read_destination(&core, &inv, &ctx, Fetch, "Prune refspecs of remote").await?;
    let key = format!("remote.{remote}.fetch");
    let refspecs = ctx.config.all(&key);
    let out = network_outcome(&core, &inv, &repo, NetworkOp::ls_remote(&remote)).await?;
    let listed = out
        .output
        .complete_stdout("ls-remote")
        .map_err(sections::git_error)?;
    let ls_remote = String::from_utf8_lossy(&listed);
    let refs = advertised(&ls_remote);
    let (stale, live) = split_refspecs(refspecs, &refs);
    if stale.is_empty() {
        core.update(|cx| {
            cx.editor()
                .message(format!("No stale refspecs for remote {remote}"))
        })?;
        return Ok(());
    }
    let listed = refspec_listing(&repo, &stale).await?;
    if live.is_empty() {
        return all_stale(&core, &inv, &repo, &remote, &key, refspecs, listed).await;
    }
    let scope = PruneScope::Tracking {
        remote,
        remotes: ctx.config.remotes().to_vec(),
        kept: live_destinations(&live, &refs),
    };
    let branches = made_by(&stale, &listed, &scope);
    let question = match (stale.as_slice(), branches.as_slice()) {
        ([one], [(branch, _)]) => format!("Prune stale refspec {one} and branch {branch}? "),
        ([one], _) => format!("Prune stale refspec {one} and {} branches? ", branches.len()),
        (many, _) => format!(
            "Prune {} stale refspecs and {} branches? ",
            many.len(),
            branches.len()
        ),
    };
    if !confirm(&core, &inv, &question).await? {
        return Err(CmdError::user("Abort"));
    }
    // no-deref applies only to the next command. Delete each alias, never its target.
    let deletions: String = branches
        .iter()
        .map(|(name, oid)| format!("option no-deref\ndelete {name} {oid}\n"))
        .collect();
    let plan = pruning(&stale, listed, scope, "no branches were pruned");
    let left = prune_mappings(&core, &repo, &key, refspecs, &stale, &plan, None).await?;
    if deletions.is_empty() {
        return Ok(());
    }
    let plan = with_refspecs(plan, &key, &left, None);
    branch::update_refs(&core, &repo, plan, None, deletions).await
}

pub(crate) async fn set_default_refspec(
    core: &AsyncCx,
    repo: &RepoHandle,
    key: &str,
    specs: &[String],
    default: &str,
) -> CmdResult {
    let plan = Plan::new("the default was not set");
    prune_mappings(core, repo, key, specs, specs, &plan, Some(default))
        .await
        .map(drop)
}

async fn all_stale(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    remote: &str,
    key: &str,
    specs: &[String],
    listed: String,
) -> CmdResult {
    let replace = if fetch_mappings(specs).count() == specs.len() {
        format!("All of {remote}'s refspecs are stale.  replace with [d]efault refspec")
    } else {
        format!("All of {remote}'s fetch mappings are stale.  use [d]efault and keep exclusions")
    };
    let label = format!("{replace}, [r]emove remote, [a]bort ");
    match ask(core, Asker::of(inv), &ArgSpec::Char, Some(&label)).await? {
        ArgValue::Char('d') => {
            let default = format!("+refs/heads/*:refs/remotes/{remote}/*");
            set_default_refspec(core, repo, key, specs, &default).await
        }
        ArgValue::Char('r') => {
            let plan = pruning(
                specs,
                listed,
                PruneScope::RemoveRemote,
                "the remote was not removed",
            );
            run_git_if(
                core,
                repo,
                Classes::CONFIG | Classes::REFS,
                &["remote", "remove", "--", remote],
                with_refspecs(plan, key, specs, None),
            )
            .await
            .map(drop)
        }
        _ => Err(CmdError::user("Abort")),
    }
}

const COMMANDS: [(&str, &str, AsyncRun); 24] = [
    (
        "git.fetch_push_remote",
        "Fetch from the current branch's push remote. The remote prompt defaults to the remote at point.",
        |c, i, _| Box::pin(fetch_named(c, i, true)),
    ),
    (
        "git.fetch_upstream",
        "Fetch from the current branch's upstream remote.",
        |c, i, _| Box::pin(fetch_named(c, i, false)),
    ),
    (
        "git.fetch_elsewhere",
        "Fetch from a remote read with completion. The remote prompt defaults to the remote at point.",
        |c, i, a| Box::pin(fetch_elsewhere(c, i, a)),
    ),
    ("git.fetch_all", "Fetch from every remote.", |c, i, a| {
        Box::pin(fetch_all(c, i, a))
    }),
    (
        "git.fetch_branch",
        "Fetch one branch of a remote. The remote and ref prompts default to the remote or ref at point.",
        |c, i, a| Box::pin(fetch_branch(c, i, a)),
    ),
    (
        "git.fetch_refspec",
        "Fetch a refspec from a remote. The remote and ref prompts default to the remote or ref at point.",
        |c, i, a| Box::pin(fetch_refspec(c, i, a)),
    ),
    (
        "git.fetch_modules",
        "Fetch the remotes of every submodule.",
        |c, i, a| Box::pin(fetch_modules(c, i, a)),
    ),
    (
        "git.pull_into_upstream",
        "Update the current branch's local upstream from its own upstream without checking it out.",
        |c, i, a| Box::pin(pull_into_upstream(c, i, a)),
    ),
    (
        "git.pull_push_remote",
        "Pull the current branch from its push remote. The remote prompt defaults to the remote at point.",
        |c, i, a| Box::pin(pull_push_remote(c, i, a)),
    ),
    (
        "git.pull_upstream",
        "Pull the current branch from its upstream, setting one first. The upstream prompt defaults to the \
             branch at point.",
        |c, i, a| Box::pin(pull_upstream(c, i, a)),
    ),
    (
        "git.pull_elsewhere",
        "Pull a remote branch read with completion into the current branch. The target defaults to the \
             remote branch at point.",
        |c, i, a| Box::pin(pull_elsewhere(c, i, a)),
    ),
    (
        "git.push_push_remote",
        "Push the current branch to its push remote. The remote prompt defaults to the remote at point.",
        |c, i, a| Box::pin(push_push_remote(c, i, a)),
    ),
    (
        "git.push_upstream",
        "Push the current branch to its upstream, setting one first. The target defaults to the remote \
             branch at point.",
        |c, i, a| Box::pin(push_upstream(c, i, a)),
    ),
    (
        "git.push_elsewhere",
        "Push the current branch to a remote branch read with completion. The target defaults to the \
             remote branch at point.",
        |c, i, a| Box::pin(push_elsewhere(c, i, a)),
    ),
    (
        "git.push_other",
        "Push a branch or revision to a remote branch. The branch and revision prompts default to the \
             branch, ref or commit at point.",
        |c, i, a| Box::pin(push_other(c, i, a)),
    ),
    (
        "git.push_refspecs",
        "Push refspecs to a remote. The remote and ref prompts default to the remote or ref at point.",
        |c, i, a| Box::pin(push_refspecs(c, i, a)),
    ),
    (
        "git.push_matching",
        "Push the branches a remote has too. The remote prompt defaults to the remote at point.",
        |c, i, a| Box::pin(push_matching(c, i, a)),
    ),
    (
        "git.push_tag",
        "Push a tag to a remote. The remote and ref prompts default to the remote or ref at point.",
        |c, i, a| Box::pin(push_tag(c, i, a)),
    ),
    (
        "git.push_tags",
        "Push every tag to a remote. The remote prompt defaults to the remote at point.",
        |c, i, a| Box::pin(push_tags(c, i, a)),
    ),
    (
        "git.remote_add",
        "Add a remote, fetching it with the menu's -f.",
        |c, i, a| Box::pin(remote_add(c, i, a)),
    ),
    (
        "git.remote_rename",
        "Rename a remote. The remote prompt defaults to the remote at point.",
        |c, i, a| Box::pin(remote_rename(c, i, a)),
    ),
    (
        "git.remote_remove",
        "Remove a remote. The remote prompt defaults to the remote at point.",
        |c, i, a| Box::pin(remote_remove(c, i, a)),
    ),
    (
        "git.remote_prune",
        "Remove the remote-tracking branches a remote no longer has. The remote prompt defaults to the \
             remote at point.",
        |c, i, a| Box::pin(remote_prune(c, i, a)),
    ),
    (
        "git.remote_prune_refspecs",
        "Remove the fetch refspecs a remote no longer serves. The remote prompt defaults to the remote at point.",
        |c, i, a| Box::pin(remote_prune_refspecs(c, i, a)),
    ),
];

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    for (name, doc, run) in COMMANDS {
        reg.command(CommandDef::anywhere(name, doc, Handler::Async(run)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_remotes_branch_named_like_an_option_is_fetched_in_full() {
        let words = |argv: &[OsString]| {
            argv.iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            words(&fetch_argv(&[], "origin", &["--upload-pack=x"])),
            ["fetch", "--progress", "origin", "refs/heads/--upload-pack=x"]
        );
        let pull = pull_op(&[], "origin", "--upload-pack=x");
        assert_eq!(
            words(pull.invocation().args()),
            ["pull", "--progress", "origin", "refs/heads/--upload-pack=x"]
        );
    }

    #[test]
    fn stale_refspecs_match_no_remote_branch() {
        let refs = advertised("abc\trefs/heads/main\nabd\trefs/heads/topic\nabe\trefs/tags/v1^{}\n");
        let specs = [
            "+refs/heads/*:refs/remotes/origin/*".to_owned(),
            "+refs/heads/gone:refs/remotes/origin/gone".to_owned(),
            "+refs/pull/*:refs/remotes/origin/pr/*".to_owned(),
            "+refs/tags/v1^{}:refs/tags/v1".to_owned(),
        ];
        let (stale, live) = split_refspecs(&specs, &refs);
        assert_eq!(
            stale,
            [
                "+refs/heads/gone:refs/remotes/origin/gone",
                "+refs/pull/*:refs/remotes/origin/pr/*",
                "+refs/tags/v1^{}:refs/tags/v1"
            ]
        );
        assert_eq!(
            split_refspecs(&specs[..1], &[]).0,
            specs[..1],
            "an empty remote leaves every refspec stale"
        );
        let scope = PruneScope::Tracking {
            remote: "origin".into(),
            remotes: vec!["origin".into()],
            kept: live_destinations(&live, &refs),
        };
        let listed = "refs/remotes/origin/gone 1a\nrefs/remotes/origin/main 2b\n\
                      refs/remotes/origin/pr/1 3c\nrefs/tags/v1 4d\n";
        assert_eq!(
            made_by(&stale, listed, &scope),
            [
                ("refs/remotes/origin/gone", "1a"),
                ("refs/remotes/origin/pr/1", "3c")
            ]
        );
        assert_eq!(
            listing_pattern("refs/remotes/origin/pr/*"),
            "refs/remotes/origin/pr"
        );
        assert_eq!(listing_pattern("refs/remotes/origin/pr-*"), "refs/remotes/origin");
        assert_eq!(
            listing_pattern("refs/remotes/origin/gone"),
            "refs/remotes/origin/gone"
        );
    }

    #[test]
    fn fetch_does_not_follow_changed_mappings_or_guess_between_renames() {
        let mut shown = RepoConfig::default();
        shown.set("remote.origin.url", &["../peer"]);
        shown.set("remote.origin.fetch", &["+refs/heads/*:refs/remotes/origin/*"]);
        let mut live = shown.clone();
        live.set("remote.origin.fetch", &["+refs/heads/*:refs/remotes/fork/*"]);
        assert_eq!(fetch_target(&shown, "origin", &live), None);
        for name in ["first", "second"] {
            live.set(&format!("remote.{name}.url"), &["../peer"]);
            live.set(
                &format!("remote.{name}.fetch"),
                &[&format!("+refs/heads/*:refs/remotes/{name}/*")],
            );
        }
        assert_eq!(fetch_target(&shown, "origin", &live), None);
    }

    #[test]
    fn branch_pushes_follow_only_unambiguous_included_heads() {
        let mut config = RepoConfig::default();
        let normal = "+refs/heads/*:refs/remotes/origin/*";
        let alias = "+refs/heads/past/*:refs/remotes/origin/release/*";
        let tags = "+refs/tags/*:refs/remotes/origin/release/*";
        for (specs, expected) in [
            (vec![alias], "refs/heads/past/v1"),
            (vec![alias, alias], "refs/heads/past/v1"),
            (vec![normal, alias], "refs/heads/release/v1"),
            (vec![alias, "^refs/heads/past/*"], "refs/heads/release/v1"),
            (
                vec![normal, alias, "^refs/heads/release/v1"],
                "refs/heads/past/v1",
            ),
            (vec![tags], "refs/heads/release/v1"),
        ] {
            config.set("remote.origin.fetch", &specs);
            assert_eq!(tracked_ref(&config, "origin", "release/v1", Push), expected);
        }
    }

    #[test]
    fn overlapping_patterns_map_only_the_matched_part_in_either_direction() {
        let specs = [
            "+refs/pull/*/head:refs/remotes/origin/pr-*".to_owned(),
            "+refs/heads/*:refs/remotes/origin/*".to_owned(),
            "+refs/heads/past/*:refs/remotes/origin/pr-*".to_owned(),
        ];
        let refs = ["refs/pull/42/head", "refs/heads/main"];
        let (stale, live) = split_refspecs(&specs, &refs);
        let scope = PruneScope::Tracking {
            remote: "origin".into(),
            remotes: vec!["origin".into()],
            kept: live_destinations(&live, &refs),
        };
        let listed = "refs/remotes/origin/pr-42 a\nrefs/remotes/origin/pr-43 b\n";
        assert_eq!(
            made_by(&stale, listed, &scope),
            [("refs/remotes/origin/pr-43", "b")]
        );
        assert_eq!(
            tracking_source(&specs, "refs/remotes/origin/pr-42", Fetch).as_deref(),
            Some("refs/pull/42/head")
        );
    }
}
