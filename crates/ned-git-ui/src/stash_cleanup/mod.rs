// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Stash clean-up checks the index and working file separately, then rechecks each before
//! writing it. Only the original refusal authorizes `git.stash_finish_cleanup` to discard
//! a version outside the stash.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use ned_base::{CancelToken, Prio};
use ned_core::{AsyncCx, CmdError, CmdResult, Invocation, command::Args};
use ned_git::blobs::matches_blob;
use ned_git::cli::{Input, Invocation as GitInvocation};
use ned_git::gix_reads::IndexEntries;
use ned_git::ops::{path_batches, path_input, paths_fit};
use ned_git::parse::diff::{self, FileStatus};
use ned_git::parse::quoted_path::RepoPath;
use ned_git::{GitError, PatchBuilder, PatchError, RepoHandle, WriteOp, repo::class::Classes};
use ned_platform::fs::{FileKind, Stat, Vfs};
use parking_lot::Mutex;
use tokio_util::bytes::Bytes;

use crate::menus::{read_git, read_git_bytes, repository};
use crate::process_buffer::{self, GitRun};
use crate::safety::{self, Plan, file_stats};
use crate::sections;
use crate::stash::{Keep, TempIndex, nul_paths, plumb, plumb_oid, short};

mod positions;

type Entries = BTreeMap<RepoPath, Entry>;

#[derive(Clone, PartialEq, Eq)]
pub(super) enum Entry {
    Missing,
    /// Git's "mode oid", including the executable bit and a symlink's own blob.
    Blob(String),
    /// The empty base for partial staging. A real staged empty file has the same blob.
    Intent(String),
    /// Only the index pointer is restored. A submodule checkout is never removed.
    Gitlink(String),
    /// A directory, special file, or a non-directory parent.
    Blocked,
}

impl Entry {
    pub(super) fn blob(&self) -> Option<(&str, &str)> {
        match self {
            Self::Blob(entry) => entry.split_once(' '),
            _ => None,
        }
    }

    /// The index lists "mode oid" and ls-tree inserts the object type between them.
    fn parse(data: &[u8]) -> Result<Self, CmdError> {
        let invalid = || CmdError::user("Unexpected git object entry");
        let mut fields = std::str::from_utf8(data).map_err(|_| invalid())?.split(' ');
        let mode = fields.next().ok_or_else(invalid)?;
        let oid = fields
            .next_back()
            .filter(|s| crate::revision::is_full_oid(s))
            .ok_or_else(invalid)?;
        match mode {
            "100644" | "100755" | "120000" => Ok(Self::Blob(format!("{mode} {oid}"))),
            "160000" => Ok(Self::Gitlink(format!("{mode} {oid}"))),
            "040000" => Ok(Self::Blocked),
            _ => Err(invalid()),
        }
    }
}

/// The Git hash of the literal bytes of a regular file or the target of a symbolic link.
#[derive(Clone, PartialEq, Eq)]
enum Leaf {
    File(String),
    Link(String),
}

#[derive(Clone, PartialEq, Eq)]
struct Current {
    index: Entry,
    work: Entry,
    raw: Option<Leaf>,
}

struct Difference {
    side: &'static str,
    named: Option<Current>,
}

impl Difference {
    fn changed(side: &'static str) -> Self {
        Self { side, named: None }
    }
}

/// Only operational failures can be retried without first resolving a mismatch.
enum Stop {
    Failed(CmdError),
    Refused(String),
}

impl From<CmdError> for Stop {
    fn from(error: CmdError) -> Self {
        Self::Failed(error)
    }
}

#[derive(Clone)]
struct Cleanup {
    stash: String,
    name: String,
    head: String,
    keep: Keep,
    untracked: bool,
    named: BTreeMap<RepoPath, Current>,
    missing_after_restore: BTreeSet<RepoPath>,
}

/// The current clean-up for each work tree, including one still running.
#[derive(Default)]
struct Stopped(BTreeMap<PathBuf, Cleanup>);

/// Even a snapshot must clear the work tree's previous clean-up.
pub(super) async fn published(
    core: &AsyncCx,
    repo: &RepoHandle,
    stash: String,
    name: String,
    head: String,
    keep: Keep,
    untracked: bool,
) -> CmdResult {
    let cleanup = Cleanup {
        stash,
        name,
        head,
        keep,
        untracked,
        named: BTreeMap::new(),
        missing_after_restore: BTreeSet::new(),
    };
    core.update(|cx| {
        let stopped = &mut cx.editor().ext.get_or_default::<Stopped>().0;
        if keep == Keep::All {
            stopped.remove(&repo.paths().worktree);
        } else {
            stopped.insert(repo.paths().worktree.clone(), cleanup.clone());
        }
    })?;
    if keep == Keep::All {
        return Ok(());
    }
    cleanup.run(core, repo, false).await
}

pub(super) async fn finish(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let cleanup = core
        .read(|r| {
            r.editor()
                .ext
                .get::<Stopped>()?
                .0
                .get(&repo.paths().worktree)
                .cloned()
        })?
        .ok_or_else(|| CmdError::user("No stopped stash clean-up in this repository"))?;
    cleanup.run(&core, &repo, true).await
}

impl Cleanup {
    async fn run(&self, core: &AsyncCx, repo: &RepoHandle, finish: bool) -> CmdResult {
        self.clean(core, repo, finish).await.map_err(|stop| {
            let reason = match stop {
                Stop::Failed(err) => format!(
                    "{err}. Fix the problem and check the files before running \\[git.stash_finish_cleanup]"
                ),
                Stop::Refused(reason) => reason,
            };
            CmdError::user(format!(
                "{} {} ({}): {reason}",
                if finish { "Stash" } else { "Kept stash" },
                short(&self.stash),
                self.name,
            ))
        })?;
        core.update(|cx| {
            let stopped = &mut cx.editor().ext.get_or_default::<Stopped>().0;
            if stopped
                .get(&repo.paths().worktree)
                .is_some_and(|s| s.stash == self.stash)
            {
                stopped.remove(&repo.paths().worktree);
            }
        })?;
        Ok(())
    }

