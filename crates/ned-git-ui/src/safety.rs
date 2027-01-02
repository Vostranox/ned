// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! A `Plan` captures what the user agreed to. Recheck it on the write lane just before Git
//! starts and pass object ids where possible. A hook or another process can still race the check.
//! Only operations that take an expected value (such as `update-ref` or a push lease) close that gap.
//! Confirm before even an autostash. Plan checks still apply with `git.confirm_rewrite` off.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::{BoxFuture, try_join_all};
use ned_base::{BufferId, CancelToken, ViewId};
use ned_core::option::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, CmdResult, Invocation};
use ned_git::blobs::{BlobCache, matches_blob};
use ned_git::cli::Invocation as GitInvocation;
use ned_git::eol::EolRule;
use ned_git::gix_reads::IndexEntries;
use ned_git::ops::{DiffQuery, path_batches};
use ned_git::parse::diff::LineKind;
use ned_git::parse::quoted_path::RepoPath;
use ned_git::parse::sequencer::{Sequence, SequenceKind};
use ned_git::parse::status_v2::{self, Change, Code, StatusEntry};
use ned_git::repo::class::Classes;
use ned_git::{GitError, RepoHandle, WriteOp, WriteOutcome};
use ned_platform::fs::{FileKind, Stat, Vfs};

use crate::branch;
use crate::menus::{confirm, git_test, read_git, read_git_bytes};
use crate::option_readers::resolving_revisions;
use crate::process_buffer::{self, GitRun};
use crate::stash::nul_paths;
use crate::stash_cleanup::{changed_paths, checkout_matches, file_hashes, matching_on_disk, names, parents};
use crate::{rebase, sections};

ned_core::declare_options! {
    /// Ask before a rebase edits or rewords a commit older than `HEAD`, drops any commit, or applies
    /// an instant fixup or squash to an older commit. Amending `HEAD` and rebases that show their
    /// todo list skip this question.
    ///
    /// Also ask before `git.file_checkout` discards changes or a hard, keep or work tree reset drops
    /// commits or overwrites changes. Resetting the current branch with `git.branch_reset` is a hard
    /// reset. The prompt counts untracked files in the way, including ignored files.
    ///
    /// Even with this off, those resets still ask before discarding uncommitted changes or overwriting
    /// untracked files. Ned still checks that the files and revisions match the operation you requested.
    pub CONFIRM_REWRITE: bool = "git.confirm_rewrite", default true, scopes GLOBAL, example false;
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}

fn on(core: &AsyncCx) -> Result<bool, CmdError> {
    Ok(core.read(|r| {
        opt(
            r.editor(),
            CONFIRM_REWRITE,
            BufferId::default(),
            ViewId::default(),
        )
    })?)
}

async fn ask(core: &AsyncCx, inv: &Invocation, question: Option<String>) -> CmdResult {
    match question {
        Some(question) if !confirm(core, inv, &question).await? => Err(CmdError::user("Abort")),
        _ => Ok(()),
    }
}

pub(crate) fn count(n: usize, what: &str) -> String {
    if n == 1 {
        format!("1 {what}")
    } else {
        format!("{n} {what}s")
    }
}

const SUBJECT_MAX: usize = 50;

async fn named(repo: &RepoHandle, rev: &str) -> Result<String, CmdError> {
    let line = read_git(
        repo,
        &["log", "-1", "--no-show-signature", "--format=%h %s", rev, "--"],
    )
    .await?;
    let (hash, subject) = line.trim_end().split_once(' ').unwrap_or((line.trim_end(), ""));
    let subject = match subject.char_indices().nth(SUBJECT_MAX) {
        Some((cut, _)) => format!("{}…", &subject[..cut]),
        None => subject.to_owned(),
    };
    Ok(format!("{hash} \"{subject}\""))
}

/// The commits `to` has that `from` lacks (`git rev-list --count FROM..TO`).
async fn commits_between(repo: &RepoHandle, from: &str, to: &str) -> Result<usize, CmdError> {
    let out = read_git(repo, &["rev-list", "--count", &format!("{from}..{to}")]).await?;
    commit_count(&out)
}

fn commit_count(out: &str) -> Result<usize, CmdError> {
    out.trim()
        .parse()
        .map_err(|_| CmdError::user(format!("git rev-list counted {:?}", out.trim())))
}

pub(crate) async fn run_git_if<S: AsRef<OsStr>>(
    core: &AsyncCx,
    repo: &RepoHandle,
    classes: Classes,
    args: &[S],
    plan: Plan,
) -> Result<WriteOutcome, CmdError> {
    let op = WriteOp::raw(GitInvocation::new(classes, args.iter().map(AsRef::as_ref)));
    process_buffer::run(core, repo, GitRun::Write(op.only_if(plan.still(repo)))).await
}

/// Show slow revision checks and keep them cancellable after the input gate opens.
pub(crate) fn checking<T>(
    core: &AsyncCx,
    inv: &Invocation,
    reads: impl Future<Output = Result<T, CmdError>>,
) -> impl Future<Output = Result<T, CmdError>> {
    // Keep the joined reads out of the command, activity and cancellation futures.
    let reads = Box::pin(reads);
    async move { resolving_revisions(core)?.wait(inv, reads).await? }
}

pub(crate) async fn object_with_cancel(
    repo: &RepoHandle,
    rev: &(impl AsRef<OsStr> + ?Sized),
    cancel: &CancelToken,
) -> Result<Option<String>, CmdError> {
    let args = ["rev-parse", "--verify", "--quiet", "--end-of-options"]
        .map(OsStr::new)
        .into_iter()
        .chain([rev.as_ref()]);
    let out = repo
        .run(GitInvocation::read(args), cancel.clone())
        .await
        .map_err(sections::git_error)?;
    if out.code() == Some(1) && out.stderr.is_empty() {
        return Ok(None);
    }
    let oid = out.complete_stdout("rev-parse").map_err(sections::git_error)?;
    Ok(Some(String::from_utf8_lossy(&oid).trim().to_owned()))
}

pub(crate) async fn commit_of(repo: &RepoHandle, rev: &str) -> Result<Option<String>, CmdError> {
    commit_with_cancel(repo, rev, &CancelToken::detached()).await
}

pub(crate) async fn commit_with_cancel(
    repo: &RepoHandle,
    rev: &str,
    cancel: &CancelToken,
) -> Result<Option<String>, CmdError> {
    // Whatever follows `:/` is the text to find.
    if rev.starts_with(":/") {
        return match object_with_cancel(repo, rev, cancel).await? {
            Some(oid) => object_with_cancel(repo, &format!("{oid}^{{commit}}"), cancel).await,
            None => Ok(None),
        };
    }
    object_with_cancel(repo, &format!("{rev}^{{commit}}"), cancel).await
}

pub(crate) async fn chosen_commit(repo: &RepoHandle, rev: &str) -> Result<String, CmdError> {
    commit_of(repo, rev)
        .await?
        .ok_or_else(|| CmdError::user(format!("{rev} names no commit")))
}

pub(crate) async fn tip_of(repo: &RepoHandle, full: &str) -> Result<String, CmdError> {
    commit_of(repo, full)
        .await?
        .ok_or_else(|| CmdError::user(format!("There is no branch {}", short_ref(full))))
}

