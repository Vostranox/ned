// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

use std::borrow::Cow;
use std::sync::Arc;

use ned_base::CancelToken;
use ned_core::command::args::{ArgSpec, ArgValue, Args};
use ned_core::prompt::{Asker, ask};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Handler, Invocation};
use ned_git::cli::{Input, Invocation as GitInvocation};
use ned_git::parse::log::StashEntry;
use ned_git::parse::sequencer::SequenceKind;
use ned_git::repo::class::Classes;
use ned_git::{RepoHandle, WriteOp, WriteOutcome};
use ned_platform::fs::Vfs;
use rustc_hash::FxHashSet;

use crate::AsyncRun;
use crate::menus::RefInput;
use crate::menus::{self, args_of, choose_ref, confirm, read_git, read_text, repository, run_git};
use crate::process_buffer::{self, GitRun};
use crate::safety::{self, Head, Loss, Plan, chosen_commit, commit_of, run_git_if, tip_of};
use crate::{rebase, remote, stash};

pub(crate) const MENU: &str = "git.branch";

const CHECKOUT: Classes = Classes::INDEX.union(Classes::WORKTREE).union(Classes::REFS);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RefNames {
    pub current: Option<String>,
    pub local: Vec<String>,
    /// Remote-tracking branches (`origin/main`), without the remotes' `HEAD`.
    pub remote: Vec<String>,
    pub tags: Vec<String>,
}

/// A cloned ref's short name can look like a Git option. Qualify it in that case.
pub(crate) fn branch_rev(name: &str) -> Cow<'_, str> {
    if name.starts_with('-') {
        format!("refs/heads/{name}").into()
    } else {
        name.into()
    }
}

pub(crate) fn ambiguous_names<'a>(names: impl Iterator<Item = &'a str>) -> FxHashSet<&'a str> {
    let mut seen = FxHashSet::default();
    names.filter(|&name| !seen.insert(name)).collect()
}

impl RefNames {
    pub(crate) fn parse(out: &str, current: Option<String>) -> RefNames {
        let mut names = RefNames {
            current,
            ..RefNames::default()
        };
        for line in out.lines() {
            if let Some(local) = line.strip_prefix("refs/heads/") {
                names.local.push(local.to_owned());
            } else if let Some(remote) = line.strip_prefix("refs/remotes/") {
                if !remote.ends_with("/HEAD") {
                    names.remote.push(remote.to_owned());
                }
            } else if let Some(tag) = line.strip_prefix("refs/tags/") {
                names.tags.push(tag.to_owned());
            }
        }
        names
    }

    /// Even a hidden tag can make a branch name ambiguous to Git.
    fn refs(&self) -> impl Iterator<Item = (&'static str, &String, bool)> {
        let refs = self
            .local
            .iter()
            .map(|n| ("heads", n))
            .chain(self.remote.iter().map(|n| ("remotes", n)))
            .chain(self.tags.iter().map(|n| ("tags", n)));
        let ambiguous = ambiguous_names(refs.clone().map(|(_, name)| name.as_str()));
        refs.map(move |(kind, name)| (kind, name, ambiguous.contains(name.as_str())))
    }

    pub(crate) fn all(&self) -> Vec<String> {
        self.revisions(true)
    }

    pub(crate) fn contains_ref(&self, full: &str) -> bool {
        let listed = |prefix: &str, names: &[String]| {
            full.strip_prefix(prefix)
                .is_some_and(|name| names.iter().any(|n| n == name))
        };
        listed("refs/heads/", &self.local)
            || listed("refs/remotes/", &self.remote)
            || listed("refs/tags/", &self.tags)
    }

    pub(crate) fn revisions(&self, include_current: bool) -> Vec<String> {
        self.refs()
            .filter(|(kind, name, ambiguous)| {
                // The ref at point can still be the default when merging into this branch.
                include_current || *ambiguous || *kind != "heads" || Some(*name) != self.current.as_ref()
            })
            .map(|(kind, name, ambiguous)| {
                if ambiguous || name.starts_with('-') {
                    format!("refs/{kind}/{name}")
                } else {
                    name.clone()
                }
            })
            .collect()
    }

    fn checkout_refs(&self, branches_only: bool) -> Vec<String> {
        self.refs()
            .filter_map(|(kind, name, ambiguous)| {
                if branches_only && kind == "tags" {
                    return None;
                }
                if ambiguous || name.starts_with('-') {
                    return Some(format!("refs/{kind}/{name}"));
                }
                (branches_only || kind != "heads" || Some(name) != self.current.as_ref())
                    .then(|| name.clone())
            })
            .collect()
    }

    /// `git worktree add` detaches HEAD when given a full branch ref.
    pub(crate) fn worktree_rev<'a>(&self, rev: &'a str) -> &'a str {
        rev.strip_prefix("refs/heads/")
            .filter(|short| !short.starts_with('-') && self.local.iter().any(|name| name == *short))
            .unwrap_or(rev)
    }

    pub(crate) fn split_remote<'a>(&self, name: &'a str, remotes: &[String]) -> Option<(&'a str, &'a str)> {
        if !self.remote.iter().any(|r| r == name) {
            return None;
        }
        split_remote_branch(name, remotes)
    }
}