    async fn guard(&self, repo: &RepoHandle) -> Result<(), Stop> {
        if !listed(repo, &self.stash).await? {
            return Err(Stop::Refused("The stash is no longer in the stash list".into()));
        }
        let head = plumb_oid(repo, None, &["rev-parse", "HEAD"]).await?;
        if head != self.head {
            return Err(Stop::Refused(format!(
                "HEAD moved from {} to {}. Clean-up requires the original HEAD",
                short(&self.head),
                short(&head),
            )));
        }
        Ok(())
    }

    /// The stash may be the only copy of the files. Check it and `HEAD` before each write.
    fn agreed(&self) -> Plan {
        let stash = self.stash.clone();
        Plan::new("nothing more was cleaned up")
            .names("HEAD", Some(&self.head))
            .also(move |repo| {
                let stash = stash.clone();
                Box::pin(async move {
                    if listed(&repo, &stash).await? {
                        Ok(())
                    } else {
                        Err(CmdError::user("The stash is no longer in the stash list"))
                    }
                })
            })
    }

    async fn refuse_edited(
        &self,
        core: &AsyncCx,
        repo: &RepoHandle,
        (saved, untracked): (&BTreeSet<RepoPath>, &BTreeSet<RepoPath>),
        edited: BTreeSet<RepoPath>,
        side: &'static str,
    ) -> Result<(), Stop> {
        let mut differing = self.plan(core, repo, saved, untracked, false).await?.differing;
        for path in edited {
            differing.entry(path).or_insert_with(|| Difference::changed(side));
        }
        self.refuse(core, repo, differing, false, true)
    }

    async fn clean(&self, core: &AsyncCx, repo: &RepoHandle, finish: bool) -> Result<(), Stop> {
        if finish {
            self.guard(repo).await?;
        }
        let saved_index = format!("{}^2", self.stash);
        let base = if self.keep == Keep::Index {
            &saved_index
        } else {
            &self.head
        };
        let mut saved = changed_paths(repo, &[base, &self.stash]).await?;
        if self.keep != Keep::Index {
            saved.extend(changed_paths(repo, &[base, &saved_index]).await?);
        }
        let untracked = if self.untracked {
            names(
                repo,
                &["ls-tree", "-rz", "--name-only", &format!("{}^3", self.stash)],
            )
            .await?
        } else {
            BTreeSet::new()
        };
        saved.extend(untracked.iter().cloned());

        let mut plan = self.plan(core, repo, &saved, &untracked, finish).await?;
        if !finish && !plan.differing.is_empty() {
            core.services().clock.sleep(Duration::from_millis(300)).await;
            plan = self.plan(core, repo, &saved, &untracked, false).await?;
        }
        self.guard(repo).await?;
        if !finish && !plan.differing.is_empty() {
            let can_finish = !plan.restore.is_empty()
                || !plan.unstage.is_empty()
                || !plan.remove.is_empty()
                || plan.differing.values().any(|d| d.named.is_some());
            return self.refuse(core, repo, plan.differing, false, can_finish);
        }
        if self.keep == Keep::Worktree && !finish {
            reverse_staged(core, repo, &self.head, &saved_index, &plan.unstage, self.agreed()).await?;
        } else {
            let from = (self.keep != Keep::Index).then_some(self.head.as_str());
            while !plan.restore.is_empty() {
                let edited = Edited::default();
                let agreed = self.agreed().also(unedited(core, &plan.restore, &edited));
                let restored = restore(core, repo, from, "--worktree", plan.restore.keys(), agreed).await;
                let Err(err) = restored else { break };
                let edited = std::mem::take(&mut *edited.lock());
                if edited.is_empty() {
                    // Only a failed child could have unlinked files during checkout.
                    if matches!(err.cause.as_deref(), Some(GitError::Failed { .. })) {
                        self.remember_missing(core, repo, &plan.restore).await?;
                    }
                    self.guard(repo).await?;
                    return Err(err.error.into());
                }
                if !finish {
                    return self
                        .refuse_edited(core, repo, (&saved, &untracked), edited, "working tree")
                        .await;
                }
                for path in edited {
                    plan.restore.remove(&path);
                    plan.unstage.remove(&path);
                    plan.differing.insert(path, Difference::changed("working tree"));
                }
            }
            // A worktree restore can run a hook that changes the index.
            if !plan.unstage.is_empty() && !plan.restore.is_empty() {
                let paths = plan.unstage.keys().cloned().collect();
                let checked = self.plan(core, repo, &paths, &untracked, true).await?;
                plan.differing.extend(checked.differing);
                plan.unstage = checked.unstage;
            }
            while !plan.unstage.is_empty() {
                let edited = Edited::default();
                let agreed = self
                    .agreed()
                    .also(still_staged(&plan.unstage, &saved_index, &edited));
                let head = Some(self.head.as_str());
                let restored = restore(core, repo, head, "--staged", plan.unstage.keys(), agreed).await;
                let Err(err) = restored else { break };
                let edited = std::mem::take(&mut *edited.lock());
                if edited.is_empty() {
                    self.guard(repo).await?;
                    return Err(err.error.into());
                }
                if !finish && plan.restore.is_empty() {
                    return self
                        .refuse_edited(core, repo, (&saved, &untracked), edited, "index")
                        .await;
                }
                for path in edited {
                    plan.unstage.remove(&path);
                    plan.differing.insert(path, Difference::changed("index"));
                }
            }
        }
        if !plan.remove.is_empty() {
            // A restore can run hooks. Compare again before unlinking anything they could have edited.
            if !plan.restore.is_empty() || !plan.unstage.is_empty() {
                let paths = plan.remove.keys().cloned().collect();
                let leaves = self.plan(core, repo, &paths, &untracked, true).await?;
                plan.differing.extend(leaves.differing);
                plan.remove.retain(|p, _| leaves.remove.contains_key(p));
                self.guard(repo).await?;
            }
            let removed = remove_leaves(core, repo, plan.remove, &mut plan.differing).await;
            repo.refresh(ned_git::Scopes::STATUS | ned_git::Scopes::UNSTAGED);
            removed?;
        }
        if !plan.differing.is_empty() {
            return self.refuse(core, repo, plan.differing, finish, false);
        }
        Ok(())
    }