fn short_ref(name: &str) -> &str {
    name.strip_prefix("refs/heads/").unwrap_or(name)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Head {
    /// The branch checked out; `None` when detached.
    pub branch: Option<String>,
    /// Its commit; `None` before the first one.
    pub commit: Option<String>,
}

impl Head {
    /// `HEAD` now. The snapshot can lag behind a checkout made elsewhere.
    pub async fn read(repo: &RepoHandle) -> Result<Head, CmdError> {
        let (branch, commit) = futures_util::try_join!(branch::head_branch(repo), commit_of(repo, "HEAD"))?;
        Ok(Head { branch, commit })
    }

    pub fn name(&self) -> &str {
        self.branch.as_deref().unwrap_or("detached head")
    }
}

type Check = Arc<dyn Fn(RepoHandle) -> BoxFuture<'static, CmdResult> + Send + Sync>;

#[derive(Clone, Copy)]
pub(crate) enum IndexUse {
    Apply,
    Commit,
    Reset,
}

pub(crate) enum Discard<'a> {
    Skip,
    SkipApply { paths: &'a BTreeSet<RepoPath> },
    AbortSequence { command: &'a str },
    AbortRebase { original: &'a str },
}

#[derive(Clone)]
pub(crate) struct Plan {
    refused: Arc<str>,
    /// Outer `None` skips the branch check. `Some(None)` requires a detached HEAD.
    on: Option<Option<String>>,
    /// Outer `None` skips the tip check. `Some(None)` requires an unborn branch.
    at: Option<Option<String>>,
    /// Revisions and the commit each names; `None`: there is no such ref.
    names: Vec<(String, Option<String>)>,
    /// Local branches that no worktree has checked out.
    free: Vec<String>,
    also: Vec<Check>,
}

impl Plan {
    pub fn new(refused: impl Into<Arc<str>>) -> Plan {
        Plan {
            refused: refused.into(),
            on: None,
            at: None,
            names: Vec::new(),
            free: Vec::new(),
            also: Vec::new(),
        }
    }

    /// `branch` is checked out (`None`: `HEAD` is detached), at whatever commit.
    pub fn on(mut self, branch: Option<&str>) -> Plan {
        self.on = Some(branch.map(str::to_owned));
        self
    }

    pub fn head(mut self, head: &Head) -> Plan {
        self.at = Some(head.commit.clone());
        self.on(head.branch.as_deref())
    }

    /// A fixup or rebase starts on an idle branch or detached HEAD, before any prompts.
    pub async fn rewrite(
        core: &AsyncCx,
        inv: &Invocation,
        repo: &RepoHandle,
        refused: &'static str,
    ) -> Result<Plan, CmdError> {
        let (head, pending) = checking(core, inv, async {
            futures_util::try_join!(Head::read(repo), rebase::sequence_kind(repo))
        })
        .await?;
        if let Some(kind) = pending {
            return Err(CmdError::user(match kind {
                SequenceKind::Rebase { .. } => "Rebase already in progress",
                SequenceKind::Merge => "A merge is in progress",
                SequenceKind::CherryPick | SequenceKind::Revert => "A cherry-pick or revert is in progress",
                SequenceKind::Am => "A patch series is in progress",
                SequenceKind::Bisect => "A bisect is in progress",
            }));
        }
        Ok(Plan::new(refused).head(&head).sequence(None))
    }

    /// A fixup may advance the same branch by one ordinary commit. A hook can switch branches,
    /// commit again or leave a new operation in progress.
    pub async fn after_commit(&self, repo: &RepoHandle, refused: &'static str) -> Result<Plan, CmdError> {
        let head = Head {
            branch: self.branch().map(str::to_owned),
            commit: Some(chosen_commit(repo, "HEAD").await?),
        };
        Ok(Plan::new(refused)
            .head(&head)
            .names("HEAD^", Some(self.tip()?))
            .names("HEAD^2", None)
            .sequence(None))
    }

    pub fn sequence(self, expected: Option<SequenceKind>) -> Plan {
        self.also(move |repo| {
            Box::pin(async move {
                if rebase::sequence_kind(&repo).await? != expected {
                    return Err(changed("The Git operation"));
                }
                Ok(())
            })
        })
    }

    pub fn branch(&self) -> Option<&str> {
        self.on.as_ref().and_then(Option::as_deref)
    }

    /// The tip used for every range and count of a rewrite.
    pub fn tip(&self) -> Result<&str, CmdError> {
        self.at
            .as_ref()
            .and_then(Option::as_deref)
            .ok_or_else(|| CmdError::user("HEAD names no commit"))
    }

    pub fn names(mut self, rev: &str, commit: Option<&str>) -> Plan {
        self.names.push((rev.to_owned(), commit.map(str::to_owned)));
        self
    }

    /// Moving a checked-out branch leaves its index and files behind, making the difference look staged.
    pub fn free(mut self, branch: &str, tip: &str) -> Plan {
        self.free.push(branch.to_owned());
        self.names(&format!("refs/heads/{branch}"), Some(tip))
    }

    /// The history we keep must include the tip of the ref we delete.
    pub fn contains(self, rev: &str, tip: &str, missing: String) -> Plan {
        let (rev, tip) = (rev.to_owned(), tip.to_owned());
        self.also(move |repo| {
            let (rev, tip, missing) = (rev.clone(), tip.clone(), missing.clone());
            Box::pin(async move {
                let args = ["merge-base", "--is-ancestor", &tip, &rev];
                if git_test(&repo, &args, &CancelToken::detached()).await? {
                    Ok(())
                } else {
                    Err(CmdError::UserLiteral(missing.into()))
                }
            })
        })
    }

    pub fn files(self, lost: Lost) -> Plan {
        let lost = Arc::new(lost);
        self.also(move |repo| {
            let lost = Arc::clone(&lost);
            Box::pin(async move { lost.same(&repo).await })
        })
    }

    /// Keep the exact entries a write reads or replaces, including absent paths and conflict stages.
    pub fn index(self, paths: &[RepoPath], entries: IndexEntries) -> Plan {
        let expected = Arc::new((paths.to_vec(), entries));
        self.also(move |repo| {
            let expected = Arc::clone(&expected);
            Box::pin(async move {
                let (paths, entries) = &*expected;
                let now = index_entries(&repo, paths).await?;
                match difference(entries, &now) {
                    Some(path) => Err(file_changed(path)),
                    None => Ok(()),
                }
            })
        })
    }

    /// Keep the stamps from before the prompt or the diff read.
    pub fn worktree(self, vfs: Arc<dyn Vfs>, files: Stamps) -> Plan {
        let expected = Arc::new(files);
        self.also(move |repo| {
            let (expected, vfs) = (Arc::clone(&expected), Arc::clone(&vfs));
            Box::pin(async move {
                let now = stamps(&*vfs, &repo, expected.keys().cloned().collect()).await?;
                match difference(&expected, &now) {
                    Some(path) => Err(file_changed(path)),
                    None => Ok(()),
                }
            })
        })
    }

    /// A sibling may have been deleted by the same discard. Only a directory's identity matters.
    pub fn restoring(
        self,
        vfs: Arc<dyn Vfs>,
        files: Stamps,
        hashes: BTreeMap<RepoPath, String>,
        entries: IndexEntries,
    ) -> Plan {
        let expected = Arc::new((files, hashes, entries));
        self.also(move |repo| {
            let (expected, vfs) = (Arc::clone(&expected), Arc::clone(&vfs));
            Box::pin(async move {
                let (files, hashes, entries) = &*expected;
                if !hashes.is_empty() {
                    let paths: Vec<_> = hashes.keys().cloned().collect();
                    let now = matching_on_disk(&repo, &*vfs, &paths, entries).await?;
                    if let Some(path) = difference(hashes, &now) {
                        return Err(file_changed(path));
                    }
                }
                let now = file_stats(&*vfs, &repo.paths().worktree, files.keys()).await?;
                for ((path, was), now) in files.iter().zip(&now) {
                    let same = match (was, now) {
                        (Some(dir), Some(current)) if dir.kind == FileKind::Dir => current.moves_as(dir),
                        _ => same_stamp(was.as_ref(), now.as_ref()),
                    };
                    if !same {
                        return Err(file_changed(path));
                    }
                }
                Ok(())
            })
        })
    }

    /// Capture both the index and worktree before prompting or waiting for Git.
    pub async fn paths(
        self,
        core: &AsyncCx,
        repo: &RepoHandle,
        paths: &[RepoPath],
    ) -> Result<Plan, CmdError> {
        let entries = index_entries(repo, paths).await?;
        self.index(paths, entries).working_files(core, repo, paths).await
    }

    pub async fn working_files(
        self,
        core: &AsyncCx,
        repo: &RepoHandle,
        paths: &[RepoPath],
    ) -> Result<Plan, CmdError> {
        let vfs = Arc::clone(&core.services().vfs);
        let files = stamps(&*vfs, repo, paths.to_vec()).await?;
        Ok(self.worktree(vfs, files))
    }

    /// Git restore will remove a file occupying a parent directory, or a whole
    /// directory occupying the file's name. Neither is part of the selected edit.
    pub async fn restore_files(
        self,
        core: &AsyncCx,
        repo: &RepoHandle,
        paths: &[RepoPath],
    ) -> Result<Plan, CmdError> {
        let vfs = Arc::clone(&core.services().vfs);
        let dirs: BTreeSet<_> = paths.iter().flat_map(parents).collect();
        let names = dirs.iter().chain(paths).cloned().collect();
        let files = stamps(&*vfs, repo, names).await?;
        for (path, stat) in &files {
            let Some(stat) = stat else { continue };
            if dirs.contains(path) {
                if stat.kind != FileKind::Dir || stat.is_link() {
                    return Err(CmdError::UserLiteral(
                        format!("{} blocks the restore", path.label()).into(),
                    ));
                }
            } else if !matches!(stat.kind, FileKind::File | FileKind::Symlink) {
                return Err(CmdError::UserLiteral(
                    format!("Cannot restore over {}", path.label()).into(),
                ));
            }
        }
        Ok(self.restoring(vfs, files, BTreeMap::new(), IndexEntries::new()))
    }

    /// The stash covers the entire index, but only the files touched by its reverse patch.
    pub async fn staged_changes(
        self,
        core: &AsyncCx,
        repo: &RepoHandle,
        paths: BTreeSet<RepoPath>,
        tree: &str,
    ) -> Result<Plan, CmdError> {
        let plan = self.files(Lost::paths(core, repo, paths).await?);
        Ok(plan.index_tree(tree))
    }

    /// Recheck a tree captured from a private copy of the index on the write lane.
    pub fn index_tree(self, tree: &str) -> Plan {
        let tree = tree.to_owned();
        self.also(move |repo| {
            let tree = tree.clone();
            Box::pin(async move {
                let args = [
                    "diff",
                    "--cached",
                    "--quiet",
                    "--no-ext-diff",
                    "--ita-invisible-in-index",
                    "--ignore-submodules=dirty",
                    &tree,
                    "--",
                ];
                if !git_test(&repo, &args, &CancelToken::detached()).await? {
                    return Err(changed("The index"));
                }
                Ok(())
            })
        })
    }

    /// A command on the whole index must also notice files added since the question.
    pub async fn all_changes(
        self,
        core: &AsyncCx,
        repo: &RepoHandle,
        untracked: Option<bool>,
    ) -> Result<(Plan, Arc<Changes>, Vec<RepoPath>), CmdError> {
        self.guard_changes(core, repo, untracked, |_| None).await
    }

    /// The operation reads or replaces the index without staging working files.
    pub async fn index_changes(
        self,
        core: &AsyncCx,
        repo: &RepoHandle,
        usage: IndexUse,
    ) -> Result<(Plan, Arc<Changes>), CmdError> {
        let (plan, changes, _) = self
            .guard_changes(core, repo, Some(false), |_| Some(usage))
            .await?;
        Ok((plan, changes))
    }

    /// With no staged files Create can offer to commit the worktree instead.
    pub async fn commit_changes(
        self,
        core: &AsyncCx,
        repo: &RepoHandle,
        args: &[String],
        create: bool,
    ) -> Result<(Plan, Arc<Changes>), CmdError> {
        let all = args.iter().any(|a| a == "--all");
        let offer_all = create && !args.iter().any(|a| a == "--allow-empty");
        let (plan, changes, _) = self
            .guard_changes(core, repo, Some(false), |changes| {
                let staged_only = !all && (!offer_all || changes.1.iter().any(|(e, _)| staged(e)));
                staged_only.then_some(IndexUse::Commit)
            })
            .await?;
        Ok((plan, changes))
    }

    async fn guard_changes(
        self,
        core: &AsyncCx,
        repo: &RepoHandle,
        untracked: Option<bool>,
        index_only: impl FnOnce(&Changes) -> Option<IndexUse>,
    ) -> Result<(Plan, Arc<Changes>, Vec<RepoPath>), CmdError> {
        let args: &'static [&str] = match untracked {
            Some(true) => &["--branch", "--no-ahead-behind", "--untracked-files=all"],
            Some(false) => TRACKED_STATUS,
            None => &["--branch", "--no-ahead-behind"],
        };
        let expected = Arc::new(status(repo, None, args).await?);
        let usage = index_only(&expected);
        let changes = Arc::clone(&expected);
        let check = move |repo: RepoHandle| -> BoxFuture<'static, CmdResult> {
            let expected = Arc::clone(&expected);
            Box::pin(async move {
                let now = status(&repo, None, args).await?;
                if now == *expected {
                    return Ok(());
                }
                if usage.is_none() || now.0 != expected.0 || index_delta(&now) != index_delta(&expected) {
                    return Err(changed("Git status"));
                }
                // A newly partial edit has no backup for a reset or formatter yet.
                if !partial(&expected)
                    && partial(&now)
                    && match usage {
                        Some(IndexUse::Reset) => true,
                        Some(IndexUse::Commit) => may_format(&repo).await?,
                        _ => false,
                    }
                {
                    return Err(changed("Git status"));
                }
                Ok(())
            })
        };
        if usage.is_some() {
            return Ok((self.also(check), changes, Vec::new()));
        }
        let affected = changes
            .1
            .iter()
            .filter(|(e, _)| untracked.is_some() || e.change != Change::Untracked);
        let paths: Vec<_> = affected.map(|(entry, _)| entry.path.clone()).collect();
        if untracked == Some(false) {
            let files = Lost::paths(core, repo, paths.iter().cloned().collect()).await?;
            return Ok((self.files(files).also(check), changes, paths));
        }
        if untracked == Some(true) {
            return Ok((self.also(check).paths(core, repo, &paths).await?, changes, paths));
        }
        // Unstaging can force removal. Compare status and index after the slow file checks.
        let entries = index_entries(repo, &paths).await?;
        let vfs = Arc::clone(&core.services().vfs);
        let files = stamps(&*vfs, repo, paths.clone()).await?;
        let plan = self.worktree(vfs, files).also(check).index(&paths, entries);
        Ok((plan, changes, paths))
    }

    pub fn also(
        mut self,
        check: impl Fn(RepoHandle) -> BoxFuture<'static, CmdResult> + Send + Sync + 'static,
    ) -> Plan {
        self.also.push(Arc::new(check));
        self
    }

    /// A replay can introduce ignored paths that are absent from its final tree.
    pub fn replay(self, core: &AsyncCx, to: Option<&str>, commits: &[String], revert: bool) -> Plan {
        let vfs = Arc::clone(&core.services().vfs);
        let to = to.map(str::to_owned);
        let commits = commits.to_vec();
        self.also(move |repo| {
            let (vfs, to, commits) = (Arc::clone(&vfs), to.clone(), commits.clone());
            Box::pin(async move {
                let mut hits = match to {
                    Some(to) => in_the_way(&repo, &*vfs, &to, Loss::Hard).await?,
                    None => Vec::new(),
                };
                if hits.is_empty() && !commits.is_empty() {
                    let filter = if revert {
                        "--diff-filter=D"
                    } else {
                        "--diff-filter=A"
                    };
                    for batch in path_batches(&commits) {
                        let mut args = vec!["log", "--no-walk", "-m", "--root", "--name-only", "-z"];
                        args.extend(["--format=", "--no-renames", filter]);
                        args.extend(batch.iter().map(String::as_str));
                        args.push("--");
                        hits = collisions(&repo, &*vfs, names(&repo, &args).await?, true).await?;
                        if !hits.is_empty() {
                            break;
                        }
                    }
                }
                if let Some(p) = hits.first() {
                    return Err(CmdError::user(format!("{} would be overwritten", p.in_quotes())));
                }
                Ok(())
            })
        })
    }

    /// Recheck the remaining destinations on each attempt, then verify Git will still run that list.
    pub fn resume(mut self, core: &AsyncCx, sequence: Sequence) -> Result<Plan, CmdError> {
        let mut labels = BTreeSet::new();
        let (mut picks, mut reverts) = (Vec::new(), Vec::new());
        for line in sequence.remaining() {
            let action = line.command();
            if let Some(oid) = &line.oid {
                crate::menus::check_rev(oid)?;
                if action == "revert" {
                    reverts.push(oid.clone());
                } else {
                    picks.push(oid.clone());
                }
            }
            if action == "label" {
                labels.insert(line.rest.as_str());
            }
            if matches!(action, "reset" | "merge") && !line.rest.starts_with("[new root]") {
                for target in line
                    .rest
                    .split_ascii_whitespace()
                    .take_while(|s| !s.starts_with('#'))
                {
                    // A future label points to a tree already checked by the preceding steps.
                    if labels.contains(target) {
                        continue;
                    }
                    crate::menus::check_rev(target)?;
                    let label = sequence
                        .done
                        .iter()
                        .any(|l| l.command() == "label" && l.rest == target);
                    let to = if label {
                        format!("refs/rewritten/{target}")
                    } else {
                        target.to_owned()
                    };
                    self = self.replay(core, Some(&to), &[], false);
                }
            }
        }
        for (commits, revert) in [(picks, false), (reverts, true)] {
            if !commits.is_empty() {
                self = self.replay(core, None, &commits, revert);
            }
        }
        Ok(self.at_step(sequence))
    }

    fn at_step(self, sequence: Sequence) -> Plan {
        let expected = Arc::new(sequence);
        self.also(move |repo| {
            let expected = Arc::clone(&expected);
            Box::pin(async move {
                if repo.sequence().await.map_err(sections::git_error)?.as_ref() != Some(&*expected) {
                    return Err(changed("The Git operation"));
                }
                Ok(())
            })
        })
    }

    /// A cancelled message can leave the first pick staged. Abort only while
    /// every staged path still matches that patch on disk and in the index.
    pub async fn cancelled_pick(
        self,
        core: &AsyncCx,
        repo: &RepoHandle,
        first: &str,
    ) -> Result<Option<Plan>, CmdError> {
        let Some(sequence) = repo.sequence().await.map_err(sections::git_error)? else {
            return Ok(None);
        };
        if sequence.kind != SequenceKind::CherryPick || sequence.heads != [first] {
            return Ok(None);
        }
        let of = Losing::Step {
            rebase: false,
            restore: BTreeSet::new(),
        };
        let lost = Lost::read(repo, Arc::clone(&core.services().vfs), of).await?;
        let applied = automatic_paths(repo, &sequence, &lost.files).await?;
        if lost
            .files
            .iter()
            .any(|(path, file)| file.record.starts_with(b"u ") || !applied.contains(path))
        {
            return Ok(None);
        }
        Ok(Some(self.at_step(sequence).files(lost)))
    }

    /// Skip resets the current step. Abort also abandons the rest of the operation.
    pub async fn discard_step(
        self,
        core: &AsyncCx,
        inv: &Invocation,
        repo: &RepoHandle,
        sequence: Sequence,
        action: Discard<'_>,
    ) -> Result<Plan, CmdError> {
        let mut restore = BTreeSet::new();
        let (abort, target) = match action {
            Discard::Skip => (None, self.at.as_ref().and_then(Option::as_deref)),
            Discard::SkipApply { paths } => {
                restore.clone_from(paths);
                (None, None)
            }
            Discard::AbortSequence { command } => (Some(format!("Abort this {command}? ")), None),
            Discard::AbortRebase { original } => (Some("Abort this rebase? ".to_owned()), Some(original)),
        };
        let (lost, question) = checking(core, inv, async {
            let rebase = matches!(sequence.kind, SequenceKind::Rebase { .. });
            let of = match target {
                Some(tip) if rebase => Losing::Reset(Loss::Hard, tip.to_owned()),
                _ => Losing::Step { rebase, restore },
            };
            let lost = Lost::read(repo, Arc::clone(&core.services().vfs), of).await?;
            let question = lost
                .step_question(repo, &sequence, abort.as_deref(), &inv.cancel)
                .await?;
            Ok((lost, question))
        })
        .await?;
        let plan = match &lost.head {
            Some(head) => self.head(head),
            None => self,
        };
        let plan = plan.files(lost);
        let plan = if abort.is_some() {
            plan.at_step(sequence)
        } else {
            plan.resume(core, sequence)?
        };
        ask(core, inv, question).await?;
        Ok(plan)
    }

    /// Pin HEAD and the other side of an interrupted operation.
    pub async fn stopped(self, repo: &RepoHandle, with: &str) -> Result<Plan, CmdError> {
        let (head, other) = futures_util::try_join!(Head::read(repo), commit_of(repo, with))?;
        Ok(self.head(&head).names(with, other.as_deref()))
    }

    /// Aborting can discard uncommitted work, so guard it like a hard reset.
    pub async fn to_abort(core: &AsyncCx, repo: &RepoHandle, with: &str) -> Result<Plan, CmdError> {
        let plan = Plan::new("nothing was aborted").stopped(repo, with).await?;
        let Some(Some(commit)) = &plan.at else {
            // The first patch can stop before the first commit. Aborting still clears the index.
            let (plan, _, _) = plan.all_changes(core, repo, Some(false)).await?;
            return Ok(plan);
        };
        let vfs = Arc::clone(&core.services().vfs);
        let lost = Lost::by_reset(repo, vfs, Loss::Hard, commit).await?;
        Ok(plan.files(lost))
    }

    /// Refuse the write if any part of the plan changed or can no longer be read.
    pub async fn check(&self, repo: &RepoHandle) -> CmdResult {
        // The files take longest, so what a checkout or a commit elsewhere changes is read after them.
        let files = self.same_files(repo).await;
        let (head, refs, free) =
            futures_util::join!(self.same_head(repo), self.same_refs(repo), self.still_free(repo));
        head.and(refs).and(free).and(files).map_err(|what| {
            let refused = &self.refused;
            CmdError::UserLiteral(format!("{what}: {refused}").into())
        })
    }

    /// [`Self::check`] as the lanes call it ([`WriteOp::only_if`]).
    pub fn still(
        self,
        repo: &RepoHandle,
    ) -> impl Fn() -> BoxFuture<'static, Result<(), GitError>> + Send + Sync + 'static + use<> {
        let agreed = Arc::new((self, repo.clone()));
        move || {
            let agreed = Arc::clone(&agreed);
            Box::pin(async move {
                let (plan, repo) = &*agreed;
                plan.check(repo)
                    .await
                    .map_err(|err| GitError::Changed(err.to_string().into()))
            })
        }
    }

    async fn same_head(&self, repo: &RepoHandle) -> CmdResult {
        let Some(on) = &self.on else {
            return Ok(());
        };
        let now = Head::read(repo).await?;
        match on {
            Some(branch) if now.branch != *on => Err(CmdError::UserLiteral(
                format!("{branch} is no longer checked out").into(),
            )),
            _ if now.branch != *on || self.at.as_ref().is_some_and(|at| *at != now.commit) => {
                Err(changed(on.as_deref().unwrap_or("HEAD")))
            }
            _ => Ok(()),
        }
    }

    async fn same_refs(&self, repo: &RepoHandle) -> CmdResult {
        let now = try_join_all(self.names.iter().map(|(rev, _)| commit_of(repo, rev))).await?;
        match self.names.iter().zip(now).find(|((_, was), now)| was != now) {
            Some(((rev, _), _)) => Err(changed(short_ref(rev))),
            None => Ok(()),
        }
    }

    async fn still_free(&self, repo: &RepoHandle) -> CmdResult {
        for branch in &self.free {
            let name = format!("refs/heads/{branch}");
            let at = read_git(repo, &["for-each-ref", "--format=%(worktreepath)", &name]).await?;
            if let Some(path) = at.lines().next().filter(|path| !path.is_empty()) {
                return Err(CmdError::UserLiteral(
                    format!("{branch} is checked out in {path}").into(),
                ));
            }
        }
        Ok(())
    }

    async fn same_files(&self, repo: &RepoHandle) -> CmdResult {
        for check in &self.also {
            check(repo.clone()).await?;
        }
        Ok(())
    }
}

fn changed(what: &str) -> CmdError {
    CmdError::UserLiteral(format!("{what} changed meanwhile").into())
}

pub(crate) async fn index_entries(repo: &RepoHandle, paths: &[RepoPath]) -> Result<IndexEntries, CmdError> {
    repo.index_entries(paths, CancelToken::detached())
        .await
        .map_err(sections::git_error)
}

pub(crate) fn file_changed(path: &RepoPath) -> CmdError {
    CmdError::UserLiteral(format!("{} changed since it was shown", path.label()).into())
}

/// A missing file has a stamp too. A failed lookup never supplies one.
pub(crate) type Stamps = BTreeMap<RepoPath, Option<Stat>>;

pub(crate) fn same_stamp(was: Option<&Stat>, now: Option<&Stat>) -> bool {
    was == now && was.and_then(|s| s.entry_time) == now.and_then(|s| s.entry_time)
}

pub(crate) async fn stamps(
    vfs: &dyn Vfs,
    repo: &RepoHandle,
    paths: Vec<RepoPath>,
) -> Result<Stamps, CmdError> {
    let stats = file_stats(vfs, &repo.paths().worktree, paths.iter()).await?;
    Ok(paths.into_iter().zip(stats).collect())
}

/// A short reply cannot establish what happened to the remaining paths.
pub(crate) async fn checked_stats(
    vfs: &dyn Vfs,
    paths: Vec<PathBuf>,
) -> Result<Vec<io::Result<Stat>>, CmdError> {
    let count = paths.len();
    if count == 0 {
        return Ok(Vec::new());
    }
    let stats = vfs
        .lstat_many_checked(paths)
        .await
        .map_err(|err| CmdError::UserLiteral(format!("Cannot look at the files: {err}").into()))?;
    if stats.len() != count {
        return Err(CmdError::user("Could not check every file"));
    }
    Ok(stats)
}

/// Raw status record, including tracked modes and object ids. Git may report only the parent directory.
type Record = Vec<u8>;
pub(crate) type Changes = (Head, Vec<(StatusEntry, Record)>);
const TRACKED_STATUS: &[&str] = &[
    "--branch",
    "--no-ahead-behind",
    "--untracked-files=no",
    "--ignore-submodules=dirty",
];

pub(crate) fn staged(entry: &StatusEntry) -> bool {
    matches!(entry.change, Change::Tracked { index, .. } if index != Code::Unmodified)
}

pub(crate) fn staged_paths(changes: &Changes) -> Vec<RepoPath> {
    changes
        .1
        .iter()
        .filter(|(e, _)| staged(e))
        .map(|(e, _)| e.path.clone())
        .collect()
}

/// With HEAD fixed, all staged modes and object IDs, including removals and conflict stages,
/// determine the index. A save to an unstaged file does not change it.
fn index_delta(changes: &Changes) -> IndexEntries {
    changes
        .1
        .iter()
        .filter_map(|(entry, _)| {
            let entries = match &entry.change {
                Change::Unmerged { stages, .. } => stages.clone(),
                _ if staged(entry) => crate::apply::tracked_entries(entry)?,
                _ => return None,
            };
            Some((entry.path.clone(), entries))
        })
        .collect()
}

pub(crate) fn unstaged(entry: &StatusEntry) -> bool {
    match entry.change {
        Change::Tracked { worktree, .. } => worktree != Code::Unmodified,
        _ => true,
    }
}

fn only_modified_on_disk(entry: &StatusEntry) -> bool {
    matches!(
        entry.change,
        Change::Tracked {
            index: Code::Unmodified,
            worktree: Code::Modified,
            ..
        }
    )
}

fn partial(changes: &Changes) -> bool {
    changes.1.iter().any(|(e, _)| staged(e) && unstaged(e))
}

async fn may_format(repo: &RepoHandle) -> Result<bool, CmdError> {
    if !repo.cached_git_version().is_some_and(|v| v.has_config_hooks()) {
        return Ok(true);
    }
    let programs = repo.programs().await.map_err(sections::git_error)?;
    Ok(programs.repository_hooks_path()
        || git_test(repo, &["hook", "list", "pre-commit"], &CancelToken::detached()).await?)
}

/// Keep both versions of a partial edit without touching the user's stash stack.
/// The second parent holds the index, even if the working copy matches HEAD.
pub(crate) async fn protect_partial(
    core: &AsyncCx,
    repo: &RepoHandle,
    mut plan: Plan,
    changes: &Changes,
    replace: bool,
) -> Result<Plan, CmdError> {
    if !partial(changes) || !replace && !may_format(repo).await? {
        return Ok(plan);
    }
    if !replace {
        // A formatter can overwrite a later save while the commit waits for
        // the live index. Commit All already guards the working files.
        let paths = staged_paths(changes).into_iter().collect();
        plan = plan.files(Lost::paths(core, repo, paths).await?);
    }
    // Stash refreshes its index. Older Git reports a held lock here only as
    // "could not write index". Let the guarded write take the real lock.
    let saved = crate::wip::on_index_copy(core, repo, async |copy| {
        let index = crate::suffixes::git_path(&repo.paths().worktree, copy)?;
        let git = GitInvocation::new(Classes::INDEX, ["stash", "create"]).env("GIT_INDEX_FILE", Some(index));
        let op = WriteOp::raw(git).only_if(plan.clone().still(repo));
        process_buffer::run(core, repo, GitRun::Write(op)).await
    })
    .await?;
    let oid = String::from_utf8_lossy(&saved.output.stdout);
    let oid = oid.trim();
    if !crate::revision::is_full_oid(oid) {
        return Err(CmdError::user("Could not save the staged changes"));
    }
    // The copy precedes the write-lane check. Verify what Git actually saved
    // against the live index before relying on the backup.
    let staged = format!("{oid}^2");
    let check = ["diff", "--cached", "--quiet", "--no-renames", &staged, "--"];
    if !git_test(repo, &check, &CancelToken::detached()).await? {
        return Err(changed("The index"));
    }
    let branch = changes.0.branch.as_deref().unwrap_or("HEAD");
    let backup = format!("refs/wip/partial/{branch}");
    let args = ["update-ref", "--create-reflog", &backup, oid];
    crate::menus::run_git(core, repo, Classes::REFS, &args).await?;
    Ok(plan)
}

pub(crate) fn unmerged_in_status(changes: &Changes) -> Vec<RepoPath> {
    changes
        .1
        .iter()
        .filter(|(entry, _)| matches!(entry.change, Change::Unmerged { .. }))
        .map(|(entry, _)| entry.path.clone())
        .collect()
}

pub(crate) fn unmerged_in_index(entries: &IndexEntries) -> Vec<RepoPath> {
    entries
        .iter()
        .filter(|(_, entries)| entries.iter().any(|entry| entry.stage != 0))
        .map(|(path, _)| path.clone())
        .collect()
}

/// --check skips binary diff drivers. Inspect added lines in Git's converted text,
/// respecting each path's marker size. A run of '=' alone can be a heading underline.
pub(crate) async fn stage_question(
    repo: &RepoHandle,
    unmerged: &[RepoPath],
    all: bool,
) -> Result<Option<String>, CmdError> {
    let paths: Vec<_> = unmerged.iter().map(RepoPath::to_os_string).collect();
    let mut unfinished = Vec::new();
    for batch in path_batches(&paths) {
        let args = ["check-attr", "-z", "conflict-marker-size", "--"].map(OsString::from);
        let args: Vec<_> = args.into_iter().chain(batch.iter().cloned()).collect();
        let attrs = read_git_bytes(repo, &args).await?;
        let sizes: BTreeMap<_, _> = nul_paths(&attrs)
            .as_chunks::<3>()
            .0
            .iter()
            .map(|&[path, _, value]| (path, ned_core::compare::base::marker_size(value)))
            .collect();
        let args = ["diff", "--ours", "--text", "--no-textconv", "--unified=0", "--"]
            .map(OsString::from)
            .into_iter()
            .chain(batch.iter().cloned());
        let diff = repo
            .read(DiffQuery::new(args), CancelToken::detached())
            .await
            .map_err(sections::git_error)?;
        if diff.truncated {
            return Err(CmdError::user("The conflict diff is incomplete"));
        }
        for file in &diff.files {
            let size = sizes.get(file.path.as_bytes()).copied().unwrap_or(7);
            let mut lines = file.hunks.iter().flat_map(|h| file.hunk_lines(h));
            if lines.any(|line| {
                let code = line.code;
                line.kind == LineKind::Added
                    && matches!(code.first(), Some(b'<' | b'>' | b'|'))
                    && code.iter().take_while(|&&b| b == code[0]).count() == size
                    && code.get(size).is_none_or(u8::is_ascii_whitespace)
            }) {
                unfinished.push(file.path.clone());
            }
        }
    }
    let (subject, object) = match unfinished.as_slice() {
        [] => return Ok(None),
        [path] => (format!("{} still has", path.label()), "it"),
        many => (format!("{} files still have", many.len()), "them"),
    };
    let object = if all { "all changes" } else { object };
    Ok(Some(format!(
        "{subject} conflict markers; stage {object} anyway? "
    )))
}

/// The time and length can stay the same across a save, particularly on remote filesystems.
#[derive(Clone, Default, PartialEq, Eq)]
struct File {
    record: Record,
    stat: Option<Stat>,
    /// The raw blob id of a regular file, or the target bytes of a link.
    content: Vec<u8>,
}

impl File {
    fn executable_changed(&self, expected: bool) -> bool {
        self.stat.as_ref().is_some_and(|s| {
            s.windows.is_none() && s.kind == FileKind::File && (s.mode & 0o100 != 0) != expected
        })
    }
}

type Files = BTreeMap<RepoPath, File>;
type Submodules = BTreeMap<RepoPath, (Head, Files)>;

const UNTRACKED: &[u8] = b"?";

#[derive(Clone)]
enum Losing {
    Reset(Loss, String),
    Paths(BTreeSet<RepoPath>),
    Step {
        rebase: bool,
        restore: BTreeSet<RepoPath>,
    },
    /// Both the index and work tree versions of a single file.
    Checkout(RepoPath),
    /// Worktree root as ned and Git know it, respectively.
    Worktree(PathBuf, OsString),
    Patch(RepoPath),
}

pub(crate) struct Lost {
    vfs: Arc<dyn Vfs>,
    of: Losing,
    /// The checkout being removed or the current step being reset.
    head: Option<Head>,
    pub detached_commits: usize,
    files: Files,
    submodules: Submodules,
}

impl Lost {
    /// A visited file must never expand to a recursive add.
    pub async fn visited(core: &AsyncCx, repo: &RepoHandle, path: &RepoPath) -> Result<Lost, CmdError> {
        let lost = Self::paths(core, repo, [path.clone()].into()).await?;
        if lost.files[path]
            .stat
            .as_ref()
            .is_some_and(|s| s.kind == FileKind::Dir)
        {
            return Err(file_changed(path));
        }
        Ok(lost)
    }

    pub async fn paths(
        core: &AsyncCx,
        repo: &RepoHandle,
        paths: BTreeSet<RepoPath>,
    ) -> Result<Lost, CmdError> {
        Self::read(repo, Arc::clone(&core.services().vfs), Losing::Paths(paths)).await
    }

    pub async fn by_reset(
        repo: &RepoHandle,
        vfs: Arc<dyn Vfs>,
        loss: Loss,
        to: &str,
    ) -> Result<Lost, CmdError> {
        Self::read(repo, vfs, Losing::Reset(loss, to.to_owned())).await
    }

    pub async fn with_worktree(
        repo: &RepoHandle,
        vfs: Arc<dyn Vfs>,
        root: &Path,
        path: &OsStr,
    ) -> Result<Lost, CmdError> {
        Self::read(repo, vfs, Losing::Worktree(root.to_owned(), path.to_owned())).await
    }

    pub async fn patch(repo: &RepoHandle, vfs: Arc<dyn Vfs>, name: &str) -> Result<Lost, CmdError> {
        Self::read(repo, vfs, Losing::Patch(RepoPath::from(name))).await
    }

    async fn read(repo: &RepoHandle, vfs: Arc<dyn Vfs>, of: Losing) -> Result<Lost, CmdError> {
        let mut submodules = Submodules::new();
        let mut check_checkout = BTreeSet::new();
        let (head, mut files, dir) = match &of {
            Losing::Paths(paths) => {
                let records = paths.iter().cloned().map(|path| (path, Record::new())).collect();
                let files = records_on_disk(&*vfs, &repo.paths().worktree, records, false).await?;
                (None, files, None)
            }
            Losing::Step { rebase, restore } => {
                let (head, mut records) = status(repo, None, TRACKED_STATUS).await?;
                // reset --merge keeps unstaged edits. A restore from the prior
                // index can also overwrite a file whose index now matches HEAD.
                if !rebase {
                    records.retain(|(e, _)| {
                        staged(e) || matches!(e.change, Change::Unmerged { .. }) || restore.contains(&e.path)
                    });
                }
                let files = on_disk(&*vfs, &repo.paths().worktree, records, None).await?;
                (Some(head), files, None)
            }
            Losing::Reset(loss, to) => {
                let (mut records, mut against) = overwritten(repo, *loss, to, &*vfs, &mut submodules).await?;
                // A CRLF checkout can show up as modified on size alone. Hard
                // reset also replaces the index, so never hide a staged edit.
                if *loss == Loss::Hard {
                    for (entry, _) in &records {
                        if only_modified_on_disk(entry) && !against.contains(&entry.path) {
                            check_checkout.insert(entry.path.clone());
                        }
                    }
                }
                // Git itself stops a keep reset at an untracked file, but not at an ignored one.
                let known: BTreeSet<_> = records.iter().map(|(entry, _)| entry.path.clone()).collect();
                let mut written = missing_paths(repo, to, *loss).await?;
                if *loss != Loss::Keep {
                    // Assume-unchanged can hide a deletion from both status and
                    // diff, even when a new file occupies a parent directory.
                    let skipped = crate::gitignore::skipped(repo, None).await?;
                    written.extend(skipped.iter().cloned());
                    against.extend(skipped);
                }
                let in_the_way = collisions(repo, &*vfs, written, *loss == Loss::Keep).await?;
                records.extend(
                    in_the_way
                        .into_iter()
                        .filter(|path| !known.contains(path))
                        .map(|path| {
                            let change = Change::Untracked;
                            (StatusEntry { path, change }, UNTRACKED.to_vec())
                        }),
                );
                let mut files = on_disk(&*vfs, &repo.paths().worktree, records, None).await?;
                if *loss != Loss::Keep {
                    skipped_changes(repo, &*vfs, &mut files, against).await?;
                }
                (None, files, None)
            }
            Losing::Worktree(root, path) => {
                let args = [
                    "--branch",
                    "--untracked-files=all",
                    "--ignored",
                    "--ignore-submodules=none",
                ];
                let (head, records) = status(repo, Some(path), &args).await?;
                let skipped = crate::gitignore::skipped(repo, Some(path)).await?;
                let files = on_disk(&*vfs, root, records, Some(skipped)).await?;
                (Some(head), files, Some(path.as_os_str()))
            }
            Losing::Patch(path) => {
                let stat = vfs
                    .lstat(&path.under(&repo.paths().worktree))
                    .await
                    .map_err(|err| CmdError::UserLiteral(format!("Cannot look at {path}: {err}").into()))?;
                if stat.kind != FileKind::File {
                    return Err(CmdError::UserLiteral(
                        format!("{path} exists and is not a regular file").into(),
                    ));
                }
                let file = File {
                    stat: Some(stat),
                    ..File::default()
                };
                (None, Files::from([(path.clone(), file)]), None)
            }
            Losing::Checkout(file) => {
                let path = file.to_os_string();
                let args: [&OsStr; 4] = [
                    "--untracked-files=all".as_ref(),
                    "--ignored".as_ref(),
                    "--".as_ref(),
                    &path,
                ];
                let (_, records) = status(repo, None, &args).await?;
                let mut files = on_disk(&*vfs, &repo.paths().worktree, records, None).await?;
                skipped_changes(repo, &*vfs, &mut files, BTreeSet::from([file.clone()])).await?;
                (None, files, None)
            }
        };
        let ignore_touch = matches!(of, Losing::Paths(_) | Losing::Reset(..) | Losing::Step { .. });
        read_contents(repo, dir, &mut files, ignore_touch).await?;
        if let Losing::Reset(loss, to) = &of {
            let check = |p: &RepoPath| *loss == Loss::Worktree || check_checkout.contains(p);
            for path in matching_files(repo, to, &files, check).await? {
                files.remove(&path);
            }
        }
        // A protecting ref can disappear while hashing a large ignored directory.
        let detached = head
            .as_ref()
            .filter(|head| head.branch.is_none())
            .and_then(|head| head.commit.as_deref());
        let detached_commits = if let (Some(path), Some(tip)) = (dir, detached) {
            let args = [
                "rev-list",
                "--count",
                tip,
                "--not",
                "--branches",
                "--tags",
                "--remotes",
                "--",
            ];
            let argv: Vec<_> = [OsStr::new("-C"), path]
                .into_iter()
                .chain(args.map(OsStr::new))
                .collect();
            commit_count(&read_git(repo, &argv).await?)?
        } else {
            0
        };
        Ok(Lost {
            vfs,
            of,
            head,
            detached_commits,
            files,
            submodules,
        })
    }

    /// Compare only paths the reset can discard.
    async fn step_question(
        &self,
        repo: &RepoHandle,
        sequence: &Sequence,
        abort: Option<&str>,
        cancel: &CancelToken,
    ) -> Result<Option<String>, CmdError> {
        let mut edits: BTreeSet<_> = self.files.keys().cloned().collect();
        if edits.is_empty() {
            return Ok(None);
        }
        let (auto, conflicts) = futures_util::try_join!(
            object_with_cancel(repo, "AUTO_MERGE^{tree}", cancel),
            conflict_paths(repo)
        )?;
        let applying = !matches!(sequence.kind, SequenceKind::Rebase { .. })
            && crate::sequencer::apply_options(repo, sequence).await?.is_some();
        let before = if applying {
            crate::sequencer::apply::saved_step(&*self.vfs, repo, sequence).await?
        } else {
            None
        };
        // An untouched conflict can already contain work staged before an
        // external --no-commit range. AUTO_MERGE cannot distinguish it.
        let unknown = applying && before.is_none();
        let prior = |p: &RepoPath| {
            before.as_ref().is_some_and(|step| step.staged.contains(p)) || (unknown && conflicts.contains(p))
        };
        if let Some(tree) = &auto {
            let changed = edits_since(repo, tree, &self.files).await?;
            // AUTO_MERGE includes the starting index and all earlier successful picks.
            // For a range started outside ned we have only the stopped patch to compare.
            let external = if unknown {
                Some(automatic_paths(repo, sequence, &self.files).await?)
            } else {
                None
            };
            edits.retain(|p| {
                prior(p) || changed.contains(p) || external.as_ref().is_some_and(|paths| !paths.contains(p))
            });
        } else if !conflicts.is_empty() || applying {
            let applied = automatic_paths(repo, sequence, &self.files).await?;
            // An unstaged resolution still has unmerged index entries. Without
            // AUTO_MERGE we cannot tell it from Git's original conflict.
            edits.retain(|p| prior(p) || conflicts.contains(p) || !applied.contains(p));
        }
        if let Some(path) = edits.difference(&conflicts).next() {
            return Err(CmdError::user(format!(
                "This would discard changes in {}",
                path.in_quotes()
            )));
        }
        let question = abort.unwrap_or("Skip and discard changes?");
        Ok((!edits.is_empty()).then(|| named_loss(edits.iter(), question)))
    }

    /// Ignored files alone don't require `git worktree remove --force`, but removal still deletes them.
    pub fn has_changes(&self) -> bool {
        self.files
            .values()
            .any(|file| matches!(file.record.first(), Some(kind) if *kind != b'!'))
    }

    pub fn ignored_files(&self) -> usize {
        self.files
            .values()
            .filter(|file| file.record.first() == Some(&b'!') && file.stat.is_some())
            .count()
    }

    fn counts(&self) -> (usize, usize) {
        let records = || self.files.values().filter(|file| !file.record.is_empty());
        let untracked = records().filter(|file| file.record == UNTRACKED).count();
        (records().count() - untracked, untracked)
    }

    async fn same(&self, repo: &RepoHandle) -> CmdResult {
        let now = Self::read(repo, Arc::clone(&self.vfs), self.of.clone()).await?;
        if self.head != now.head {
            return Err(changed("The commit checked out there"));
        }
        if now.detached_commits > self.detached_commits {
            return Err(changed("The number of commits on no branch"));
        }
        if let Some(path) = difference(&self.files, &now.files) {
            if matches!(self.of, Losing::Paths(_)) {
                return Err(file_changed(path));
            }
            return Err(changed(&path.label()));
        }
        if let Some(path) = difference(&self.submodules, &now.submodules) {
            return Err(changed(&path.label()));
        }
        // The main repository's HEAD says nothing about a checkout in the linked worktree.
        if let (Losing::Worktree(root, _), Some(head)) = (&self.of, &self.head) {
            let all = crate::worktree::worktrees(repo, CancelToken::detached()).await?;
            if !all.iter().any(|wt| {
                wt.path == *root
                    && wt.branch.as_deref().map(short_ref) == head.branch.as_deref()
                    && wt.head.as_deref().filter(|oid| !oid.bytes().all(|b| b == b'0'))
                        == head.commit.as_deref()
            }) {
                return Err(changed("The commit checked out there"));
            }
        }
        Ok(())
    }
}

async fn read_contents(
    repo: &RepoHandle,
    dir: Option<&OsStr>,
    files: &mut Files,
    ignore_touch: bool,
) -> CmdResult {
    let paths: Vec<_> = files
        .iter()
        .filter(|(_, file)| file.stat.as_ref().is_some_and(|stat| stat.kind == FileKind::File))
        .map(|(path, _)| path.clone())
        .collect();
    let hashes = file_hashes(repo, dir, &paths).await?;
    for (path, hash) in paths.into_iter().zip(hashes) {
        if let Some(file) = files.get_mut(&path) {
            file.content = hash.into_bytes();
        }
    }
    // Ignore timestamp drift only when we have the raw bytes or the link target.
    if ignore_touch {
        for file in files.values_mut() {
            if !file.content.is_empty()
                && let Some(stat) = &mut file.stat
            {
                stat.mtime = None;
            }
        }
    }
    Ok(())
}

/// Resolve-undo retains the receiving path even when Git followed a rename.
pub(crate) async fn conflict_paths(repo: &RepoHandle) -> Result<BTreeSet<RepoPath>, CmdError> {
    let stages = read_git_bytes(repo, &["ls-files", "-u", "--resolve-undo", "-z"]).await?;
    let mut conflicts = BTreeSet::new();
    for row in nul_paths(&stages) {
        let (path, _) = ned_git::repo::staged_entry(row)
            .ok_or_else(|| CmdError::user("Cannot read the conflict stages"))?;
        conflicts.insert(path);
    }
    Ok(conflicts)
}

/// Compare both sides of a partial edit. An unmerged entry has no stage zero
/// to compare, so only its working file counts.
async fn edits_since(repo: &RepoHandle, tree: &str, files: &Files) -> Result<BTreeSet<RepoPath>, CmdError> {
    let cached = ["--cached", "--diff-filter=u", tree];
    let index = changed_paths(repo, &cached).await?;
    // A clean filter or the index stat cache can hide a working edit from diff.
    let mut edits: BTreeSet<_> = files.keys().cloned().collect();
    for path in matching_files(repo, tree, files, |p| !index.contains(p)).await? {
        edits.remove(&path);
    }
    Ok(edits)
}

/// Without an automatic merge tree, a path name alone cannot rule out a
/// subsequent edit. Both the index and disk must match the patch result.
async fn automatic_paths(
    repo: &RepoHandle,
    sequence: &Sequence,
    files: &Files,
) -> Result<BTreeSet<RepoPath>, CmdError> {
    // A no-commit pick can have a todo entry but no CHERRY_PICK_HEAD.
    let oid = if matches!(sequence.kind, SequenceKind::Rebase { .. }) {
        // The apply backend has no stopped-sha file.
        commit_of(repo, "REBASE_HEAD").await?
    } else {
        sequence
            .heads
            .first()
            .or_else(|| sequence.todo.first()?.oid.as_ref())
            .cloned()
    };
    let Some(oid) = oid.as_deref() else {
        return Ok(BTreeSet::new());
    };
    crate::menus::check_rev(oid)?;
    let result = if sequence.kind == SequenceKind::Revert {
        let Some(parent) = commit_of(repo, &format!("{oid}^")).await? else {
            return Ok(BTreeSet::new());
        };
        parent
    } else {
        oid.to_owned()
    };
    let mut args = vec!["diff-tree", "-r", "-m", "--root", "--no-renames"];
    args.extend(["--no-commit-id", "--name-only", "-z", oid, "--"]);
    let mut paths = names(repo, &args).await?;
    let edits = edits_since(repo, &result, files).await?;
    paths.retain(|p| !edits.contains(p));
    Ok(paths)
}

/// Compare the captured bytes and executable bit with what Git would check out.
/// A clean filter can hide a difference, and a stat change can invent one.
async fn matching_files(
    repo: &RepoHandle,
    to: &str,
    files: &Files,
    include: impl Fn(&RepoPath) -> bool,
) -> Result<Vec<RepoPath>, CmdError> {
    let paths: BTreeSet<_> = files
        .iter()
        .filter(|(path, file)| {
            include(path)
                && !file.record.is_empty()
                && file.record != UNTRACKED
                && file
                    .stat
                    .as_ref()
                    .is_none_or(|s| matches!(s.kind, FileKind::File | FileKind::Symlink))
        })
        .map(|(path, _)| path.clone())
        .collect();
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let target = crate::stash_cleanup::entries(repo, to, &paths).await?;
    let cache = BlobCache::shared(repo);
    let mut regular = Vec::new();
    let mut matching = Vec::new();
    let mut link_files = Vec::new();
    for (path, entry) in &target {
        let file = &files[path];
        if file.stat.is_none() && matches!(entry, crate::stash_cleanup::Entry::Missing) {
            matching.push(path.clone());
            continue;
        }
        let Some((mode, oid)) = entry.blob() else { continue };
        match (file.stat.as_ref().map(|s| s.kind), mode) {
            (Some(FileKind::File), "100644" | "100755") if !file.executable_changed(mode == "100755") => {
                let raw = std::str::from_utf8(&file.content)
                    .map_err(|_| CmdError::user("Invalid git blob hash"))?;
                regular.push((path, oid, raw, cache.ask_repo_rule(path.clone())));
            }
            (Some(FileKind::Symlink), "120000") => {
                if matches_blob(repo, oid, file.content.clone().into())
                    .await
                    .map_err(sections::git_error)?
                {
                    matching.push(path.clone());
                }
            }
            (Some(FileKind::File), "120000")
                if file.content == oid.as_bytes() && !file.executable_changed(false) =>
            {
                link_files.push(path.clone());
            }
            _ => {}
        }
    }
    // With symlinks disabled, Git writes the target verbatim, without checkout filters.
    if !link_files.is_empty()
        && read_git(repo, &["config", "--bool", "--default=true", "core.symlinks"])
            .await?
            .trim()
            == "false"
    {
        matching.extend(link_files);
    }
    // Awaiting the first request reads attributes for the whole batch. Most
    // paths need only the raw hashes, even on a remote host.
    let cancel = CancelToken::detached();
    for (path, oid, raw, request) in regular {
        let rule = request.read(&cancel).await.map_err(sections::git_error)?;
        let same = if rule == EolRule::none() {
            raw == oid
        } else {
            checkout_matches(repo, None, path, oid, raw).await?
        };
        if same {
            matching.push(path.clone());
        }
    }
    Ok(matching)
}

pub(crate) async fn has_skipped_edits(
    repo: &RepoHandle,
    vfs: &dyn Vfs,
    paths: BTreeSet<RepoPath>,
) -> Result<bool, CmdError> {
    let mut files = Files::new();
    skipped_changes(repo, vfs, &mut files, paths).await?;
    Ok(!files.is_empty())
}

/// Status omits assume-unchanged edits and paths outside a sparse checkout.
/// Compare present files to the index before replacing or removing them.
async fn skipped_changes(
    repo: &RepoHandle,
    vfs: &dyn Vfs,
    files: &mut Files,
    mut skipped: BTreeSet<RepoPath>,
) -> CmdResult {
    skipped.retain(|path| !files.contains_key(path));
    if skipped.is_empty() {
        return Ok(());
    }
    let paths: Vec<_> = skipped.into_iter().collect();
    let entries = index_entries(repo, &paths).await?;
    let records = paths
        .into_iter()
        .filter_map(|path| {
            let entry = entries.get(&path)?.first()?;
            Some((path, entry.oid.as_bytes().to_vec()))
        })
        .collect();
    let mut present = records_on_disk(vfs, &repo.paths().worktree, records, false).await?;
    present.retain(|_, file| file.stat.as_ref().is_some_and(|s| s.kind != FileKind::Dir));
    let paths: Vec<_> = present.keys().cloned().collect();
    let matching = matching_on_disk(repo, vfs, &paths, &entries).await?;
    for (path, file) in present {
        let mode = entries[&path][0].mode;
        if !matching.contains_key(&path) || file.executable_changed(mode & 0o100 != 0) {
            files.insert(path, file);
        }
    }
    Ok(())
}

fn difference<'a, T: PartialEq>(
    was: &'a BTreeMap<RepoPath, T>,
    now: &'a BTreeMap<RepoPath, T>,
) -> Option<&'a RepoPath> {
    // A new child can change its directory's stamp too. Paths sort after their parents.
    was.iter()
        .rfind(|(path, file)| now.get(path) != Some(file))
        .or_else(|| now.iter().find(|(path, _)| !was.contains_key(path)))
        .map(|(path, _)| path)
}