/// Remote names can contain slashes. Use the longest match even for a new branch.
pub(crate) fn split_remote_branch<'a>(name: &'a str, remotes: &[String]) -> Option<(&'a str, &'a str)> {
    remotes
        .iter()
        .filter_map(|r| {
            let branch = name.strip_prefix(r.as_str())?.strip_prefix('/')?;
            Some((&name[..r.len()], branch))
        })
        .filter(|(_, branch)| !branch.is_empty())
        .max_by_key(|(remote, _)| remote.len())
}

pub(crate) async fn ref_names(repo: &RepoHandle) -> Result<RefNames, CmdError> {
    let out = read_git(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads",
            "refs/remotes",
            "refs/tags",
        ],
    )
    .await?;
    Ok(RefNames::parse(&out, repo.branch()))
}

/// Use the same live HEAD for both results. The snapshot may predate a switch.
pub(crate) async fn refs_and_head(repo: &RepoHandle) -> Result<(RefNames, Head), CmdError> {
    let mut names = ref_names(repo).await?;
    let head = Head::read(repo).await?;
    names.current.clone_from(&head.branch);
    Ok((names, head))
}

pub(super) async fn head_branch(repo: &RepoHandle) -> Result<Option<String>, CmdError> {
    let out = read_git(repo, &["branch", "--show-current"]).await?;
    Ok(out
        .lines()
        .next()
        .filter(|name| !name.is_empty())
        .map(str::to_owned))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Target<'a> {
    /// Checkout resolves branch shorthand and preserves the attachment of literal `HEAD`.
    Revision(&'a str),
    Branch(&'a str),
    Detached(&'a str),
    New(&'a str, &'a str),
    Tracking(&'a str, &'a str),
    Orphan(&'a str, &'a str),
}

fn checkout_argv(switches: Vec<String>, target: Target<'_>) -> Vec<String> {
    let (command, rest): (_, &[&str]) = match &target {
        Target::Revision(rev) => ("checkout", &[rev, "--"]),
        Target::Branch(branch) if branch.starts_with('-') => ("switch", &["--", branch]),
        Target::Branch(branch) => ("switch", std::slice::from_ref(branch)),
        Target::Detached(rev) => ("switch", &["--detach", rev]),
        Target::New(name, start) => ("switch", &["-c", name, start]),
        Target::Tracking(name, start) => ("switch", &["--track", "-c", name, start]),
        Target::Orphan(name, start) => ("checkout", &["--orphan", name, start]),
    };
    std::iter::once(command.to_owned())
        .chain(switches)
        .chain(rest.iter().map(|s| (*s).to_owned()))
        .collect()
}

fn as_checkout(mut argv: Vec<String>) -> Vec<String> {
    argv[0] = "checkout".to_owned();
    for arg in &mut argv[1..] {
        match arg.as_str() {
            "-c" => *arg = "-b".to_owned(),
            "-C" => *arg = "-B".to_owned(),
            _ => {}
        }
    }
    // A missing branch must never become a path to restore from the index.
    if argv.last().is_none_or(|arg| arg != "--") {
        argv.push("--".to_owned());
    }
    argv
}

/// `git checkout` can leave a merge or rebase in progress when `git switch` refuses.
async fn switching(repo: &RepoHandle, argv: Vec<String>) -> Result<Vec<String>, CmdError> {
    let kind = rebase::sequence_kind(repo).await?;
    Ok(if kind.is_some_and(|kind| kind != SequenceKind::Bisect) {
        as_checkout(argv)
    } else {
        argv
    })
}

pub(crate) async fn switch_argv(repo: &RepoHandle, args: &[&str]) -> Result<Vec<String>, CmdError> {
    let argv = std::iter::once("switch")
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect();
    switching(repo, argv).await
}

/// Both merge and cherry-pick can switch to an existing local branch. Only
/// switch accepts a branch after `--`. Checkout would treat it as a path.
pub(crate) async fn switch_local(repo: &RepoHandle, name: &str) -> Result<Vec<String>, CmdError> {
    if name.starts_with('-') {
        return Ok(["switch", "--no-overwrite-ignore", "--", name]
            .map(str::to_owned)
            .into());
    }
    switch_argv(repo, &["--no-overwrite-ignore", name]).await
}

/// Undo a temporary checkout only if both tips and the destination index are unchanged.
pub(crate) async fn switch_back(
    core: &AsyncCx,
    repo: &RepoHandle,
    from: &Head,
    to: &Head,
    plan: Plan,
) -> CmdResult {
    let Some(back) = &to.commit else {
        return Ok(());
    };
    let mut plan = plan.head(from).sequence(None);
    let args = match to.branch.as_deref() {
        Some("-") => return Ok(()),
        Some(name) => {
            plan = plan.names(&format!("refs/heads/{name}"), Some(back));
            ["switch", "--no-overwrite-ignore", "--", name]
        }
        None => ["switch", "--no-overwrite-ignore", "--detach", back.as_str()],
    };
    run_git_if(core, repo, CHECKOUT, &args, plan).await.map(drop)
}

pub(crate) async fn switch(
    core: &AsyncCx,
    repo: &RepoHandle,
    classes: Classes,
    args: &[&str],
) -> Result<WriteOutcome, CmdError> {
    run_git(core, repo, classes, &switch_argv(repo, args).await?).await
}

pub(crate) async fn checkout(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    target: Target<'_>,
) -> CmdResult {
    let argv = checkout_argv(args_of(core, inv, MENU)?, target);
    // Never translate `switch -- -name` to checkout, which would restore a path.
    let argv = if matches!(target, Target::Revision(_) | Target::Orphan(..))
        || matches!(target, Target::Branch(b) if b.starts_with('-'))
    {
        argv
    } else {
        switching(repo, argv).await?
    };
    run_git(core, repo, CHECKOUT, &argv).await.map(drop)
}

async fn previous_branch(repo: &RepoHandle) -> Option<String> {
    let previous = read_git(repo, &["rev-parse", "--abbrev-ref", "@{-1}"])
        .await
        .ok()?;
    Some(previous.trim().to_owned()).filter(|p| !p.is_empty())
}

/// Previous checkouts and tracking names can expand to local branches. Reflog entries name commits.
fn branch_shorthand(name: &str) -> bool {
    let Some((branch, selector)) = name.strip_suffix('}').and_then(|s| s.rsplit_once("@{")) else {
        return false;
    };
    if let Some(n) = selector.strip_prefix('-') {
        return branch.is_empty() && n.parse::<u32>().is_ok_and(|n| n > 0);
    }
    !branch.contains("...")
        && ["u", "upstream", "push"]
            .iter()
            .any(|s| selector.eq_ignore_ascii_case(s))
}

async fn checkout_command(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let names = ref_names(&repo).await?;
    let point = crate::point::AtPoint::read(&core, &inv)?;
    let default = match point.revision() {
        Some(rev) => Some(rev.to_owned()),
        None => previous_branch(&repo).await,
    };
    let rev = choose_ref(
        &core,
        &inv,
        "Checkout",
        &names.checkout_refs(false),
        default.as_deref(),
        RefInput::Revision,
    )
    .await?;
    let name = if rev == "-" { "@{-1}" } else { &rev };
    let local = name.strip_prefix("refs/heads/").unwrap_or(name);
    let target = if name == "HEAD" || branch_shorthand(name) {
        // Only checkout can choose attachment from local branch shorthand and the live HEAD in one step.
        Target::Revision(name)
    } else if names.local.iter().any(|branch| branch == local) {
        Target::Branch(local)
    } else if name.starts_with("refs/")
        || names.remote.contains(&rev)
        || names.tags.contains(&rev)
        || name.contains("...")
    {
        // Checkout and switch --detach accept A...B as a single merge base.
        Target::Detached(name)
    } else {
        typed_checkout_target(&core, &repo, name, &inv.cancel).await?
    };
    checkout(&core, &inv, &repo, target).await
}

/// Only a quiet exit 1 means Git can try guessing a remote branch.
async fn typed_checkout_target<'a>(
    core: &AsyncCx,
    repo: &RepoHandle,
    name: &'a str,
    cancel: &CancelToken,
) -> Result<Target<'a>, CmdError> {
    let probe = GitInvocation::read(["rev-parse", "--verify", "--quiet", "--end-of-options", name]);
    let out = repo
        .run(probe, cancel.clone())
        .await
        .map_err(crate::sections::git_error)?;
    if out.code() == Some(1) && out.stderr.is_empty() {
        // Unlike checkout, switch guesses a tracking branch even for an existing path.
        let path = repo.paths().worktree.join(name);
        let entries = core.services().vfs.lstat_many(vec![path]).await;
        if matches!(entries.as_slice(), [Some(_)]) {
            return Err(CmdError::user(format!(
                "{name} is a worktree path. Choose a branch explicitly."
            )));
        }
        return Ok(Target::Branch(name));
    }
    out.complete_stdout("rev-parse")
        .map_err(crate::sections::git_error)?;
    Ok(Target::Detached(name))
}

/// Ask Git for the configured upstream even if the tracking ref has been pruned.
/// No row means no such local branch. An empty field means it has no tracking ref.
pub(crate) async fn local_upstream(repo: &RepoHandle, local: &str) -> Result<Option<String>, CmdError> {
    let name = format!("refs/heads/{local}");
    let refs = read_git(
        repo,
        &["for-each-ref", "--format=%(refname)%00%(upstream)", &name],
    )
    .await?;
    // A ref pattern also matches branches below it, e.g. topic/sub.
    Ok(refs.lines().find_map(|line| {
        let (branch, upstream) = line.split_once('\0')?;
        (branch == name).then(|| upstream.to_owned())
    }))
}

pub(crate) fn check_upstream(local: &str, remote: &str, upstream: Option<&str>) -> Result<bool, CmdError> {
    match upstream {
        None => Ok(false),
        Some(name) if name.strip_prefix("refs/remotes/") == Some(remote) => Ok(true),
        Some(_) => Err(CmdError::user(format!(
            "Local branch {local} does not track {remote}; choose another local branch name"
        ))),
    }
}

async fn branch_checkout(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let names = ref_names(&repo).await?;

    let branch = choose_ref(
        &core,
        &inv,
        "Checkout branch",
        &names.checkout_refs(true),
        None,
        RefInput::Branch { allow_new: true },
    )
    .await?;
    let local = branch.strip_prefix("refs/heads/").unwrap_or(&branch);
    if names.local.iter().any(|name| name == local) {
        return checkout(&core, &inv, &repo, Target::Branch(local)).await;
    }
    let config = menus::read_config(&repo).await?;
    let tracking = branch.strip_prefix("refs/remotes/").unwrap_or(&branch);
    if let Some((remote, local)) = names.split_remote(tracking, config.remotes()) {
        let full = format!("refs/remotes/{tracking}");
        // Reuse only a tracking branch. Git handles a name collision on creation.
        if local_upstream(&repo, local).await?.as_deref() == Some(full.as_str()) {
            return checkout(&core, &inv, &repo, Target::Branch(local)).await;
        }
        checkout(&core, &inv, &repo, Target::Tracking(local, &full)).await?;
        if config.get("remote.pushDefault") != Some(remote) {
            let key = format!("branch.{local}.pushRemote");
            menus::write_config(&core, &repo, &key, false, &[remote]).await?;
        }
        return Ok(());
    }
    let start = read_start(&core, &inv, &names, &format!("Create {branch} starting at")).await?;
    checkout(&core, &inv, &repo, Target::New(&branch, &start)).await
}

async fn read_start(
    core: &AsyncCx,
    inv: &Invocation,
    names: &RefNames,
    prompt: &str,
) -> Result<String, CmdError> {
    choose_ref(
        core,
        inv,
        prompt,
        &names.all(),
        names.current.as_deref(),
        RefInput::Revision,
    )
    .await
}

fn suggested_name(names: &RefNames, start: &str, remotes: &[String]) -> String {
    names
        .split_remote(start, remotes)
        .map(|(_, branch)| branch.to_owned())
        .unwrap_or_default()
}

enum Start {
    Revision(String),
    /// The stash its selector meant as the prompt opened. A newer stash takes over the number.
    Stash(StashEntry),
}

async fn read_new_branch(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    verb: &str,
) -> Result<(Start, String), CmdError> {
    let names = ref_names(repo).await?;
    let stashes = stash::numbered(core, inv, repo).await?;
    let start = read_start(core, inv, &names, &format!("{verb} starting at")).await?;
    let stash = stashes.into_iter().find(|entry| entry.selector == start);
    let config = menus::read_config(repo).await?;
    let suggestion = suggested_name(&names, &start, config.remotes());
    let name = read_text(core, inv, "Name for new branch: ", &suggestion, None).await?;
    let name = name.trim().to_owned();
    if name.is_empty() {
        return Err(CmdError::user("No name for the new branch"));
    }
    Ok((stash.map_or(Start::Revision(start), Start::Stash), name))
}

async fn branch_and_checkout(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let (start, name) = read_new_branch(&core, &inv, &repo, "Create and checkout branch").await?;
    match start {
        Start::Stash(entry) => {
            if let Some(arg) = args_of(&core, &inv, MENU)?.first() {
                return Err(CmdError::user(format!("Stash branch takes no {arg}")));
            }
            stash::make_branch(&core, &repo, &name, &entry).await
        }
        Start::Revision(rev) => checkout(&core, &inv, &repo, Target::New(&name, &rev)).await,
    }
}

async fn branch_create(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let (start, name) = read_new_branch(&core, &inv, &repo, "Create branch").await?;
    let start = match start {
        Start::Stash(entry) => entry.oid,
        Start::Revision(rev) => rev,
    };
    let args = create_argv(args_of(&core, &inv, MENU)?, name, start);
    run_git(&core, &repo, Classes::REFS, &args).await.map(drop)
}

fn create_argv(mut args: Vec<String>, name: String, start: String) -> Vec<String> {
    args.insert(0, "branch".to_owned());
    args.extend(["--".to_owned(), name, start]);
    args
}

async fn unpushed_base(repo: &RepoHandle, branch: &str, tip: &str) -> Result<Option<String>, CmdError> {
    let upstream = format!("{branch}@{{upstream}}");
    let inv = GitInvocation::read(["rev-parse", "--verify", "--quiet", &upstream]);
    let has_upstream = repo
        .run(inv, CancelToken::detached())
        .await
        .map_err(crate::sections::git_error)?
        .success();
    if !has_upstream {
        return Ok(None);
    }
    let ahead = read_git(repo, &["rev-list", "--count", &format!("{upstream}..{tip}")]).await?;
    if ahead.trim() == "0" {
        return Ok(None);
    }
    let base = read_git(repo, &["merge-base", tip, &upstream]).await?;
    Ok(Some(base.trim().to_owned()))
}

async fn modified(repo: &RepoHandle) -> Result<bool, CmdError> {
    let out = read_git(repo, &["status", "--porcelain", "--untracked-files=no"]).await?;
    Ok(!out.trim().is_empty())
}

/// Git locks the refs while checking their tips.
pub(crate) async fn update_refs(
    core: &AsyncCx,
    repo: &RepoHandle,
    plan: Plan,
    message: Option<&str>,
    commands: String,
) -> CmdResult {
    let op = ref_transaction(repo, plan, message, commands);
    process_buffer::run(core, repo, GitRun::Write(op)).await.map(drop)
}

pub(crate) fn ref_transaction(
    repo: &RepoHandle,
    plan: Plan,
    message: Option<&str>,
    commands: String,
) -> WriteOp {
    let mut args = vec!["update-ref", "--stdin"];
    if let Some(message) = message {
        args.extend(["-m", message]);
    }
    let inv = GitInvocation::new(Classes::REFS, args).input(Input::Bytes(commands.into()));
    WriteOp::raw(inv).only_if(plan.still(repo))
}

/// Before moving the original branch back, verify the new branch still holds the commits.
async fn spin(core: AsyncCx, inv: Invocation, checkout_new: bool) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let head = Head::read(&repo).await?;
    let current = head
        .branch
        .clone()
        .ok_or_else(|| CmdError::user("Cannot spin off from a detached HEAD"))?;
    let verb = if checkout_new { "Spin off" } else { "Spin out" };
    let name = read_text(&core, &inv, &format!("{verb} branch: "), "", None).await?;
    let name = name.trim().to_owned();
    if name.is_empty() {
        return Err(CmdError::user("No name for the new branch"));
    }
    let back = match &head.commit {
        Some(tip) => unpushed_base(&repo, &current, tip).await?.map(|base| (tip, base)),
        None => None,
    };
    let check_out = checkout_new || modified(&repo).await?;
    let mut make = Plan::new(format!("{current} was not moved")).head(&head);
    if let Some((_, base)) = &back
        && !check_out
    {
        let vfs = Arc::clone(&core.services().vfs);
        let base = base.clone();
        make = make.also(move |repo| {
            let (vfs, base) = (Arc::clone(&vfs), base.clone());
            Box::pin(async move { clean_for_spin(&repo, &*vfs, &base).await })
        });
    }
    // Set tracking at creation so the original branch is still intact if setup fails.
    let start = format!("refs/heads/{current}");
    let mut args = args_of(&core, &inv, MENU)?;
    if check_out {
        let argv = checkout_argv(args, Target::Tracking(&name, &start));
        let argv = switching(&repo, argv).await?;
        run_git_if(&core, &repo, CHECKOUT | Classes::CONFIG, &argv, make.clone()).await?;
    } else {
        args.retain(|arg| arg != "--merge");
        args.push("--track".to_owned());
        let argv = create_argv(args, name.clone(), start);
        run_git_if(&core, &repo, Classes::REFS | Classes::CONFIG, &argv, make.clone()).await?;
    }
    if let Some((tip, base)) = &back {
        let new = format!("refs/heads/{name}");
        if check_out {
            let plan = Plan::new(format!("{current} was not moved"))
                .names(&new, Some(tip))
                .free(&current, tip);
            let message = format!("reset: moving to {base}");
            let commands = format!("verify {new} {tip}\nupdate refs/heads/{current} {base} {tip}\n");
            update_refs(&core, &repo, plan, Some(&message), commands).await?;
        } else {
            let plan = make.names(&new, Some(tip));
            run_git_if(&core, &repo, CHECKOUT, &["reset", "--keep", base], plan).await?;
        }
    }
    Ok(())
}