    /// Git can unlink a file before its smudge filter fails. Only a path already absent at
    /// that failure may be filled in on retry. A later deletion is a new change.
    async fn remember_missing(&self, core: &AsyncCx, repo: &RepoHandle, files: &Files) -> CmdResult {
        let root = &repo.paths().worktree;
        let Ok(kinds) = file_kinds(core.services().vfs.as_ref(), root, files.keys()).await else {
            return Ok(());
        };
        core.update(|cx| {
            let stopped = &mut cx.editor().ext.get_or_default::<Stopped>().0;
            if let Some(s) = stopped.get_mut(root)
                && s.stash == self.stash
            {
                s.missing_after_restore = files
                    .keys()
                    .filter(|p| matches!(kinds[*p], Disk::Missing))
                    .cloned()
                    .collect();
            }
        })?;
        Ok(())
    }

    fn refuse(
        &self,
        core: &AsyncCx,
        repo: &RepoHandle,
        differing: BTreeMap<RepoPath, Difference>,
        finish: bool,
        can_finish: bool,
    ) -> Result<(), Stop> {
        let side = differing
            .values()
            .next()
            .map(|d| d.side)
            .filter(|side| differing.values().all(|d| d.side == *side));
        let paths: Vec<_> = differing
            .iter()
            .map(|(path, d)| {
                if side.is_some() {
                    path.to_string()
                } else {
                    format!("{path} ({})", d.side)
                }
            })
            .collect();
        let label = side.map_or_else(String::new, |side| format!(" ({side})"));
        core.update(|cx| {
            let ed = cx.editor();
            if !finish
                && let Some(s) = ed
                    .ext
                    .get_or_default::<Stopped>()
                    .0
                    .get_mut(&repo.paths().worktree)
                && s.stash == self.stash
            {
                s.named = differing
                    .into_iter()
                    .filter_map(|(path, d)| d.named.map(|n| (path, n)))
                    .collect();
            }
            process_buffer::record_failure(
                ed,
                repo,
                "stash clean-up",
                format!(
                    "{} ({}){label}\n{}",
                    short(&self.stash),
                    self.name,
                    paths.join("\n")
                ),
            );
        })
        .map_err(CmdError::from)?;
        let mut shown = paths[..paths.len().min(3)].join(", ");
        if paths.len() > 3 {
            shown.push_str(&format!(
                " and {} more (\\[git.process_buffer] lists all files)",
                paths.len() - 3
            ));
        }
        let what = if finish {
            "Left files in place"
        } else {
            "Clean-up stopped"
        };
        let mut reason = format!("{what}: {shown}{label}");
        if can_finish {
            reason.push_str(". Check the files before running \\[git.stash_finish_cleanup]");
        }
        Err(Stop::Refused(reason))
    }

    async fn plan(
        &self,
        core: &AsyncCx,
        repo: &RepoHandle,
        saved: &BTreeSet<RepoPath>,
        untracked: &BTreeSet<RepoPath>,
        finish: bool,
    ) -> Result<CleanupPaths, CmdError> {
        repo.write(WriteOp::refresh_index())
            .await
            .map_err(sections::git_error)?;
        let tree = format!("{}^2", self.stash);
        let mut paths = saved.clone();
        if !finish {
            paths.extend(changed_paths(repo, &["--cached", &tree]).await?);
            if self.keep != Keep::Worktree {
                paths.extend(changed_paths(repo, &[&self.stash]).await?);
            }
        }

        let staged = entries(repo, &tree, &paths).await?;
        let index = staged_entries(repo, &staged, &tree).await?;
        let head = entries(repo, &self.head, &paths).await?;
        let mut stashed = entries(repo, &self.stash, &paths).await?;
        if !untracked.is_empty() {
            let leaves = untracked.intersection(&paths).cloned().collect();
            stashed.extend(entries(repo, &format!("{}^3", self.stash), &leaves).await?);
        }
        let work = working_entries(core, repo, &stashed).await?;
        let raw = raw_hashes(repo, &work).await?;
        let mut plan = CleanupPaths::default();
        for path in paths {
            let current = Current {
                work: work[&path].clone(),
                index: index[&path].clone(),
                raw: raw.get(&path).cloned(),
            };
            let target = if self.keep == Keep::Index {
                &current.index
            } else {
                &head[&path]
            };
            let original = &stashed[&path];
            let took_leaf = untracked.contains(&path);
            let named = self.named.get(&path).filter(|_| finish);
            let already_clean = finish && current.work == *target;
            let index_ok = current.index == staged[&path]
                || (!took_leaf && original.blob().is_some() && matches!(current.index, Entry::Intent(_)))
                || named.is_some_and(|n| n.index == current.index)
                || (finish && self.keep != Keep::Index && current.index == *target);
            let work_ok = if already_clean
                || (!finish && self.keep == Keep::Worktree)
                || (finish && current.work == Entry::Missing && self.missing_after_restore.contains(&path))
                || named == Some(&current)
            {
                true
            } else if current.work != *original {
                false
            } else if let (Some((_, oid)), Some(Leaf::File(raw))) = (original.blob(), &current.raw)
                && raw != oid
            {
                checkout_matches(repo, None, &path, oid, raw).await?
            } else {
                true
            };
            let type_collision = matches!(
                (&current.work, target),
                (Entry::Gitlink(_), Entry::Blob(_)) | (Entry::Blob(_), Entry::Gitlink(_))
            );
            let blocked = type_collision
                || (took_leaf && matches!(current.work, Entry::Gitlink(_)))
                || [target, &current.index, &current.work, original].contains(&&Entry::Blocked);
            if blocked || !index_ok || !work_ok {
                let side = match (index_ok, work_ok && !blocked) {
                    (false, false) => "index and working tree",
                    (false, true) => "index",
                    _ if took_leaf => "untracked",
                    _ => "working tree",
                };
                // A retry can use an exact match only for a tracked path in the stash.
                let tracked = current.index.blob().is_some()
                    && (*original != Entry::Missing || staged[&path] != Entry::Missing);
                let named = (!finish && !took_leaf && !blocked && tracked && saved.contains(&path))
                    .then_some(current);
                plan.differing.insert(path, Difference { side, named });
            } else if saved.contains(&path) {
                if current.work != *target
                    && !matches!(
                        (&current.work, target),
                        (Entry::Gitlink(_), _) | (_, Entry::Gitlink(_))
                    )
                {
                    if *target == Entry::Missing && (took_leaf || current.index == Entry::Missing) {
                        if let Some(leaf) = current.raw {
                            plan.remove.insert(path.clone(), leaf);
                        }
                    } else {
                        plan.restore.insert(path.clone(), current.raw);
                    }
                }
                if self.keep != Keep::Index && current.index != *target {
                    plan.unstage.insert(path, current.index);
                }
            }
        }
        Ok(plan)
    }
}