async fn status<S: AsRef<OsStr>>(
    repo: &RepoHandle,
    path: Option<&OsStr>,
    args: &[S],
) -> Result<(Head, Vec<(StatusEntry, Record)>), CmdError> {
    let argv: Vec<&OsStr> = path
        .into_iter()
        .flat_map(|path| [OsStr::new("-C"), path])
        .chain(["status", "--porcelain=v2", "-z", "--no-renames"].map(OsStr::new))
        .chain(args.iter().map(AsRef::as_ref))
        .collect();
    let out = read_git_bytes(repo, &argv).await?;
    let status = status_v2::parse(&out).map_err(sections::git_error)?;
    let records = nul_paths(&out)
        .into_iter()
        .filter(|record| !record.starts_with(b"#"))
        .map(<[u8]>::to_vec);
    let head = Head {
        branch: status.branch.head,
        commit: status.branch.oid,
    };
    Ok((head, status.entries.into_iter().zip(records).collect()))
}

/// A missing parent or a file in its place also means the path is absent. Other errors stop the write.
fn file_stat(path: &RepoPath, result: io::Result<Stat>) -> Result<Option<Stat>, CmdError> {
    match result {
        Ok(stat) => Ok(Some(stat)),
        Err(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => Ok(None),
        Err(err) => Err(CmdError::UserLiteral(
            format!("Cannot look at {}: {err}", path.label()).into(),
        )),
    }
}

pub(crate) async fn file_stats<'a>(
    vfs: &dyn Vfs,
    root: &Path,
    paths: impl ExactSizeIterator<Item = &'a RepoPath> + Clone,
) -> Result<Vec<Option<Stat>>, CmdError> {
    let stats = checked_stats(vfs, paths.clone().map(|path| path.under(root)).collect()).await?;
    paths
        .zip(stats)
        .map(|(path, stat)| file_stat(path, stat))
        .collect()
}