/// A keep reset can unstage work and overwrite ignored files. A spin-out agreed to neither.
async fn clean_for_spin(repo: &RepoHandle, vfs: &dyn Vfs, base: &str) -> CmdResult {
    if modified(repo).await? {
        return Err(CmdError::user("Tracked files changed meanwhile"));
    }
    match safety::in_the_way(repo, vfs, base, Loss::Hard).await?.first() {
        Some(path) => Err(CmdError::UserLiteral(
            format!("{} is in the way", path.label()).into(),
        )),
        None => Ok(()),
    }
}

async fn read_local(
    core: &AsyncCx,
    inv: &Invocation,
    names: &RefNames,
    prompt: &str,
) -> Result<String, CmdError> {
    choose_ref(
        core,
        inv,
        prompt,
        &names.local,
        names.current.as_deref(),
        RefInput::AnyLocalBranch,
    )
    .await
}

async fn branch_rename(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let names = ref_names(&repo).await?;
    let old = read_local(&core, &inv, &names, "Rename branch").await?;
    let new = read_text(&core, &inv, &format!("Rename branch '{old}' to: "), "", None).await?;
    let new = new.trim();
    if new.is_empty() || new == old {
        return Err(CmdError::user("Branch name unchanged"));
    }
    let classes = Classes::REFS | Classes::CONFIG;
    if let Some(tip) = commit_of(&repo, &format!("refs/heads/{new}")).await? {
        let old_ref = format!("refs/heads/{old}");
        let plan = Plan::new("nothing was renamed")
            .free(new, &tip)
            .names(&old_ref, Some(&tip_of(&repo, &old_ref).await?));
        if !confirm(&core, &inv, &format!("Branch {new} exists; replace it? ")).await? {
            return Err(CmdError::user("Abort"));
        }
        let argv = ["branch", "--move", "--force", "--", &old, new];
        return run_git_if(&core, &repo, classes, &argv, plan).await.map(drop);
    }
    run_git(&core, &repo, classes, &["branch", "--move", "--", &old, new])
        .await
        .map(drop)
}