type Files = BTreeMap<RepoPath, Option<Leaf>>;

/// The files that a restore found edited, or staged anew, since the comparison.
type Edited = Arc<Mutex<BTreeSet<RepoPath>>>;

#[derive(Default)]
struct CleanupPaths {
    differing: BTreeMap<RepoPath, Difference>,
    restore: Files,
    unstage: Entries,
    remove: BTreeMap<RepoPath, Leaf>,
}

/// The directories above `path`, the outermost first.
pub(super) fn parents(path: &RepoPath) -> impl Iterator<Item = RepoPath> {
    let bytes = path.as_bytes();
    bytes
        .iter()
        .enumerate()
        .filter(|(_, b)| **b == b'/')
        .map(|(i, _)| RepoPath::from_bytes(&bytes[..i]))
}

pub(super) async fn names(repo: &RepoHandle, args: &[&str]) -> Result<BTreeSet<RepoPath>, CmdError> {
    Ok(nul_paths(&read_git_bytes(repo, args).await?)
        .into_iter()
        .map(RepoPath::from_bytes)
        .collect())
}

pub(super) async fn changed_paths(
    repo: &RepoHandle,
    revisions: &[&str],
) -> Result<BTreeSet<RepoPath>, CmdError> {
    let mut args = vec![
        "diff",
        "-z",
        "--name-only",
        "--no-renames",
        "--ignore-submodules=dirty",
    ];
    args.extend_from_slice(revisions);
    args.push("--");
    names(repo, &args).await
}

async fn listed(repo: &RepoHandle, stash: &str) -> Result<bool, CmdError> {
    let list = read_git(repo, &["stash", "list", "--format=%H"]).await?;
    Ok(list.lines().any(|oid| oid == stash))
}

/// File IDs survive in-place writes. Whole-second timestamps alone cannot
/// distinguish a same-length save made during the content checks.
fn reliable_stamp(stat: &Stat) -> bool {
    stat.has_exact_time()
        || stat.entry_time.is_some_and(|time| {
            time.duration_since(std::time::UNIX_EPOCH)
                .is_ok_and(|d| d.subsec_nanos() != 0)
        })
        || (stat.is_link() && stat.id.is_some())
}

/// A file can change while the write waits in the queue.
fn unedited(
    core: &AsyncCx,
    files: &Files,
    edited: &Edited,
) -> impl Fn(RepoHandle) -> BoxFuture<'static, CmdResult> + Send + Sync + 'static + use<> {
    let vfs = Arc::clone(&core.services().vfs);
    let files = Arc::new(files.clone());
    let edited = Arc::clone(edited);
    move |repo| {
        let (vfs, files, edited) = (Arc::clone(&vfs), Arc::clone(&files), Arc::clone(&edited));
        Box::pin(async move {
            let root = &repo.paths().worktree;
            let before = file_stats(&*vfs, root, files.keys()).await?;
            let mut found = BTreeSet::new();
            for ((path, version), stamp) in files.iter().zip(&before) {
                if stamp.is_some() != version.is_some()
                    || stamp.as_ref().is_some_and(|stat| !reliable_stamp(stat))
                    || !still_matches(&*vfs, &repo, path, version.as_ref()).await?
                {
                    found.insert(path.clone());
                }
            }
            // Report known edits before a later metadata error can mask them.
            none_edited(found, &edited)?;
            let mut found = BTreeSet::new();
            // An early file can be saved while the remaining files are being hashed.
            // Compare change times too, even if a save preserved the length and mtime.
            let now = file_stats(&*vfs, root, files.keys()).await?;
            for ((path, previous), current) in files.keys().zip(before).zip(now) {
                if !safety::same_stamp(previous.as_ref(), current.as_ref()) {
                    found.insert(path.clone());
                }
            }
            none_edited(found, &edited)
        })
    }
}

fn still_staged(
    files: &Entries,
    tree: &str,
    edited: &Edited,
) -> impl Fn(RepoHandle) -> BoxFuture<'static, CmdResult> + Send + Sync + 'static + use<> {
    let files = Arc::new(files.clone());
    let tree = tree.to_owned();
    let edited = Arc::clone(edited);
    move |repo| {
        let tree = tree.clone();
        let (files, edited) = (Arc::clone(&files), Arc::clone(&edited));
        Box::pin(async move {
            let now = staged_entries(&repo, &files, &tree).await?;
            let changed = files.iter().filter(|(path, was)| now.get(*path) != Some(*was));
            none_edited(changed.map(|(path, _)| path.clone()).collect(), &edited)
        })
    }
}

fn none_edited(found: BTreeSet<RepoPath>, edited: &Edited) -> CmdResult {
    if found.is_empty() {
        return Ok(());
    }
    let names: Vec<_> = found.iter().map(RepoPath::label).collect();
    let err = format!("Edited after the stash was saved: {}", names.join(", "));
    *edited.lock() = found;
    Err(CmdError::UserLiteral(err.into()))
}