/// Expand directories Git reports as one entry. Removing a worktree also loses submodules
/// and files omitted from status.
async fn on_disk(
    vfs: &dyn Vfs,
    root: &Path,
    entries: Vec<(StatusEntry, Record)>,
    skipped: Option<Vec<RepoPath>>,
) -> Result<Files, CmdError> {
    let whole = skipped.is_some();
    let mut records: BTreeMap<_, _> = entries
        .into_iter()
        .map(|(entry, record)| (entry.path, record))
        .collect();
    for path in skipped.into_iter().flatten() {
        records.entry(path).or_default();
    }
    records_on_disk(vfs, root, records, whole).await
}

async fn records_on_disk(
    vfs: &dyn Vfs,
    root: &Path,
    records: BTreeMap<RepoPath, Record>,
    whole: bool,
) -> Result<Files, CmdError> {
    let stats = file_stats(vfs, root, records.keys()).await?;
    let mut files = Files::new();
    let mut dirs = Vec::new();
    for ((path, record), stat) in records.into_iter().zip(stats) {
        let dir = stat.as_ref().is_some_and(|stat| stat.kind == FileKind::Dir);
        if dir && (whole || matches!(record.first(), Some(b'?' | b'!'))) {
            dirs.push((path.clone(), record.first() == Some(&b'!')));
        }
        // A directory replacing a deleted file must not count as an absent path.
        let stat = stat.filter(|_| !dir || !whole || record.is_empty());
        files.insert(
            path,
            File {
                record,
                stat,
                ..File::default()
            },
        );
    }
    while let Some((dir, ignored)) = dirs.pop() {
        let listed = vfs
            .list_dir(&dir.under(root))
            .await
            .map_err(|err| CmdError::UserLiteral(format!("Cannot look at {}: {err}", dir.label()).into()))?;
        let above = dir.as_bytes().strip_suffix(b"/").unwrap_or(dir.as_bytes());
        for entry in listed {
            let path = RepoPath::from_bytes(&[above, b"/", entry.name.as_encoded_bytes()].concat());
            if entry.stat.kind == FileKind::Dir {
                dirs.push((path, ignored));
            } else {
                let record = if ignored { vec![b'!'] } else { Record::new() };
                files.insert(
                    path,
                    File {
                        record,
                        stat: Some(entry.stat),
                        ..File::default()
                    },
                );
            }
        }
    }
    let links: Vec<_> = files
        .iter_mut()
        .filter(|(_, file)| {
            file.stat
                .as_ref()
                .is_some_and(|stat| stat.kind == FileKind::Symlink)
        })
        .collect();
    if !links.is_empty() {
        let targets = vfs
            .lstat_many(links.iter().map(|(path, _)| path.under(root)).collect())
            .await;
        if targets.len() != links.len() {
            return Err(CmdError::user("Incomplete link listing"));
        }
        for ((path, file), target) in links.into_iter().zip(targets) {
            let target = target
                .and_then(|entry| entry.link_target)
                .ok_or_else(|| CmdError::UserLiteral(format!("Cannot read link {}", path.label()).into()))?;
            file.content = target.into_os_string().into_encoded_bytes();
        }
    }
    Ok(files)
}