async fn branch_reset(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let (names, head) = refs_and_head(&repo).await?;
    let branch = read_local(&core, &inv, &names, "Reset branch").await?;
    let tip = tip_of(&repo, &format!("refs/heads/{branch}")).await?;
    let upstream = read_git(
        &repo,
        &["rev-parse", "--abbrev-ref", &format!("{branch}@{{upstream}}")],
    )
    .await
    .ok()
    .map(|u| u.trim().to_owned());
    let to = choose_ref(
        &core,
        &inv,
        &format!("Reset {branch} to"),
        &names.all(),
        upstream.as_deref(),
        RefInput::Revision,
    )
    .await?;
    let (current, commit, plan) = if head.branch.as_deref() == Some(branch.as_str()) {
        let (commit, plan) = safety::confirm_reset(&core, &inv, &repo, Loss::Hard, &head, &to).await?;
        (true, commit, plan)
    } else {
        let commit = chosen_commit(&repo, &to).await?;
        // A direct ref update could move a branch checked out in another worktree.
        let plan = Plan::new("nothing was reset")
            .free(&branch, &tip)
            .names(&to, Some(&commit));
        (false, commit, plan)
    };
    crate::option_readers::remember_targets(&core, &repo, std::slice::from_ref(&to), &inv.cancel).await?;
    if current {
        return run_git_if(&core, &repo, CHECKOUT, &["reset", "--hard", &commit], plan)
            .await
            .map(drop);
    }
    let message = format!("reset: moving to {to}");
    let target = format!("refs/heads/{branch}");
    let argv = ["update-ref", "-m", &message, &target, &commit, &tip];
    run_git_if(&core, &repo, Classes::REFS, &argv, plan)
        .await
        .map(drop)
}