/// Restoring a file could displace a directory at that path or a file above it.
async fn staged_entries(repo: &RepoHandle, expected: &Entries, tree: &str) -> Result<Entries, CmdError> {
    let mut entries: Entries = expected.keys().cloned().map(|p| (p, Entry::Missing)).collect();
    if entries.is_empty() {
        return Ok(entries);
    }
    let ancestors: BTreeSet<_> = entries.keys().flat_map(parents).collect();
    let mut args: Vec<OsString> = ["ls-files", "--stage", "-z", "--"].map(Into::into).into();
    let look = entries.keys().chain(&ancestors);
    if paths_fit(look.clone()) {
        args.extend(look.map(RepoPath::to_os_string));
    }
    let mut occupied = BTreeSet::new();
    for row in nul_paths(&read_git_bytes(repo, &args).await?) {
        let (path, staged) = index_entry(row)?;
        if let Some(entry) = entries.get_mut(&path) {
            *entry = staged;
        }
        for dir in parents(&path) {
            if let Some(entry) = entries.get_mut(&dir) {
                *entry = Entry::Blocked;
            }
        }
        if ancestors.contains(&path) {
            occupied.insert(path);
        }
    }
    let mut changes = None;
    for (path, entry) in &mut entries {
        if parents(path).any(|dir| occupied.contains(&dir)) {
            *entry = Entry::Blocked;
        } else if let Entry::Blob(blob) = entry
            && matches!(expected[path], Entry::Missing | Entry::Intent(_))
        {
            // Only intent entries appear in ls-files but not in the diff against the saved tree.
            if changes.is_none() {
                changes = Some(changed_paths(repo, &["--cached", "--ita-invisible-in-index", tree]).await?);
            }
            if changes.as_ref().is_some_and(|paths| !paths.contains(path)) {
                *entry = Entry::Intent(std::mem::take(blob));
            }
        }
    }
    Ok(entries)
}

/// Only stage zero is safe to restore. Higher stages belong to an unresolved conflict.
fn index_entry(row: &[u8]) -> Result<(RepoPath, Entry), CmdError> {
    let tab = row
        .iter()
        .position(|b| *b == b'\t')
        .ok_or_else(|| CmdError::user("Invalid git index entry"))?;
    let staged = match row[..tab].strip_suffix(b" 0") {
        Some(staged) => Entry::parse(staged)?,
        None => Entry::Blocked,
    };
    Ok((RepoPath::from_bytes(&row[tab + 1..]), staged))
}

async fn restore<'a>(
    core: &AsyncCx,
    repo: &RepoHandle,
    from: Option<&str>,
    side: &str,
    paths: impl Iterator<Item = &'a RepoPath>,
    agreed: Plan,
) -> Result<(), process_buffer::RunError> {
    let mut args = vec![
        "restore",
        "--no-recurse-submodules",
        side,
        "--pathspec-from-file=-",
        "--pathspec-file-nul",
    ];
    let source = from.map(|oid| format!("--source={oid}"));
    args.extend(source.as_deref());
    let inv =
        GitInvocation::new(Classes::INDEX | Classes::WORKTREE, args).input(Input::Bytes(path_input(paths)));
    let op = WriteOp::raw(inv).only_if(agreed.still(repo));
    process_buffer::run_with_cause(core, repo, GitRun::Write(op))
        .await
        .map(drop)
}

/// Keep the pathspecs on every request. The full tree can exceed Git's output capture limit.
fn ls_tree_args<'a>(tree: &'a str, paths: &'a [OsString]) -> impl Iterator<Item = Vec<&'a OsStr>> {
    path_batches(paths).map(move |batch| {
        // Custom %(path) output can C-quote tabs and newlines even with -z.
        let mut args = ["ls-tree", "-rtz", tree, "--"].map(OsStr::new).to_vec();
        args.extend(batch.iter().map(OsString::as_os_str));
        args
    })
}

pub(super) async fn entries(
    repo: &RepoHandle,
    tree: &str,
    paths: &BTreeSet<RepoPath>,
) -> Result<Entries, CmdError> {
    let mut result: Entries = paths.iter().cloned().map(|p| (p, Entry::Missing)).collect();
    let paths: Vec<_> = paths.iter().map(RepoPath::to_os_string).collect();
    for args in ls_tree_args(tree, &paths) {
        read_tree_entries(&read_git_bytes(repo, &args).await?, &mut result)?;
    }
    Ok(result)
}

fn read_tree_entries(out: &[u8], entries: &mut Entries) -> CmdResult {
    for row in nul_paths(out) {
        let tab = row
            .iter()
            .position(|b| *b == b'\t')
            .ok_or_else(|| CmdError::user("Invalid git tree entry"))?;
        if let Some(entry) = entries.get_mut(&RepoPath::from_bytes(&row[tab + 1..])) {
            *entry = Entry::parse(&row[..tab])?;
        }
    }
    Ok(())
}

/// Ask Git what a checkout would write at this path. A smudge filter or
/// line-ending conversion can change even a blob identical to the file on disk.
pub(super) async fn checkout_matches(
    repo: &RepoHandle,
    dir: Option<&OsStr>,
    path: &RepoPath,
    oid: &str,
    raw: &str,
) -> Result<bool, CmdError> {
    let mut at = OsString::from("--path=");
    at.push(path.to_os_string());
    let args = [
        OsStr::new("cat-file"),
        OsStr::new("--filters"),
        &at,
        OsStr::new(oid),
    ];
    let inv = GitInvocation::read(in_worktree(dir).chain(args));
    let out = repo
        .run(inv, CancelToken::detached())
        .await
        .and_then(|out| out.checked("cat-file"))
        .map_err(|err| CmdError::user(format!("{path}: {err}")))?;
    // A partial checkout cannot prove equality. Keep the path in the discard question.
    if out.truncated {
        return Ok(false);
    }
    matches_blob(repo, raw, out.stdout)
        .await
        .map_err(sections::git_error)
}