/// Include untracked and ignored files at the target paths and on either side of a file/directory
/// collision. Only ignored files are at risk with `--keep`.
pub(crate) async fn in_the_way(
    repo: &RepoHandle,
    vfs: &dyn Vfs,
    to: &str,
    loss: Loss,
) -> Result<Vec<RepoPath>, CmdError> {
    collisions(
        repo,
        vfs,
        missing_paths(repo, to, loss).await?,
        loss == Loss::Keep,
    )
    .await
}

async fn missing_paths(repo: &RepoHandle, to: &str, loss: Loss) -> Result<BTreeSet<RepoPath>, CmdError> {
    let mut args = vec![
        "diff",
        "--name-only",
        "-z",
        "--no-renames",
        "--ignore-submodules",
        "--diff-filter=D",
    ];
    if loss == Loss::Keep {
        // A tracked file whose place on disk is taken counts as deleted, and a keep reset leaves it so.
        args.push("--cached");
    }
    args.extend([to, "--"]);
    names(repo, &args).await
}

async fn collisions(
    repo: &RepoHandle,
    vfs: &dyn Vfs,
    written: BTreeSet<RepoPath>,
    keep: bool,
) -> Result<Vec<RepoPath>, CmdError> {
    let places: BTreeSet<_> = written
        .iter()
        .flat_map(|path| parents(path).chain(std::iter::once(path.clone())))
        .collect();
    let stats = file_stats(vfs, &repo.paths().worktree, places.iter()).await?;
    let taken: Vec<_> = places
        .iter()
        .zip(stats)
        .filter(|(path, stat)| {
            stat.as_ref()
                .is_some_and(|s| s.kind != FileKind::Dir || written.contains(*path))
        })
        .map(|(path, _)| path.to_os_string())
        .collect();
    let mut found = Vec::new();
    for batch in path_batches(&taken) {
        let mut args: Vec<&OsStr> = ["ls-files", "-z", "--others"].map(OsStr::new).to_vec();
        if keep {
            args.extend(["--ignored", "--exclude-standard"].map(OsStr::new));
        }
        args.push(OsStr::new("--"));
        args.extend(batch.iter().map(OsString::as_os_str));
        let out = read_git_bytes(repo, &args).await?;
        found.extend(nul_paths(&out).into_iter().map(RepoPath::from_bytes));
    }
    Ok(found)
}