fn main_branch(names: &RefNames, current: &str) -> Option<&'static str> {
    ["main", "master"]
        .into_iter()
        .find(|m| *m != current && names.local.iter().any(|l| l == m))
}

async fn branch_delete(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let names = ref_names(&repo).await?;
    let candidates: Vec<String> = names
        .local
        .iter()
        .map(|name| format!("refs/heads/{name}"))
        .chain(names.remote.iter().map(|name| format!("refs/remotes/{name}")))
        .collect();
    let default = crate::point::AtPoint::read(&core, &inv)?
        .full_ref()
        .filter(|full| candidates.contains(full));
    let full = menus::choose_with_history(
        &core,
        Asker::of(&inv),
        "Delete branch",
        &candidates,
        default.as_deref(),
        true,
        Some(menus::REVISION_HISTORY),
    )
    .await?;
    // Refuse deletion if the branch tip changes while we ask.
    let tip = tip_of(&repo, &full).await?;
    if let Some(tracking) = full.strip_prefix("refs/remotes/") {
        let config = menus::read_config(&repo).await?;
        let (remote, name) = split_remote_branch(tracking, config.remotes())
            .ok_or_else(|| CmdError::user(format!("No configured remote for {full}")))?;
        if !confirm(&core, &inv, &format!("Delete branch {name} on {remote}? ")).await? {
            return Err(CmdError::user("Abort"));
        }
        return remote::delete_remote_branch(&core, &inv, &repo, remote, name, &tip).await;
    }
    let branch = full
        .strip_prefix("refs/heads/")
        .ok_or_else(|| CmdError::user("Choose a local or remote branch"))?;
    // A checkout during selection changes both the question and the base for the merge check.
    let head = Head::read(&repo).await?;
    let current = head.branch.as_deref() == Some(branch);
    let mut plan = Plan::new("nothing was deleted").head(&head);
    let mut destination = head;
    if current {
        let main = main_branch(&names, branch);
        let label = match main {
            Some(main) => format!(
                "Branch {branch} is checked out.  [d]etach HEAD & delete, [c]heckout {main} & delete, [a]bort "
            ),
            None => format!("Branch {branch} is checked out.  [d]etach HEAD & delete, [a]bort "),
        };
        destination.branch = match (
            ask(&core, Asker::of(&inv), &ArgSpec::Char, Some(&label)).await?,
            main,
        ) {
            (ArgValue::Char('d'), _) => None,
            (ArgValue::Char('c'), Some(main)) => Some(main.to_owned()),
            _ => return Err(CmdError::user("Abort")),
        };
        if let Some(to) = &destination.branch {
            let target = format!("refs/heads/{to}");
            destination.commit = Some(tip_of(&repo, &target).await?);
            plan = plan.names(&target, destination.commit.as_deref());
        }
    }
    // The warning concerns the destination. Git also requires a merge into a live upstream.
    let base = destination.commit.as_deref().unwrap_or("HEAD");
    let mut merged = base == tip
        || menus::git_test(&repo, &["merge-base", "--is-ancestor", &tip, base], &inv.cancel).await?;
    if current
        && merged
        && let Some(upstream) =
            safety::commit_with_cancel(&repo, &format!("{branch}@{{upstream}}"), &inv.cancel).await?
        && upstream != base
        && upstream != tip
    {
        let args = ["merge-base", "--is-ancestor", &tip, &upstream];
        merged = menus::git_test(&repo, &args, &inv.cancel).await?;
    }
    if !merged && !confirm(&core, &inv, &format!("Delete unmerged branch {branch}? ")).await? {
        return Err(CmdError::user("Abort"));
    }
    if current {
        let (target, after) = match destination.branch.as_deref() {
            Some(main) => (Target::Branch(main), format!("{main} was checked out")),
            None => (Target::Detached("HEAD"), "HEAD was detached".to_owned()),
        };
        let argv = checkout_argv(args_of(&core, &inv, MENU)?, target);
        let argv = switching(&repo, argv).await?;
        run_git_if(&core, &repo, CHECKOUT, &argv, plan).await?;
        plan = Plan::new(format!("{after} and {branch} was not deleted")).head(&destination);
    }
    let plan = plan.free(branch, &tip);
    if merged {
        // Let Git recheck the merge when it deletes the branch.
        let argv = ["branch", "--delete", "--", branch];
        return run_git_if(&core, &repo, Classes::REFS | Classes::CONFIG, &argv, plan)
            .await
            .map(drop);
    }
    force_delete(&core, &repo, branch, plan).await
}