/// Compare present leaves without consulting the index stat cache or writing their contents to Git.
/// Keep the literal hashes for rechecking a restore, including any checkout conversion.
pub(super) async fn matching_on_disk(
    repo: &RepoHandle,
    vfs: &dyn Vfs,
    paths: &[RepoPath],
    entries: &IndexEntries,
) -> Result<BTreeMap<RepoPath, String>, CmdError> {
    let kinds = file_kinds(vfs, &repo.paths().worktree, paths.iter()).await?;
    let mut regular = Vec::new();
    let mut matching = BTreeMap::new();
    for path in paths {
        let [entry] = entries[path].as_slice() else {
            return Err(crate::safety::file_changed(path));
        };
        match (&kinds[path], entry.mode) {
            // With core.symlinks=false a checked-out link is a regular file containing its target.
            (Disk::File, 0o100644 | 0o100755 | 0o120000) => regular.push(path.clone()),
            (Disk::Link(target), 0o120000) => {
                let bytes = Bytes::copy_from_slice(target.as_os_str().as_encoded_bytes());
                if matches_blob(repo, &entry.oid, bytes)
                    .await
                    .map_err(sections::git_error)?
                {
                    matching.insert(path.clone(), entry.oid.clone());
                }
            }
            _ => {}
        }
    }
    let hashes = file_hashes(repo, None, &regular).await?;
    for (path, raw) in regular.into_iter().zip(hashes) {
        let entry = &entries[&path][0];
        if raw == entry.oid
            || (entry.mode != 0o120000 && checkout_matches(repo, None, &path, &entry.oid, &raw).await?)
        {
            matching.insert(path, raw);
        }
    }
    Ok(matching)
}

/// Missing files are normal in a partial checkout. A filter can hide edits even with a fresh index.
pub(super) async fn check_checkout(
    repo: &RepoHandle,
    vfs: &dyn Vfs,
    root: &Path,
    dir: &OsStr,
    index: &[u8],
) -> CmdResult {
    let mut files = Vec::new();
    for row in nul_paths(index) {
        let (path, entry) = index_entry(row)?;
        match entry.blob() {
            Some(("120000", _)) => {}
            Some((_, oid)) => files.push((path, oid.to_owned())),
            None if matches!(entry, Entry::Gitlink(_)) => {}
            None => return Err(CmdError::user("Invalid checkout index")),
        }
    }
    let stats = vfs
        .lstat_many_checked(files.iter().map(|(path, _)| path.under(root)).collect())
        .await
        .map_err(|err| CmdError::user(format!("Cannot check the checkout: {err}")))?;
    if stats.len() != files.len() {
        return Err(CmdError::user("Incomplete file listing"));
    }
    let mut paths = Vec::new();
    let mut expected = Vec::new();
    for ((path, oid), stat) in files.into_iter().zip(stats) {
        match stat {
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Ok(stat) if stat.kind == FileKind::File => {
                paths.push(path);
                expected.push(oid);
            }
            _ => {
                return Err(CmdError::UserLiteral(
                    format!("Cannot verify {}", path.label()).into(),
                ));
            }
        }
    }
    let hashes = file_hashes(repo, Some(dir), &paths).await?;
    for ((path, oid), raw) in paths.iter().zip(expected).zip(hashes) {
        if oid != raw && !checkout_matches(repo, Some(dir), path, &oid, &raw).await? {
            return Err(CmdError::UserLiteral(
                format!("{} is not from Git", path.label()).into(),
            ));
        }
    }
    Ok(())
}

/// Hash regular files verbatim. A symlink's Git blob already contains its literal target.
async fn raw_hashes(repo: &RepoHandle, entries: &Entries) -> Result<BTreeMap<RepoPath, Leaf>, CmdError> {
    let mut versions = BTreeMap::new();
    let mut paths = Vec::new();
    for (path, entry) in entries {
        if let Some(("120000", oid)) = entry.blob() {
            versions.insert(path.clone(), Leaf::Link(oid.to_owned()));
        } else if matches!(entry, Entry::Blob(_)) {
            paths.push(path.clone());
        }
    }
    let hashes = file_hashes(repo, None, &paths).await?;
    versions.extend(paths.into_iter().zip(hashes.into_iter().map(Leaf::File)));
    Ok(versions)
}

fn in_worktree(dir: Option<&OsStr>) -> impl Iterator<Item = &OsStr> {
    dir.into_iter().flat_map(|path| [OsStr::new("-C"), path])
}

/// The blob ids of the regular files in `paths`, in order, without clean filters or index shortcuts.
/// One batch keeps the bytes on the repository's host.
pub(super) async fn file_hashes(
    repo: &RepoHandle,
    dir: Option<&OsStr>,
    paths: &[RepoPath],
) -> Result<Vec<String>, CmdError> {
    let args = ["hash-object", "--no-filters", "--stdin-paths"];
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut input = Vec::new();
    for path in paths {
        // --stdin-paths accepts one C-quoted path per line, including paths containing newlines.
        input.push(b'"');
        for &b in path.as_bytes() {
            match b {
                b'"' | b'\\' => input.extend([b'\\', b]),
                b'\n' => input.extend(b"\\n"),
                b'\r' => input.extend(b"\\r"),
                _ => input.push(b),
            }
        }
        input.extend(b"\"\n");
    }
    let inv = GitInvocation::read(in_worktree(dir).chain(args.iter().map(OsStr::new)))
        .input(Input::Bytes(input.into()));
    let out = repo
        .run(inv, CancelToken::detached())
        .await
        .and_then(|out| out.complete_stdout("hash-object"))
        .map_err(sections::git_error)?;
    let hashes = std::str::from_utf8(&out).map_err(|_| CmdError::user("Invalid git blob hash"))?;
    if hashes.lines().count() != paths.len() || !hashes.lines().all(crate::revision::is_full_oid) {
        return Err(CmdError::user("Incomplete git hash listing"));
    }
    Ok(hashes.lines().map(str::to_owned).collect())
}