fn rebase_question(action: &str, commit: &str, after: usize) -> Option<String> {
    let verb = if action == "drop" { "remove" } else { action };
    match after {
        0 if action != "drop" => None,
        0 => Some(format!("Rebase to {verb} {commit}?")),
        n => Some(format!(
            "Rebase to {verb} {commit}, rewriting {} after it?",
            count(n, "commit")
        )),
    }
}

/// Editing one commit rewrites the commits after it, up to the planned tip.
pub(crate) async fn confirm_rebase(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    plan: &Plan,
    commit: &str,
    action: &str,
) -> CmdResult {
    if !on(core)? {
        return Ok(());
    }
    let after = commits_between(repo, commit, plan.tip()?).await?;
    let question = rebase_question(action, &named(repo, commit).await?, after);
    ask(core, inv, question).await
}

fn instant_question(squash: bool, commit: &str, after: usize) -> Option<String> {
    let what = if squash { "Squash into" } else { "Fix up" };
    (after > 0).then(|| format!("{what} {commit}, rewriting {} after it?", count(after, "commit")))
}

pub(crate) async fn confirm_instant(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    plan: &Plan,
    rev: &str,
    squash: bool,
) -> CmdResult {
    if !on(core)? {
        return Ok(());
    }
    let after = commits_between(repo, rev, plan.tip()?).await?;
    let question = instant_question(squash, &named(repo, rev).await?, after);
    ask(core, inv, question).await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Loss {
    Hard,
    Keep,
    Worktree,
}

fn named_loss<'a>(paths: impl Iterator<Item = &'a RepoPath>, question: &str) -> String {
    let names = paths.map(RepoPath::in_quotes).collect::<Vec<_>>().join(", ");
    if names.is_empty() {
        return question.to_owned();
    }
    format!("{names} — {question}")
}