/// `git branch` protects branches needed by a rebase or bisect in another worktree.
/// It takes no expected tip, so `plan` must include `Plan::free`.
pub(crate) async fn force_delete(core: &AsyncCx, repo: &RepoHandle, branch: &str, plan: Plan) -> CmdResult {
    let classes = Classes::REFS | Classes::CONFIG;
    let argv = ["branch", "--delete", "--force", "--", branch];
    run_git_if(core, repo, classes, &argv, plan).await.map(drop)
}

pub(crate) async fn set_upstream(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    branch: &str,
) -> CmdResult {
    let full = choose_upstream(core, inv, repo, branch).await?;
    let argv = upstream_args(branch, &full);
    run_git(core, repo, Classes::CONFIG, &argv).await.map(drop)
}

pub(crate) async fn choose_upstream(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    branch: &str,
) -> Result<String, CmdError> {
    let (names, asker) =
        menus::lookup_choices(core, inv, "Reading upstream branches", ref_names(repo)).await?;
    let mut candidates = names.checkout_refs(true);
    // Upstream selection offers remotes first, including qualified names when ambiguous.
    candidates.rotate_left(names.local.len());
    let own = format!("refs/heads/{branch}");
    candidates.retain(|name| name != branch && name != &own);
    let suffix = format!("/{branch}");
    let guess = candidates.iter().find(|c| c.ends_with(&suffix));
    let upstream = menus::choose_ref_as(
        core,
        inv,
        asker,
        &format!("Change upstream of {branch} to"),
        &candidates,
        guess.map(String::as_str),
        RefInput::Branch { allow_new: false },
    )
    .await?;
    let full = if names.remote.contains(&upstream) {
        format!("refs/remotes/{upstream}")
    } else if names.local.contains(&upstream) {
        format!("refs/heads/{upstream}")
    } else {
        upstream
    };
    Ok(full)
}