/// Git hashes these leaves in an isolated index, with the same filters, symlink handling and mode
/// rules it used to make the stash. Seeding only the modes/blobs leaves no cached stat data to trust.
async fn working_entries(core: &AsyncCx, repo: &RepoHandle, saved: &Entries) -> Result<Entries, CmdError> {
    let mut versions = Entries::new();
    let mut leaves = BTreeSet::new();
    let kinds = file_kinds(core.services().vfs.as_ref(), &repo.paths().worktree, saved.keys()).await?;
    for path in saved.keys() {
        let state = match kinds[path] {
            Disk::Missing => Entry::Missing,
            Disk::File | Disk::Link(_) => {
                leaves.insert(path.clone());
                Entry::Missing
            }
            Disk::Dir if matches!(saved[path], Entry::Gitlink(_)) => {
                leaves.insert(path.clone());
                Entry::Missing
            }
            _ => Entry::Blocked,
        };
        versions.insert(path.clone(), state);
    }
    if leaves.is_empty() {
        return Ok(versions);
    }
    let temp = TempIndex::new(repo);
    let result = async {
        let mut seed = Vec::new();
        for path in &leaves {
            if let Entry::Blob(entry) | Entry::Gitlink(entry) = &saved[path] {
                seed.extend(entry.as_bytes());
                seed.push(b'\t');
                seed.extend(path.as_bytes());
                seed.push(0);
            }
        }
        if !seed.is_empty() {
            plumb(
                repo,
                Some(&temp.path),
                &["update-index", "-z", "--index-info"],
                Some(seed.into()),
            )
            .await?;
        }
        plumb(
            repo,
            Some(&temp.path),
            &["update-index", "--add", "--remove", "-z", "--stdin"],
            Some(path_input(leaves.iter())),
        )
        .await?;
        let rows = plumb(repo, Some(&temp.path), &["ls-files", "--stage", "-z"], None).await?;
        for row in nul_paths(&rows) {
            let (path, entry) = index_entry(row)?;
            if let Some(version) = versions.get_mut(&path) {
                *version = entry;
            }
        }
        Ok(versions)
    }
    .await;
    temp.remove(&*core.services().vfs).await;
    result
}

enum Disk {
    Missing,
    File,
    Link(PathBuf),
    Dir,
    Blocked,
}

/// A parent replaced by a symlink blocks the restore even if the old path still resolves.
async fn file_kinds<'a>(
    vfs: &dyn Vfs,
    root: &Path,
    paths: impl Iterator<Item = &'a RepoPath>,
) -> Result<BTreeMap<RepoPath, Disk>, CmdError> {
    let paths: BTreeSet<_> = paths
        .flat_map(|p| parents(p).chain(std::iter::once(p.clone())))
        .collect();
    let found = vfs
        .lstat_many(paths.iter().map(|p| p.under(root)).collect())
        .await;
    if found.len() != paths.len() {
        return Err(CmdError::user("Incomplete file listing"));
    }
    let mut kinds = BTreeMap::new();
    for (path, entry) in paths.into_iter().zip(found) {
        let kind = if parents(&path).any(|p| !matches!(kinds[&p], Disk::Missing | Disk::Dir)) {
            Disk::Blocked
        } else if let Some(entry) = entry {
            match entry.stat.kind {
                FileKind::File => Disk::File,
                FileKind::Dir => Disk::Dir,
                FileKind::Symlink => entry.link_target.map_or(Disk::Blocked, Disk::Link),
                FileKind::Other => Disk::Blocked,
            }
        } else {
            // lstat_many also returns None on I/O errors. Only an absent path counts as missing.
            match vfs.stat(&path.under(root)).await {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Disk::Missing,
                Err(e) => return Err(CmdError::user(format!("{path}: {e}"))),
                Ok(_) => return Err(CmdError::user(format!("Could not verify the type of {path}"))),
            }
        };
        kinds.insert(path, kind);
    }
    Ok(kinds)
}

/// Check literal content and type without running a filter that could change another path.
async fn still_matches(
    vfs: &dyn Vfs,
    repo: &RepoHandle,
    path: &RepoPath,
    version: Option<&Leaf>,
) -> Result<bool, CmdError> {
    let root = &repo.paths().worktree;
    let kinds = file_kinds(vfs, root, std::iter::once(path)).await?;
    let (oid, bytes) = match (version, &kinds[path]) {
        (None, Disk::Missing) => return Ok(true),
        (Some(Leaf::File(oid)), Disk::File) => {
            let bytes = vfs
                .read(&path.under(root))
                .await
                .map_err(|e| CmdError::user(format!("{path}: {e}")))?;
            (oid, bytes)
        }
        (Some(Leaf::Link(oid)), Disk::Link(target)) => {
            (oid, Bytes::copy_from_slice(target.as_os_str().as_encoded_bytes()))
        }
        _ => return Ok(false),
    };
    matches_blob(repo, oid, bytes).await.map_err(sections::git_error)
}

async fn remove_leaves(
    core: &AsyncCx,
    repo: &RepoHandle,
    leaves: BTreeMap<RepoPath, Leaf>,
    differing: &mut BTreeMap<RepoPath, Difference>,
) -> CmdResult {
    let vfs = core.services().vfs.as_ref();
    let root = &repo.paths().worktree;
    let mut dirs = BTreeSet::new();
    for (path, version) in leaves {
        if !still_matches(vfs, repo, &path, Some(&version)).await? {
            differing.insert(path, Difference::changed("working tree"));
            continue;
        }
        vfs.remove_file(&path.under(root))
            .await
            .map_err(|e| CmdError::user(format!("{path}: {e}")))?;
        dirs.extend(parents(&path));
    }
    let kinds = file_kinds(vfs, root, dirs.iter()).await?;
    for dir in dirs.into_iter().rev() {
        if matches!(kinds[&dir], Disk::Dir)
            && let Err(e) = vfs.remove_empty_dir(&dir.under(root)).await
            && !matches!(
                e.kind(),
                io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            )
        {
            return Err(CmdError::user(format!("{dir}: {e}")));
        }
    }
    Ok(())
}