fn reset_question(
    loss: Loss,
    head: &str,
    commit: &str,
    dropped: usize,
    (changed, untracked): (usize, usize),
) -> Option<String> {
    let mut lost = Vec::new();
    if dropped > 0 {
        lost.push(format!("dropping {}", count(dropped, "commit")));
    }
    if changed > 0 {
        let what = if loss == Loss::Worktree {
            "unstaged"
        } else {
            "uncommitted"
        };
        lost.push(format!("discarding {what} changes in {}", count(changed, "file")));
    }
    if untracked > 0 {
        lost.push(format!("overwriting {}", count(untracked, "untracked file")));
    }
    let last = lost.pop()?;
    let lost = if lost.is_empty() {
        last
    } else {
        format!("{} and {last}", lost.join(", "))
    };
    let reset = match loss {
        Loss::Hard => format!("Reset {head} hard to"),
        Loss::Keep => format!("Reset {head} to"),
        Loss::Worktree => "Reset the work tree to".to_owned(),
    };
    Some(format!("{reset} {commit}, {lost}?"))
}

/// Candidates only. With diff.autoRefreshIndex off, Git before 2.52 lists
/// stat-only differences even with --exit-code, including untouched conflicts.
async fn worktree_diff(repo: &RepoHandle, to: &str) -> Result<BTreeSet<RepoPath>, CmdError> {
    names(repo, &["diff", "--name-only", "-z", "--no-renames", to, "--"]).await
}

/// With index refresh disabled, both --quiet and --name-only can count a
/// stat-only change. Patch output compares contents, including binary blobs.
pub(crate) async fn has_unstaged(repo: &RepoHandle, cancel: &CancelToken) -> Result<bool, CmdError> {
    let args = [
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "--unified=0",
        "--",
    ];
    // Only the first output byte matters. Keep enough stderr for a Git error.
    let out = repo
        .run(
            GitInvocation::read(args).limit(ned_git::cli::DIAGNOSTIC_MAX),
            cancel.clone(),
        )
        .await
        .and_then(|out| out.checked("diff"))
        .map_err(sections::git_error)?;
    Ok(!out.stdout.is_empty())
}