pub(crate) fn upstream_args(branch: &str, full: &str) -> [String; 4] {
    [
        "branch".to_owned(),
        format!("--set-upstream-to={full}"),
        "--".to_owned(),
        branch.to_owned(),
    ]
}

pub(crate) async fn unset_upstream(core: &AsyncCx, repo: &RepoHandle, branch: &str) -> CmdResult {
    run_git(
        core,
        repo,
        Classes::CONFIG,
        &["branch", "--unset-upstream", "--", branch],
    )
    .await
    .map(drop)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let commands: [(&str, &str, AsyncRun); 9] = [
        (
            "git.checkout",
            "Check out a branch or revision. The revision defaults to the ref or commit at point.",
            |core, inv, args| Box::pin(checkout_command(core, inv, args)),
        ),
        (
            "git.branch_checkout",
            "Check out a local branch, one tracking a remote branch, or a new one. The branch defaults to the \
             branch at point.",
            |core, inv, args| Box::pin(branch_checkout(core, inv, args)),
        ),
        (
            "git.branch_and_checkout",
            "Create a branch from a start point and check it out. The revision defaults to the ref or \
             commit at point.",
            |core, inv, args| Box::pin(branch_and_checkout(core, inv, args)),
        ),
        (
            "git.branch_create",
            "Create a branch from a start point. The revision defaults to the ref or commit at point.",
            |core, inv, args| Box::pin(branch_create(core, inv, args)),
        ),
        (
            "git.branch_spinoff",
            "Check out a new branch with the unpushed commits, resetting the current one.",
            |core, inv, _| Box::pin(spin(core, inv, true)),
        ),
        (
            "git.branch_spinout",
            "Create a branch with the unpushed commits, resetting the current one.",
            |core, inv, _| Box::pin(spin(core, inv, false)),
        ),
        (
            "git.branch_rename",
            "Rename a branch, asking before replacing an existing one. The branch defaults to the branch \
             at point.",
            |core, inv, args| Box::pin(branch_rename(core, inv, args)),
        ),
        (
            "git.branch_reset",
            "Reset a branch to a revision. For the current branch this runs a hard reset, changing the \
             index and working tree too. For another branch it moves only the branch ref.\n\nThe prompts \
             prefer the local branch and revision at point, falling back to the current branch and the \
             selected branch's upstream when available.",
            |core, inv, args| Box::pin(branch_reset(core, inv, args)),
        ),
        (
            "git.branch_delete",
            "Delete a branch, here or on its remote. The branch defaults to the branch at point.",
            |core, inv, args| Box::pin(branch_delete(core, inv, args)),
        ),
    ];
    for (name, doc, run) in commands {
        reg.command(CommandDef::anywhere(name, doc, Handler::Async(run)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> RefNames {
        RefNames::parse(
            "refs/heads/main\nrefs/heads/topic\nrefs/remotes/origin/HEAD\nrefs/remotes/origin/main\n\
             refs/remotes/my/fork/topic\nrefs/remotes/my/x\nrefs/tags/v1.0\n",
            Some("main".to_owned()),
        )
    }

    #[test]
    fn colliding_revisions_name_their_namespace() {
        let mut names = names();
        assert!(names.revisions(false).iter().all(|name| name != "main"));
        names.tags.push("main".into());
        names.tags.push("origin/main".into());
        assert_eq!(
            names.all(),
            [
                "refs/heads/main",
                "topic",
                "refs/remotes/origin/main",
                "my/fork/topic",
                "my/x",
                "v1.0",
                "refs/tags/main",
                "refs/tags/origin/main"
            ]
        );
        assert_eq!(names.revisions(false), names.all());
        assert_eq!(names.worktree_rev("refs/heads/main"), "main");
        assert_eq!(names.worktree_rev("refs/tags/main"), "refs/tags/main");
    }

    #[test]
    fn revisions_named_like_options_are_offered_in_full() {
        let out = "refs/heads/--output=notes\nrefs/heads/main\nrefs/remotes/origin/--output=x\nrefs/tags/--exec=x\n";
        let names = RefNames::parse(out, Some("--output=notes".to_owned()));
        assert_eq!(
            names.local,
            ["--output=notes", "main"],
            "as git names the branches"
        );
        assert_eq!(
            names.all(),
            [
                "refs/heads/--output=notes",
                "main",
                "origin/--output=x",
                "refs/tags/--exec=x"
            ]
        );
        assert!(menus::check_rev("--exec=x").is_err());
        for rev in ["-", "main", "refs/tags/--exec=x", "main..-x"] {
            assert!(menus::check_rev(rev).is_ok(), "{rev}");
        }
    }

    #[test]
    fn remote_picker_reuses_only_a_matching_upstream() {
        let reuse = |upstream| check_upstream("topic", "fork/topic", upstream);
        assert!(matches!(reuse(None), Ok(false)));
        assert!(reuse(Some("")).is_err());
        assert!(matches!(reuse(Some("refs/remotes/fork/topic")), Ok(true)));
        assert!(reuse(Some("refs/remotes/origin/topic")).is_err());
        assert!(reuse(Some("refs/heads/fork/topic")).is_err());
    }

    #[test]
    fn remote_branches_split_at_the_longest_remote() {
        let names = names();
        let remotes = ["origin".to_owned(), "my".to_owned(), "my/fork".to_owned()];
        assert_eq!(
            names.split_remote("origin/main", &remotes),
            Some(("origin", "main"))
        );
        assert_eq!(
            names.split_remote("my/fork/topic", &remotes),
            Some(("my/fork", "topic"))
        );
        assert_eq!(names.split_remote("my/x", &remotes), Some(("my", "x")));
        assert_eq!(names.split_remote("topic", &remotes), None, "a local branch");
        assert_eq!(
            split_remote_branch("origin/new", &remotes),
            Some(("origin", "new")),
            "a branch the remote does not have yet"
        );
        assert_eq!(split_remote_branch("nope/new", &remotes), None);
        assert_eq!(split_remote_branch("origin/", &remotes), None);
        assert_eq!(suggested_name(&names, "origin/main", &remotes), "main");
        assert_eq!(suggested_name(&names, "v1.0", &remotes), "");
    }
}