fn reverse_args(option: Option<&'static str>) -> Vec<&'static str> {
    let mut args = vec![
        "-c",
        "apply.ignoreWhitespace=false",
        "apply",
        "--reverse",
        "--whitespace=nowarn",
        "-p0",
    ];
    args.extend(option);
    args.push("-");
    args
}

/// The index patch uses the saved line numbers. On disk, later edits can move a hunk
/// past another copy of its context, so Git's nearest match need not be the right one.
async fn staged_patches(
    core: &AsyncCx,
    repo: &RepoHandle,
    head: &str,
    index: &str,
) -> Result<(Bytes, Bytes), CmdError> {
    let args = [
        "diff",
        "--binary",
        "--no-textconv",
        "--no-ext-diff",
        "--no-prefix",
        head,
        index,
        "--",
    ];
    let whole = read_git_bytes(repo, &args).await?;
    let raw = whole.clone();
    let cpu = &core.services().cpu;
    let staged = cpu
        .run(Prio::Interactive, CancelToken::detached(), move |_| {
            diff::parse(&raw)
        })
        .await?;
    let mut later = positions::later(core, repo, index, &staged).await?;
    // A stale stat entry alone does not change the file.
    later.files.retain(|f| {
        !f.hunks.is_empty() || f.modes_text().is_some() || f.binary || f.status != FileStatus::Modified
    });
    if later.is_empty() {
        return Ok((whole.clone(), whole));
    }
    let work = cpu
        .run(Prio::Interactive, CancelToken::detached(), move |_| {
            let patches = PatchBuilder::new(&staged).undoing_below(&later);
            let mut work = Vec::new();
            for (i, file) in staged.files.iter().enumerate() {
                if later.file(&file.path).is_none() {
                    work.extend_from_slice(file.raw());
                } else if file.binary || file.status == FileStatus::New {
                    return Err(PatchError::Overlap(file.path.clone()));
                } else {
                    work.extend_from_slice(&patches.files(&[i])?);
                }
            }
            Ok(Bytes::from(work))
        })
        .await?
        .map_err(|err| CmdError::user(err.to_string()))?;
    Ok((whole, work))
}

/// Pin the affected working files before computing coordinates. The message
/// prompt and a wait for the write lane can both outlive the initial check.
pub(super) async fn check_staged(
    core: &AsyncCx,
    repo: &RepoHandle,
    plan: Plan,
    index: &str,
) -> Result<Plan, CmdError> {
    let paths = changed_paths(repo, &[plan.tip()?, index]).await?;
    let plan = plan.staged_changes(core, repo, paths, index).await?;
    let (_, work) = staged_patches(core, repo, plan.tip()?, index).await?;
    plumb(repo, None, &reverse_args(Some("--check")), Some(work.clone())).await?;
    Ok(plan.also(move |repo| {
        let work = work.clone();
        Box::pin(async move {
            plumb(&repo, None, &reverse_args(Some("--check")), Some(work)).await?;
            Ok(())
        })
    }))
}

async fn reverse_staged(
    core: &AsyncCx,
    repo: &RepoHandle,
    head: &str,
    index: &str,
    staged: &Entries,
    agreed: Plan,
) -> CmdResult {
    let vfs = Arc::clone(&core.services().vfs);
    let stamps = safety::stamps(&*vfs, repo, staged.keys().cloned().collect()).await?;
    let (whole, work) = staged_patches(core, repo, head, index).await?;
    let agreed = agreed.also(still_staged(staged, index, &Edited::default()));
    // A file that cannot be cleaned must leave its staged version in the index.
    let files = agreed.clone().worktree(vfs, stamps);
    for (option, patch, plan) in [(None, work, files), (Some("--cached"), whole, agreed)] {
        let inv = GitInvocation::new(Classes::INDEX | Classes::WORKTREE, reverse_args(option))
            .input(Input::Bytes(patch));
        let op = WriteOp::raw(inv).only_if(plan.still(repo));
        process_buffer::run(core, repo, GitRun::Write(op)).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ned_platform::fs::FileId;

    #[test]
    fn a_long_path_list_never_requests_the_whole_tree() {
        let paths: Vec<OsString> = (0..200).map(|n| format!("src/{n:070}.txt").into()).collect();
        let batches: Vec<_> = ls_tree_args("HEAD", &paths).collect();
        assert!(batches.len() > 1);
        assert!(batches.iter().all(|args| args.len() > 4 && args[3] == "--"));
        assert!(
            batches
                .iter()
                .flat_map(|args| &args[4..])
                .copied()
                .eq(paths.iter().map(OsString::as_os_str))
        );
        assert!(ls_tree_args("HEAD", &[]).next().is_none());
    }

    #[test]
    fn tree_and_index_preserve_raw_names_and_agree_on_blob_identity() {
        let oid = "a".repeat(40);
        let (path, staged) = index_entry(format!("100755 {oid} 0\ta\tb\nc").as_bytes()).unwrap();
        let mut entries = Entries::from([(path.clone(), Entry::Missing)]);
        let row = format!("100755 blob {oid}\ta\tb\nc\0");
        read_tree_entries(row.as_bytes(), &mut entries).unwrap();
        assert_eq!(entries[&path].blob(), Some(("100755", oid.as_str())));
        assert!(entries[&path] == staged);
    }

    #[test]
    fn whole_second_stamps_cannot_protect_in_place_saves() {
        let time = std::time::UNIX_EPOCH + Duration::from_secs(600);
        let mut file = Stat {
            kind: FileKind::File,
            mtime: Some(time),
            ..Stat::default()
        };
        assert!(!reliable_stamp(&file));
        file.id = Some(FileId { dev: 1, ino: 2 });
        assert!(!reliable_stamp(&file));
        // One tick of SystemTime on Windows.
        let precise = time + Duration::from_nanos(100);
        file.mtime = Some(precise);
        assert!(reliable_stamp(&file));
        file.mtime = Some(time);
        file.entry_time = Some(time + Duration::from_secs(1));
        assert!(!reliable_stamp(&file));
        file.entry_time = Some(precise);
        assert!(reliable_stamp(&file));
    }
}