fn dirty_module(entry: &StatusEntry) -> bool {
    matches!(&entry.change, Change::Tracked { submodule: Some(state), .. }
        | Change::Unmerged { submodule: Some(state), .. } if state.modified || state.commit_changed)
}

/// A gitlink records only that the checkout is dirty. A second save or a new
/// staged blob inside it can leave that record unchanged.
async fn module_changes(
    repo: &RepoHandle,
    vfs: &dyn Vfs,
    mut pending: Vec<RepoPath>,
) -> Result<Submodules, CmdError> {
    let mut modules = Submodules::new();
    while let Some(path) = pending.pop() {
        let dir = path.to_os_string();
        let args = [
            "--branch",
            "--no-ahead-behind",
            "--untracked-files=no",
            "--ignore-submodules=none",
        ];
        let (head, entries) = status(repo, Some(&dir), &args).await?;
        for (entry, _) in &entries {
            if dirty_module(entry) {
                pending.push(RepoPath::from_bytes(
                    &[path.as_bytes(), b"/", entry.path.as_bytes()].concat(),
                ));
            }
        }
        let root = path.under(&repo.paths().worktree);
        let mut files = on_disk(vfs, &root, entries, None).await?;
        read_contents(repo, Some(&dir), &mut files, true).await?;
        modules.insert(path, (head, files));
    }
    Ok(modules)
}

/// Status changes at risk, and the paths to check for raw changes hidden from Git.
async fn overwritten(
    repo: &RepoHandle,
    loss: Loss,
    to: &str,
    vfs: &dyn Vfs,
    submodules: &mut Submodules,
) -> Result<(Vec<(StatusEntry, Record)>, BTreeSet<RepoPath>), CmdError> {
    if loss == Loss::Keep {
        return Ok(Default::default());
    }
    let (_, mut entries) = status(repo, None, &["--untracked-files=no", "--ignore-submodules=none"]).await?;
    // A non-recursive reset only moves the gitlink in the index.
    let submodule =
        |e: &StatusEntry| matches!(&e.change, Change::Tracked { submodule, .. } if submodule.is_some());
    let dirty: Vec<_> = entries
        .iter()
        .filter(|(e, _)| dirty_module(e))
        .map(|(e, _)| e.path.clone())
        .collect();
    if !dirty.is_empty()
        && crate::menus::read_config(repo)
            .await?
            .get("submodule.recurse")
            .is_some_and(crate::menus::git_true)
    {
        *submodules = module_changes(repo, vfs, dirty).await?;
    } else {
        entries.retain(|(e, _)| !(only_modified_on_disk(e) && submodule(e)));
    }
    if loss == Loss::Worktree {
        let against = worktree_diff(repo, to).await?;
        // A clean filter can hide a difference from the target. Let the checkout
        // comparison decide for regular files even when the diff omits them.
        entries.retain(|(entry, _)| {
            let regular = matches!(
                entry.change,
                Change::Tracked {
                    modes: [_, _, 0o100644 | 0o100755],
                    ..
                }
            );
            unstaged(entry) && (regular || against.contains(&entry.path))
        });
        return Ok((entries, against));
    }
    let mut check = changed_paths(repo, &["--cached", to]).await?;
    // A soft reset during a split can leave the index and disk at the original
    // tip. Check the actual checkout bytes before excluding those paths.
    entries.retain(|(e, _)| {
        if staged(e) && !unstaged(e) && !check.contains(&e.path) && !submodule(e) {
            check.insert(e.path.clone());
            return false;
        }
        true
    });
    Ok((entries, check))
}

/// Even with `git.confirm_rewrite` off, ask before a reset loses uncommitted files.
pub(crate) async fn confirm_reset(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    loss: Loss,
    head: &Head,
    to: &str,
) -> Result<(String, Plan), CmdError> {
    let (commit, lost, question) = checking(core, inv, async {
        let commit = chosen_commit(repo, to).await?;
        let lost = Lost::by_reset(repo, Arc::clone(&core.services().vfs), loss, &commit).await?;
        let files = lost.counts();
        let question = if on(core)? {
            let dropped = match &head.commit {
                Some(from) if loss != Loss::Worktree => commits_between(repo, &commit, from).await?,
                _ => 0,
            };
            reset_question(loss, head.name(), &named(repo, &commit).await?, dropped, files)
        } else {
            (files != (0, 0)).then(|| "Uncommitted changes will be lost.  Proceed?".to_owned())
        };
        Ok((commit, lost, question))
    })
    .await?;
    let question = question.map(|q| named_loss(lost.files.keys(), &q));
    ask(core, inv, question).await?;
    let plan = Plan::new("nothing was reset")
        .names(to, Some(&commit))
        .files(lost);
    let plan = if loss == Loss::Worktree {
        plan
    } else {
        plan.head(head)
    };
    Ok((commit, plan))
}

fn checkout_question(file: &str, commit: &str) -> String {
    format!("Check out {file} from {commit}, discarding uncommitted changes in it?")
}

/// Checkout can overwrite staged changes even when the working file matches the target.
pub(crate) async fn confirm_checkout(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    head: &Head,
    rev: &str,
    file: &RepoPath,
) -> Result<(String, Plan), CmdError> {
    let (commit, lost, question, plan) = checking(core, inv, async {
        let paths = std::slice::from_ref(file);
        let plan = Plan::new("nothing was checked out")
            .index(paths, index_entries(repo, paths).await?)
            .restore_files(core, repo, paths)
            .await?;
        let commit = chosen_commit(repo, rev).await?;
        let vfs = Arc::clone(&core.services().vfs);
        let lost = Lost::read(repo, vfs, Losing::Checkout(file.clone())).await?;
        let question =
            if on(core)? && !lost.files.is_empty() && checkout_discards(repo, file, &commit, &lost).await? {
                Some(checkout_question(&file.label(), &named(repo, &commit).await?))
            } else {
                None
            };
        Ok((commit, lost, question, plan))
    })
    .await?;
    ask(core, inv, question).await?;
    let plan = plan.head(head).names(rev, Some(&commit)).files(lost);
    Ok((commit, plan))
}

/// An untracked file would be overwritten. A tracked one might already match the chosen commit.
async fn checkout_discards(
    repo: &RepoHandle,
    file: &RepoPath,
    commit: &str,
    lost: &Lost,
) -> Result<bool, CmdError> {
    if lost
        .files
        .values()
        .any(|file| matches!(file.record.first(), Some(b'?' | b'!')))
    {
        return Ok(true);
    }
    for cached in [false, true] {
        let mut args = vec!["diff", "--name-only", "-z", "--no-renames"];
        if cached {
            args.push("--cached");
        }
        args.extend([commit, "--"]);
        let mut argv: Vec<OsString> = args.into_iter().map(OsString::from).collect();
        argv.push(file.to_os_string());
        if !read_git_bytes(repo, &argv).await?.is_empty() {
            return Ok(true);
        }
    }
    // Even a restore from HEAD overwrites assume-unchanged edits that both diffs omit.
    Ok(matching_files(repo, commit, &lost.files, |_| true).await?.len() != lost.files.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_head_requires_confirmation() {
        assert!(rebase_question("drop", "HEAD", 0).is_some());
    }

    #[test]
    fn git_future_sizes() {
        // Infer the future types without opening a repository or running Git.
        fn bytes<F: Future>(
            _: impl FnOnce(&'static AsyncCx, &'static Invocation, &'static RepoHandle, &'static Plan) -> F,
        ) -> usize {
            std::mem::size_of::<F>()
        }

        let run = bytes(|_, _, repo, _| repo.run(GitInvocation::read(["status"]), CancelToken::detached()));
        let head = bytes(|_, _, repo, _| Head::read(repo));
        let sequence = bytes(|_, _, repo, _| rebase::sequence_kind(repo));
        let rewrite = bytes(|core, inv, repo, _| Plan::rewrite(core, inv, repo, "nothing was rewritten"));
        let check = bytes(|_, _, repo, plan| plan.check(repo));
        let menu = bytes(|core, inv, _, _| crate::menus::open(core, inv, "git.dispatch"));
        eprintln!("Git future bytes: run {run}, head {head}, sequence {sequence}");
        eprintln!("Git future bytes: rewrite {rewrite}, check {check}, menu {menu}");
        assert!(run <= 1024, "the read waiter holds {run} bytes");
        assert!(rewrite <= 1024, "the rewrite waiter holds {rewrite} bytes");
        assert!(menu <= 2048, "the menu waiter holds {menu} bytes");
    }

    #[test]
    fn a_plan_notices_every_file_that_differs() {
        let files = |files: &[(&str, &str, u64)]| -> Files {
            let file = |(name, record, len): &(&str, &str, u64)| {
                let stat = Stat {
                    len: *len,
                    ..Stat::default()
                };
                let file = File {
                    record: record.as_bytes().to_vec(),
                    stat: Some(stat),
                    ..File::default()
                };
                (RepoPath::from(*name), file)
            };
            files.iter().map(file).collect()
        };
        let was = files(&[("a", "1 MM 1111", 1), ("b", "?", 2)]);
        let differs = |now: &[(&str, &str, u64)]| difference(&was, &files(now)).map(ToString::to_string);
        let (a, b) = (("a", "1 MM 1111", 1), ("b", "?", 2));
        assert_eq!(differs(&[a, b]), None);
        let mut edited = was.clone();
        let path = RepoPath::from("a");
        edited.entry(path.clone()).or_default().content = b"other bytes".to_vec();
        assert_eq!(difference(&was, &edited), Some(&path), "unchanged metadata");
        assert_eq!(differs(&[a, ("b", "?", 3)]).as_deref(), Some("b"), "edited");
        assert_eq!(
            differs(&[("a", "1 MM 2222", 1), b]).as_deref(),
            Some("a"),
            "another version staged"
        );
        assert_eq!(differs(&[a]).as_deref(), Some("b"), "no longer lost");
        assert_eq!(
            differs(&[a, b, ("c", "?", 1)]).as_deref(),
            Some("c"),
            "lost since"
        );
    }

    #[test]
    fn an_unreadable_path_is_not_an_empty_place_for_a_reset() {
        let path = RepoPath::from("notes");
        let missing = Err(io::Error::from(io::ErrorKind::NotFound));
        assert!(matches!(file_stat(&path, missing), Ok(None)));
        let unreadable = Err(io::Error::from(io::ErrorKind::PermissionDenied));
        assert!(file_stat(&path, unreadable).is_err());
    }
}
