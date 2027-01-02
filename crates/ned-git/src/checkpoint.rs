// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Checkpoint the worktree through a temporary index. Copying the real index lets `add -A`
//! reuse its stat cache without touching staged changes. Checkpoints use ned's identity
//! so a missing `user.email` cannot block a turn.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ned_base::{CancelToken, Prio};
use ned_platform::fs::{EntryId, LocalVfs, Vfs};
use ned_proc::{ExitInfo, ExitStatus};
use tokio::runtime::Handle;
use tokio_util::bytes::Bytes;

use crate::blobs::Entry;
use crate::cli::{GitOutput, Input, Invocation};
use crate::error::GitError;
use crate::ops::{ApplyArgs, DiffQuery, WriteOp, WriteOutcome, path_input};
use crate::parse::diff::{DiffSet, FileStatus};
use crate::parse::quoted_path::RepoPath;
use crate::repo::class::Classes;
use crate::repo::{CheckpointLane, RepoHandle};

/// Keep the newest `keep` per session and every checkpoint younger than `max_age`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Retention {
    /// At least the newest ref survives to prevent reuse of checkpoint numbers.
    pub keep: usize,
    pub max_age: Duration,
}

pub const RETENTION: Retention = Retention {
    keep: 20,
    max_age: Duration::from_secs(7 * 24 * 60 * 60),
};

pub const NAMESPACE: &str = "refs/ned/checkpoints";

pub const USER_SESSION: &str = "user";

pub const SUBJECT_PREFIX: &str = "ned checkpoint: ";

pub const LABEL_MAX: usize = 72;

/// Escaped session IDs must fit in a single filename.
const SESSION_COMPONENT_MAX: usize = 255;

const IDENTITY: (&str, &str) = ("ned", "ned@localhost");

const REF_FORMAT: &str = "--format=%(refname)%00%(objectname)%00%(tree)%00%(creatordate:unix)%00%(subject)%00%(trailers:key=Ned-Agent,valueonly,separator=%20)%00%(trailers:key=Ned-Nanoseconds,valueonly,separator=%20)%00%(trailers:key=Ned-Ignored,valueonly,separator=%20)";

/// Worktrees share the ref namespace, so each checkpoint ref includes its worktree.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CheckpointRef {
    pub worktree: Arc<str>,
    /// The agent session's id (its native id when it has one), unescaped.
    pub session: Arc<str>,
    pub n: u32,
}

impl CheckpointRef {
    pub fn refname(&self) -> String {
        let session = session_component(&self.session);
        format!("{NAMESPACE}/{}/{session}/{}", self.worktree, self.n)
    }

    pub fn session_label(&self) -> String {
        self.session
            .chars()
            .map(|c| if c.is_control() { '_' } else { c })
            .collect()
    }

    pub fn parse(refname: &str) -> Option<CheckpointRef> {
        let rest = refname.strip_prefix(NAMESPACE)?.strip_prefix('/')?;
        let mut parts = rest.split('/');
        let (worktree, session, n) = (parts.next()?, parts.next()?, parts.next()?);
        if parts.next().is_some() || worktree.is_empty() {
            return None;
        }
        Some(CheckpointRef {
            worktree: Arc::from(worktree),
            session: Arc::from(session_of_component(session)?),
            n: n.parse().ok()?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checkpoint {
    pub at: CheckpointRef,
    pub commit: Arc<str>,
    /// The display name of the session when the checkpoint was taken.
    pub owner: Option<Arc<str>>,
    pub label: Arc<str>,
    pub created: SystemTime,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Listed {
    checkpoint: Checkpoint,
    tree: Arc<str>,
    ignored: Option<Arc<str>>,
}

#[derive(Default)]
struct Membership {
    added: Vec<RepoPath>,
    removed: Vec<RepoPath>,
    changed: HashSet<RepoPath>,
}

impl Membership {
    fn parse(raw: &[u8]) -> Result<Self, GitError> {
        let files = crate::diff_model::name_status(raw);
        // With rename detection disabled every record is a status and one path.
        // A partial list could expose an ignored file to a reverse patch.
        if memchr::memchr_iter(0, raw).count() != 2 * files.len() {
            return Err(GitError::parse("diff-tree", "incomplete file entry"));
        }
        let mut changes = Self::default();
        for file in files {
            changes.changed.insert(file.path.clone());
            match file.status {
                FileStatus::New => changes.added.push(file.path),
                // A path-limited restore can leave the rule in place. Its undo
                // checkpoint still contains the hidden file, so verify deletions.
                FileStatus::Deleted => changes.removed.push(file.path),
                _ => {}
            }
        }
        Ok(changes)
    }
}

fn worktree_changed() -> GitError {
    GitError::Changed("The worktree changed. Refresh the review first".into())
}

fn digest(bytes: &[u8]) -> Result<String, GitError> {
    gix::objs::compute_hash(gix::hash::Kind::Sha1, gix::objs::Kind::Blob, bytes)
        .map(|id| id.to_string())
        .map_err(GitError::repository)
}

struct Ignored {
    id: String,
    names: String,
}

#[derive(Default)]
struct Protection {
    hidden: Vec<(RepoPath, Option<Entry>)>,
    uncertain: HashSet<RepoPath>,
}

impl Ignored {
    // ctime changes on rename. An inode without a birth stamp is only a possible match.
    fn identity(entry: Option<&EntryId>) -> Result<String, GitError> {
        let Some(id) = entry.and_then(|e| e.listed_identity().0) else {
            return Ok("@?".into());
        };
        let birth = entry.and_then(EntryId::birth_stamp);
        let mark = if birth.is_some() { "@" } else { "@?" };
        let key = format!("{}:{}:{}", id.dev, id.ino, birth.unwrap_or_default());
        Ok(format!("{mark}{}", digest(key.as_bytes())?))
    }

    fn files(out: &GitOutput) -> impl Iterator<Item = RepoPath> + '_ {
        out.stdout
            .split(|&b| b == 0)
            .filter(|p| !p.is_empty() && !p.ends_with(b"/"))
            .map(RepoPath::from_bytes)
    }

    fn capture(out: &GitOutput, entries: Vec<std::io::Result<EntryId>>) -> Result<Self, GitError> {
        // Git can skip unreadable directories with just a warning.
        let mut names = String::new();
        if !out.truncated && out.stderr.is_empty() {
            names.push_str("v1");
            let mut entries = entries.iter();
            for path in out.stdout.split(|&b| b == 0).filter(|p| !p.is_empty()) {
                let _ = write!(names, " {}", digest(path)?);
                if !path.ends_with(b"/") {
                    let id = Self::identity(entries.next().and_then(|e| e.as_ref().ok()))?;
                    let _ = write!(names, " {id}");
                } else {
                    names.push_str(" @/");
                }
            }
        } else {
            names.push_str("unknown");
        }
        Ok(Self {
            id: digest(names.as_bytes())?,
            names,
        })
    }

    /// Each identity follows the digest of its original name. An ignored link
    /// still at that name is not evidence that another name moved.
    fn read<'a>(
        body: &'a str,
        mut ids: HashMap<Arc<str>, u32>,
        present: &HashMap<String, String>,
    ) -> Result<Option<HashMap<&'a str, u32>>, GitError> {
        let mut names = HashMap::new();
        for line in body.lines().filter(|s| !s.is_empty()) {
            let mut fields = line.split_ascii_whitespace().peekable();
            let Some(n) = ids.remove(digest(line.as_bytes())?.as_str()) else {
                return Ok(None);
            };
            if fields.next() != Some("v1") {
                return Ok(None);
            }
            while let Some(name) = fields.next() {
                let id = fields.next_if(|s| s.starts_with('@')).unwrap_or("@?");
                let gone = present.get(name).is_none_or(|now| id != "@?" && now != id);
                let moved = (id != "@/" && gone).then_some(id);
                for key in [Some(name), moved].into_iter().flatten() {
                    let first = names.entry(key).or_insert(n);
                    *first = n.min(*first);
                }
            }
        }
        Ok(ids.is_empty().then_some(names))
    }

    fn first_seen(names: &HashMap<&str, u32>, path: &RepoPath) -> Result<Option<u32>, GitError> {
        let bytes = path.as_bytes();
        let mut end = 0;
        let mut first = None;
        for part in bytes.split_inclusive(|&b| b == b'/') {
            end += part.len();
            if let Some(&n) = names.get(digest(&bytes[..end])?.as_str()) {
                first = Some(first.map_or(n, |old| n.min(old)));
            }
        }
        Ok(first)
    }
}

/// Refresh exactly these paths, even if Git now ignores them. Unlike a recursive
/// add, update-index never imports the children of a replacement directory.
fn update_paths(paths: &[RepoPath]) -> Invocation {
    Invocation::new(
        Classes::INDEX,
        ["update-index", "--add", "--remove", "-z", "--stdin"],
    )
    .input(Input::Bytes(path_input(paths.iter())))
}

/// A review compares the worktree using the membership of its original checkpoint.
/// A restore must also save the current contents of files that just became ignored.
#[derive(Clone, Copy)]
pub enum Capture<'a> {
    Turn,
    Reviewed { base: &'a str, expected: &'a str },
    BeforeRestore { base: &'a str },
}

struct CommitSpec<'a> {
    owner: Option<&'a str>,
    tree: &'a str,
    parent: Option<&'a str>,
    label: &'a str,
    at: &'a CheckpointRef,
    created: SystemTime,
    ignored: &'a Ignored,
}

#[derive(Clone)]
pub struct Checkpoints {
    repo: RepoHandle,
}

impl RepoHandle {
    pub fn checkpoints(&self) -> Checkpoints {
        Checkpoints { repo: self.clone() }
    }
}

impl Checkpoints {
    pub fn repo(&self) -> &RepoHandle {
        &self.repo
    }

    pub fn worktree_name(&self) -> Arc<str> {
        worktree_name(&self.repo.paths().worktree)
    }

    pub fn reference(&self, session: &str, n: u32) -> CheckpointRef {
        CheckpointRef {
            worktree: self.worktree_name(),
            session: Arc::from(session),
            n,
        }
    }

    pub async fn create(
        &self,
        session: &str,
        label: &str,
        cancel: CancelToken,
    ) -> Result<Checkpoint, GitError> {
        self.create_named(session, None, label, cancel).await
    }

    /// Reuse the newest checkpoint only if both visible and ignored membership agree.
    pub async fn create_named(
        &self,
        session: &str,
        owner: Option<&str>,
        label: &str,
        cancel: CancelToken,
    ) -> Result<Checkpoint, GitError> {
        self.create_matching(session, owner, label, Capture::Turn, cancel)
            .await
    }

    /// Check the reviewed tree before publishing the worktree under its current rules.
    pub async fn create_matching(
        &self,
        session: &str,
        owner: Option<&str>,
        label: &str,
        capture: Capture<'_>,
        cancel: CancelToken,
    ) -> Result<Checkpoint, GitError> {
        let owner = owner
            .and_then(|s| s.lines().next())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if session_component(session).len() > SESSION_COMPONENT_MAX {
            return Err(session_too_long());
        }
        let lane = self.lane(&cancel).await?;
        let base = self.reference(session, 0);
        let (index, listed, parent) = tokio::join!(
            self.worktree_index(&lane, &[], cancel.clone()),
            self.listed(Some(session), cancel.clone()),
            self.head(cancel.clone()),
        );
        let (index, mut listed, parent) = (index?, listed?, parent?);
        let (tree, ignored) = tokio::join!(
            write_tree(&lane, &index, cancel.clone()),
            self.ignored(&lane, &index, cancel.clone()),
        );
        index.remove().await;
        let (mut tree, ignored) = (tree?, ignored?);
        match capture {
            Capture::Turn => {}
            Capture::Reviewed { base, expected } => {
                let (compared, _) = self
                    .comparison_tree(&lane, session, base, &tree, cancel.clone())
                    .await?;
                if expected != &*compared {
                    return Err(worktree_changed());
                }
            }
            Capture::BeforeRestore { base } => {
                let missing = self
                    .membership_changes(base, &tree, cancel.clone())
                    .await?
                    .removed;
                tree = self
                    .adjust_tree(&lane, &tree, &[], &missing, cancel.clone())
                    .await?;
            }
        }
        listed.sort_by_key(|l| std::cmp::Reverse(l.checkpoint.at.n));
        if let Some(newest) = listed
            .first()
            .filter(|l| l.tree == tree && l.ignored.as_deref() == Some(ignored.id.as_str()))
        {
            cancel.check()?;
            return Ok(newest.checkpoint.clone());
        }
        // Offline reviews can continue after the live session and its display name are gone.
        let owner = owner.or_else(|| listed.iter().find_map(|entry| entry.checkpoint.owner.as_deref()));
        let label = abbreviate(label);
        let created = SystemTime::now();
        let spec = CommitSpec {
            owner,
            tree: &tree,
            parent: parent.as_deref(),
            label: &label,
            at: &base,
            created,
            ignored: &ignored,
        };
        let commit = self.commit_tree(&lane, &spec, cancel.clone()).await?;
        let mut n = listed.first().map_or(1, |l| l.checkpoint.at.n.saturating_add(1));
        // Another instance can claim the same number. Create each ref without overwriting it.
        for _ in 0..3 {
            let at = CheckpointRef { n, ..base.clone() };
            let inv = Invocation::new(
                Classes::REFS,
                ["update-ref", "-m", "ned checkpoint", &at.refname(), &commit, ""],
            );
            // Once update-ref starts, wait for its result even if the caller stops the snapshot.
            cancel.check()?;
            let out = lane
                .run(inv, &lane_index(&self.repo), CancelToken::detached())
                .await?;
            if out.success() {
                return Ok(Checkpoint {
                    owner: owner.map(Arc::from),
                    at,
                    commit: Arc::from(commit.as_str()),
                    label: Arc::from(label.as_str()),
                    created,
                });
            }
            // A lock file can also "exist". Only skip a number taken by another checkpoint.
            if !String::from_utf8_lossy(&out.stderr).contains("exists")
                || self.commit_of(&at, cancel.clone()).await.is_err()
            {
                cancel.check()?;
                out.checked("update-ref")?;
            }
            n = n.saturating_add(1);
        }
        Err(GitError::parse(
            "update-ref",
            "another process keeps taking the checkpoint's number",
        ))
    }

    /// Newest first. `None` includes all sessions.
    pub async fn list(&self, session: Option<&str>) -> Result<Vec<Checkpoint>, GitError> {
        let mut listed: Vec<Checkpoint> = self
            .listed(session, CancelToken::detached())
            .await?
            .into_iter()
            .map(|l| l.checkpoint)
            .collect();
        listed.sort_by(|a, b| b.created.cmp(&a.created).then(b.at.n.cmp(&a.at.n)));
        Ok(listed)
    }

    pub async fn diff_since(&self, at: &CheckpointRef, cancel: CancelToken) -> Result<DiffSet, GitError> {
        self.diff_paths(at, &[], cancel).await
    }

    /// An empty `paths` includes every file.
    pub async fn diff_paths(
        &self,
        at: &CheckpointRef,
        paths: &[PathBuf],
        cancel: CancelToken,
    ) -> Result<DiffSet, GitError> {
        let (diff, _, _) = self.snapshot_trees(at, paths, cancel.clone()).await?;
        diff.read(&self.repo, cancel).await
    }

    /// Pin the checkpoint commit and worktree tree for applying the diff in either direction.
    pub async fn snapshot_diff(
        &self,
        at: &CheckpointRef,
        paths: &[PathBuf],
        cancel: CancelToken,
    ) -> Result<(DiffQuery, Arc<str>, Arc<str>), GitError> {
        let (diff, commit, tree) = self.snapshot_trees(at, paths, cancel).await?;
        Ok((diff.into_query(), commit, tree))
    }

    /// After add -A, names still outside the private index were not captured.
    /// Do not apply excludes again. An ignored directory protects its whole
    /// subtree without enumerating a build tree or storing private names.
    async fn ignored(
        &self,
        lane: &CheckpointLane,
        index: &TempIndex,
        cancel: CancelToken,
    ) -> Result<Ignored, GitError> {
        let inv = Invocation::read([
            "ls-files",
            "-z",
            "--others",
            "--directory",
            "--no-empty-directory",
        ]);
        let out = lane
            .run(inv, index.path(), cancel.clone())
            .await?
            .checked("ls-files")?;
        let entries = self.entry_ids(Ignored::files(&out)).await;
        self.repo
            .ctx()
            .core
            .cpu
            .run(Prio::Interactive, cancel, move |_| {
                Ignored::capture(&out, entries)
            })
            .await
            .map_err(|_| GitError::Cancelled)?
    }

    async fn entry_ids(&self, paths: impl Iterator<Item = RepoPath>) -> Vec<std::io::Result<EntryId>> {
        let root = &self.repo.paths().worktree;
        let files: Vec<_> = paths.map(|p| p.under(root)).collect();
        if files.is_empty() {
            return Vec::new();
        }
        let vfs: Arc<dyn Vfs> = if crate::remote::is_remote(root) {
            let Some(hosts) = ned_platform::remote::hosts() else {
                return Vec::new();
            };
            hosts
        } else {
            Arc::new(LocalVfs::new(self.repo.ctx().core.cpu.clone()))
        };
        vfs.entry_ids(files).await.unwrap_or_default()
    }

    /// Filter before rename detection, streaming or path limits. An untracked
    /// file missing from the new tree may have been edited and then ignored.
    async fn comparison_tree(
        &self,
        lane: &CheckpointLane,
        session: &str,
        base: &str,
        tree: &Arc<str>,
        cancel: CancelToken,
    ) -> Result<(Arc<str>, HashSet<RepoPath>), GitError> {
        let changes = self.membership_changes(base, tree, cancel.clone()).await?;
        let protect = self
            .protected_additions(session, base, tree, changes.added, cancel.clone())
            .await?;
        let tree = self
            .adjust_tree(lane, tree, &protect.hidden, &changes.removed, cancel)
            .await?;
        Ok((tree, protect.uncertain))
    }

    /// The undo checkpoint already includes the current contents of newly
    /// ignored files. Read those contents from the pinned tree.
    pub async fn restore_diff(
        &self,
        session: &str,
        base: &str,
        saved: &str,
        paths: &[PathBuf],
        cancel: CancelToken,
    ) -> Result<DiffSet, GitError> {
        let changes = self.membership_changes(base, saved, cancel.clone()).await?;
        let mut protect = self
            .protected_additions(session, base, saved, changes.added, cancel.clone())
            .await?;
        protect
            .hidden
            .extend(protect.uncertain.into_iter().map(|p| (p, None)));
        let tree = self.tree_with(saved, &protect.hidden, cancel.clone()).await?;
        self.diff_to(base, &tree, paths, cancel).await
    }

    async fn membership_changes(
        &self,
        old: &str,
        new: &str,
        cancel: CancelToken,
    ) -> Result<Membership, GitError> {
        let inv = Invocation::read([
            "diff-tree",
            "-r",
            "-z",
            "--name-status",
            "--no-renames",
            "--no-commit-id",
            old,
            new,
        ]);
        let raw = self
            .repo
            .run(inv, cancel.clone())
            .await?
            .complete_stdout("diff-tree")?;
        self.repo
            .ctx()
            .core
            .cpu
            .run(Prio::Interactive, cancel, move |_| Membership::parse(&raw))
            .await
            .map_err(|_| GitError::Cancelled)?
    }

    /// Protect files first seen while ignored, including children of collapsed directories.
    async fn protected_additions(
        &self,
        session: &str,
        base: &str,
        tree: &str,
        added: Vec<RepoPath>,
        cancel: CancelToken,
    ) -> Result<Protection, GitError> {
        if added.is_empty() {
            return Ok(Protection::default());
        }
        let mut listed = self.listed(Some(session), cancel.clone()).await?;
        listed.sort_by_key(|l| std::cmp::Reverse(l.checkpoint.at.n));
        let first = listed
            .iter()
            .find(|l| &*l.checkpoint.commit == base)
            .ok_or_else(worktree_changed)?
            .checkpoint
            .at
            .n;
        // A gap prevents removal, but additions must still appear in the review.
        let mut ids = HashMap::new();
        let mut commits = String::new();
        listed.retain(|l| l.checkpoint.at.n >= first);
        let mut incomplete = listed[0].checkpoint.at.n - first != (listed.len() - 1) as u32;
        for item in &listed {
            let n = item.checkpoint.at.n;
            let Some(id) = &item.ignored else {
                incomplete = true;
                continue;
            };
            if ids.insert(Arc::clone(id), n).is_none() {
                let _ = writeln!(commits, "{}", item.checkpoint.commit);
            }
        }
        let unknown = |paths: Vec<RepoPath>| Protection {
            uncertain: paths.into_iter().collect(),
            ..Protection::default()
        };
        if ids.is_empty() {
            return Ok(unknown(added));
        }
        if !incomplete && ids.len() == 1 && ids.contains_key(digest(b"v1")?.as_str()) {
            return Ok(Protection::default());
        }
        let inv = Invocation::read([
            "log",
            "--no-walk",
            "--no-patch",
            "--format=%(trailers:key=Ned-Paths,valueonly,separator=%20)",
            "--stdin",
        ])
        .input(Input::Bytes(commits.into()));
        let ignored = Invocation::read([
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "--no-empty-directory",
        ]);
        let (out, now) = tokio::join!(
            self.repo.run(inv, cancel.clone()),
            self.repo.run(ignored, cancel.clone())
        );
        let (out, now) = (out?.checked("log")?, now?.checked("ls-files")?);
        if out.truncated || now.truncated || !now.stderr.is_empty() {
            return Ok(unknown(added));
        }
        let entries = self
            .entry_ids(added.iter().cloned().chain(Ignored::files(&now)))
            .await;
        let (mut hidden, mut uncertain) = self
            .repo
            .ctx()
            .core
            .cpu
            .run(Prio::Interactive, cancel.clone(), move |_| {
                let body = String::from_utf8_lossy(&out.stdout);
                let mut present = HashMap::new();
                for (i, path) in added.iter().cloned().chain(Ignored::files(&now)).enumerate() {
                    let id = Ignored::identity(entries.get(i).and_then(|e| e.as_ref().ok()))?;
                    present.insert(digest(path.as_bytes())?, id);
                }
                let Some(names) = Ignored::read(&body, ids, &present)? else {
                    return Ok((HashMap::new(), unknown(added).uncertain));
                };
                let mut hidden = HashMap::new();
                let mut uncertain = HashSet::new();
                let missing = names.keys().any(|k| k.starts_with('@'));
                for path in added {
                    let id = present[&digest(path.as_bytes())?].as_str();
                    if !id.starts_with("@?") && names.contains_key(id) {
                        hidden.insert(path, first);
                    } else if let Some(n) = Ignored::first_seen(&names, &path)? {
                        hidden.insert(path, n);
                    } else if incomplete
                        || names.contains_key("@?")
                        || names.contains_key(id)
                        || (id == "@?" && missing)
                    {
                        uncertain.insert(path);
                    }
                }
                Ok::<_, GitError>((hidden, uncertain))
            })
            .await
            .map_err(|_| GitError::Cancelled)??;
        // Only an identical blob and mode before the exclusion establish continuity.
        for item in listed {
            let n = item.checkpoint.at.n;
            if n > first && hidden.values().any(|&at| n < at) {
                let changes = self.membership_changes(&item.tree, tree, cancel.clone()).await?;
                hidden.retain(|path, at| {
                    let same = n < *at && !changes.changed.contains(path);
                    if same && incomplete {
                        uncertain.insert(path.clone());
                    }
                    !same
                });
            }
        }
        Ok(Protection {
            hidden: hidden.into_keys().map(|path| (path, None)).collect(),
            uncertain,
        })
    }

    /// Replace entries in a pinned tree without reading the worktree or changing the user's index.
    /// An expected blob need not exist yet. Finish compares the tree id with the actual snapshot.
    pub async fn tree_with(
        &self,
        tree: &str,
        entries: &[(RepoPath, Option<Entry>)],
        cancel: CancelToken,
    ) -> Result<Arc<str>, GitError> {
        let lane = self.lane(&cancel).await?;
        self.adjust_tree(&lane, tree, entries, &[], cancel).await
    }

    async fn adjust_tree(
        &self,
        lane: &CheckpointLane,
        tree: &str,
        entries: &[(RepoPath, Option<Entry>)],
        refresh: &[RepoPath],
        cancel: CancelToken,
    ) -> Result<Arc<str>, GitError> {
        if entries.is_empty() && refresh.is_empty() {
            return Ok(Arc::from(tree));
        }
        let mut input = Vec::new();
        let removed = format!("0 {}\t", "0".repeat(tree.len()));
        // Remove both ends of path conflicts before installing their replacements.
        for (path, entry) in entries
            .iter()
            .filter(|(_, e)| e.is_none())
            .chain(entries.iter().filter(|(_, e)| e.is_some()))
        {
            match entry {
                None => input.extend_from_slice(removed.as_bytes()),
                Some(e) => input.extend_from_slice(format!("{:o} {}\t", e.mode, e.oid).as_bytes()),
            }
            input.extend_from_slice(path.as_bytes());
            input.push(0);
        }
        let index = TempIndex::create(&self.repo).await?;
        let read = Invocation::new(Classes::INDEX, ["read-tree", tree]);
        lane.run(read, index.path(), cancel.clone())
            .await?
            .checked("read-tree")?;
        if !input.is_empty() {
            let update = Invocation::new(Classes::INDEX, ["update-index", "-z", "--index-info"])
                .input(Input::Bytes(input.into()));
            lane.run(update, index.path(), cancel.clone())
                .await?
                .checked("update-index")?;
        }
        if !refresh.is_empty() {
            lane.run(update_paths(refresh), index.path(), cancel.clone())
                .await?
                .checked("update-index")?;
        }
        let write = Invocation::new(Classes::INDEX, ["write-tree", "--missing-ok"]);
        let out = lane
            .run(write, index.path(), cancel)
            .await?
            .checked("write-tree")?;
        index.remove().await;
        object_id(&out.stdout, "write-tree")
    }

    async fn lane(&self, cancel: &CancelToken) -> Result<CheckpointLane, GitError> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(GitError::Cancelled),
            lane = self.repo.checkpoint_lane() => Ok(lane),
        }
    }

    async fn snapshot_trees(
        &self,
        at: &CheckpointRef,
        paths: &[PathBuf],
        cancel: CancelToken,
    ) -> Result<(TreeDiff, Arc<str>, Arc<str>), GitError> {
        // A review opening during a prune must see the result of that transaction.
        let lane = self.lane(&cancel).await?;
        let commit = self.commit_of(at, cancel.clone()).await?;
        // A fresh snapshot includes untracked files that a worktree diff would miss.
        let index = self.worktree_index(&lane, &[], cancel.clone()).await?;
        let tree = write_tree(&lane, &index, cancel.clone()).await?;
        index.remove().await;
        let (tree, uncertain) = self
            .comparison_tree(&lane, &at.session, &commit, &tree, cancel)
            .await?;
        let mut diff = self.tree_diff(&commit, &tree, paths);
        diff.protected = uncertain;
        Ok((diff, commit.into(), tree))
    }

    /// Include untracked files, but only revisit the paths about to be patched.
    pub async fn changes_after(
        &self,
        tree: &str,
        paths: &[RepoPath],
        cancel: CancelToken,
    ) -> Result<DiffSet, GitError> {
        if paths.is_empty() {
            return Ok(DiffSet::default());
        }
        let now = {
            let lane = self.lane(&cancel).await?;
            let index = self.worktree_index(&lane, paths, cancel.clone()).await?;
            let tree = write_tree(&lane, &index, cancel.clone()).await?;
            index.remove().await;
            tree
        };
        let root = &self.repo.paths().worktree;
        let paths: Vec<_> = paths.iter().map(|path| path.under(root)).collect();
        self.tree_diff(tree, &now, &paths).read(&self.repo, cancel).await
    }

    /// Apply a content patch to the checked blob without letting Git recreate
    /// the worktree file with just the executable bit from the index.
    pub async fn patched_contents(
        &self,
        path: &RepoPath,
        oid: &str,
        mode: u32,
        patch: Bytes,
        reverse: bool,
    ) -> Result<Bytes, GitError> {
        let cancel = CancelToken::detached();
        let lane = self.lane(&cancel).await?;
        let index = TempIndex::create(&self.repo).await?;
        let temp = index.path();
        let mode = if mode & 0o100 == 0 { "100644" } else { "100755" };
        let mut entry = OsString::from(format!("{mode},{oid},"));
        entry.push(path.to_os_string());
        let set = Invocation::new(
            Classes::INDEX,
            ["update-index".into(), "--add".into(), "--cacheinfo".into(), entry],
        );
        lane.run(set, temp, cancel.clone())
            .await?
            .checked("update-index")?;
        let mut args = ApplyArgs::stage();
        args.reverse = reverse;
        let apply = Invocation::new(Classes::INDEX, args.argv()?).input(Input::Bytes(patch));
        lane.run(apply, temp, cancel.clone()).await?.checked("apply")?;
        let mut name = OsString::from(":0:");
        name.push(path.to_os_string());
        // One checked text file can be larger than the command log limit.
        let read = Invocation::read(["cat-file".into(), "--filters".into(), name]).limit(u32::MAX as usize);
        lane.run(read, temp, cancel).await?.complete_stdout("cat-file")
    }

    /// Read `from` before taking `to` to compare checkpoints without another snapshot.
    pub async fn diff_to(
        &self,
        from: &str,
        to: &str,
        paths: &[PathBuf],
        cancel: CancelToken,
    ) -> Result<DiffSet, GitError> {
        self.tree_diff(from, to, paths).read(&self.repo, cancel).await
    }

    fn tree_diff(&self, old: &str, new: &str, paths: &[PathBuf]) -> TreeDiff {
        let worktree = &self.repo.paths().worktree;
        TreeDiff {
            args: [
                "diff-tree",
                "-r",
                "-p",
                "-M",
                "--binary",
                "--full-index",
                old,
                new,
            ]
            .into_iter()
            .map(OsString::from)
            .collect(),
            filters: paths.iter().map(|p| relative_pathspec(worktree, p)).collect(),
            protected: HashSet::new(),
        }
    }

    /// An empty `paths` restores every file, deleting files created since `at`.
    /// Callers on the editor core must claim paths for Git first (`files::attribution`).
    pub async fn reverse_apply(
        &self,
        at: &CheckpointRef,
        paths: &[PathBuf],
        cancel: CancelToken,
    ) -> Result<WriteOutcome, GitError> {
        let (query, _, tree) = self.snapshot_trees(at, paths, cancel.clone()).await?;
        let diff = query.read(&self.repo, cancel).await?;
        self.reverse_apply_diff(&diff, &tree).await
    }

    /// Compare just the paths about to be patched with the pinned snapshot. A
    /// private index includes files untracked in the user's index and avoids
    /// inheriting its assume-unchanged flags. Git checks new destinations itself.
    pub async fn check_paths(&self, tree: &str, paths: &[RepoPath]) -> Result<(), GitError> {
        if paths.is_empty() {
            return Ok(());
        }
        let cancel = CancelToken::detached();
        let lane = self.lane(&cancel).await?;
        let index = TempIndex::create(&self.repo).await?;
        let read = Invocation::new(Classes::INDEX, ["read-tree", "--no-sparse-checkout", tree]);
        lane.run(read, index.path(), cancel.clone())
            .await?
            .checked("read-tree")?;
        // Refresh stat-only differences in this disposable index so an identical
        // file with a different timestamp does not look like an edit.
        let args = [
            "-c",
            "diff.autoRefreshIndex=true",
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--name-only",
            "-z",
            "--",
        ]
        .map(OsString::from);
        let names: Vec<_> = paths.iter().map(RepoPath::to_os_string).collect();
        for batch in crate::ops::path_batches(&names) {
            let check = Invocation::new(Classes::INDEX, args.iter().chain(batch));
            let out = lane
                .run(check, index.path(), cancel.clone())
                .await?
                .complete_stdout("diff")?;
            if let Some(path) = out.split(|&b| b == 0).find(|p| !p.is_empty()) {
                let path = RepoPath::from_bytes(path);
                return Err(GitError::Changed(
                    format!("{path} changed on disk during the review").into(),
                ));
            }
        }
        index.remove().await;
        Ok(())
    }

    /// Reject truncated diffs and recheck the new side of the diff on the
    /// write lane. In particular, a pure rename patch has no content to match.
    pub async fn reverse_apply_diff(&self, diff: &DiffSet, tree: &str) -> Result<WriteOutcome, GitError> {
        if diff.truncated {
            return Err(GitError::parse(
                "diff-tree",
                "the diff since the checkpoint is too large to restore",
            ));
        }
        if diff.files.iter().any(|f| f.protected) {
            return Err(worktree_changed());
        }
        if diff.is_empty() {
            return Ok(self.nothing_written());
        }
        // Use raw sections to preserve binary data that PatchBuilder leaves out.
        let mut patch = Vec::with_capacity(diff.files.iter().map(|f| f.raw().len()).sum());
        for file in &diff.files {
            patch.extend_from_slice(file.raw());
        }
        let paths: Vec<_> = diff.files.iter().map(|file| file.path.clone()).collect();
        let agreed = Arc::new((self.repo.clone(), tree.to_owned(), paths));
        let op = WriteOp::apply(Bytes::from(patch), ApplyArgs::discard())?.only_if(move || {
            let agreed = Arc::clone(&agreed);
            Box::pin(async move { agreed.0.checkpoints().check_paths(&agreed.1, &agreed.2).await })
        });
        self.repo.write(op).await
    }

    /// Read the active review bases after waiting for the lane and listing the candidates.
    pub async fn prune(
        &self,
        retention: Retention,
        protected: impl FnOnce() -> Result<HashSet<CheckpointRef>, GitError>,
    ) -> Result<usize, GitError> {
        let lane = self.repo.checkpoint_lane().await;
        let listed = self.listed(None, CancelToken::detached()).await?;
        let checkpoints: Vec<Checkpoint> = listed.into_iter().map(|l| l.checkpoint).collect();
        let mut dropped = expired(&checkpoints, retention, SystemTime::now());
        if !dropped.is_empty() {
            let held = protected()?;
            dropped.retain(|c| !held.contains(&c.at));
        }
        if dropped.is_empty() {
            return Ok(0);
        }
        let mut script = String::new();
        for c in &dropped {
            // The old value makes a ref that moved meanwhile fail the transaction instead of vanishing.
            let _ = writeln!(script, "delete {} {}", c.at.refname(), c.commit);
        }
        let inv = Invocation::new(Classes::REFS, ["update-ref", "--stdin"])
            .input(Input::Bytes(Bytes::from(script)));
        lane.run(inv, &lane_index(&self.repo), CancelToken::detached())
            .await?
            .checked("update-ref --stdin")?;
        Ok(dropped.len())
    }

    async fn worktree_index(
        &self,
        lane: &CheckpointLane,
        paths: &[RepoPath],
        cancel: CancelToken,
    ) -> Result<TempIndex, GitError> {
        let index = TempIndex::create(&self.repo).await?;
        let add = if paths.is_empty() {
            Invocation::new(Classes::INDEX, ["add", "-A"])
        } else {
            update_paths(paths)
        };
        lane.run(add, index.path(), cancel)
            .await?
            .checked(if paths.is_empty() {
                "add -A"
            } else {
                "update-index"
            })?;
        Ok(index)
    }

    async fn commit_tree(
        &self,
        lane: &CheckpointLane,
        spec: &CommitSpec<'_>,
        cancel: CancelToken,
    ) -> Result<String, GitError> {
        let mut args: Vec<OsString> = vec!["commit-tree".into(), spec.tree.into()];
        if let Some(parent) = spec.parent {
            args.extend(["-p".into(), parent.into()]);
        }
        // Commit dates lack subseconds. Keep nanoseconds to order checkpoints across sessions.
        let created = spec.created.duration_since(UNIX_EPOCH).unwrap_or_default();
        let mut message = format!(
            "{SUBJECT_PREFIX}{}\n\nSession {} of worktree {}.\n\nNed-Nanoseconds: {}\n",
            spec.label,
            session_component(&spec.at.session),
            spec.at.worktree,
            created.subsec_nanos()
        );
        if let Some(owner) = spec.owner {
            let _ = writeln!(message, "Ned-Agent: {owner}");
        }
        // The ignored set can exceed the host's argument limit.
        let _ = writeln!(message, "Ned-Ignored: {}", spec.ignored.id);
        let _ = writeln!(message, "Ned-Paths: {}", spec.ignored.names);
        let date = OsString::from(format!("{} +0000", created.as_secs()));
        let inv = Invocation::new(Classes::REFS, args)
            .input(Input::Bytes(message.into()))
            .env("GIT_AUTHOR_NAME", Some(IDENTITY.0.into()))
            .env("GIT_AUTHOR_EMAIL", Some(IDENTITY.1.into()))
            .env("GIT_COMMITTER_NAME", Some(IDENTITY.0.into()))
            .env("GIT_COMMITTER_EMAIL", Some(IDENTITY.1.into()))
            .env("GIT_AUTHOR_DATE", Some(date.clone()))
            .env("GIT_COMMITTER_DATE", Some(date));
        let out = lane
            .run(inv, &lane_index(&self.repo), cancel)
            .await?
            .checked("commit-tree")?;
        Ok(object_id(&out.stdout, "commit-tree")?.to_string())
    }

    async fn head(&self, cancel: CancelToken) -> Result<Option<String>, GitError> {
        let inv = Invocation::read(["rev-parse", "-q", "--verify", "HEAD^{commit}"]);
        let out = self.repo.run(inv, cancel).await?;
        if !out.success() {
            return Ok(None);
        }
        object_id(&out.stdout, "rev-parse").map(|id| Some(id.to_string()))
    }

    pub async fn commit_of(&self, at: &CheckpointRef, cancel: CancelToken) -> Result<String, GitError> {
        let spec = format!("{}^{{commit}}", at.refname());
        let inv = Invocation::read(["rev-parse", "-q", "--verify", &spec]);
        let out = self.repo.run(inv, cancel).await?;
        // Only exit 1 means the ref is missing. Propagate other Git errors.
        if out.code() == Some(1) {
            return Err(gone(at));
        }
        object_id(&out.checked("rev-parse")?.stdout, "rev-parse").map(|id| id.to_string())
    }

    async fn listed(&self, session: Option<&str>, cancel: CancelToken) -> Result<Vec<Listed>, GitError> {
        let mut pattern = format!("{NAMESPACE}/{}", self.worktree_name());
        if let Some(session) = session {
            pattern.push('/');
            pattern.push_str(&session_component(session));
        }
        let inv = Invocation::read(["for-each-ref", REF_FORMAT, &pattern]);
        let out = self
            .repo
            .run(inv, cancel)
            .await?
            .complete_stdout("for-each-ref")?;
        Ok(parse_listed(&out))
    }

    fn nothing_written(&self) -> WriteOutcome {
        WriteOutcome {
            output: GitOutput {
                exit: ExitInfo {
                    status: ExitStatus::Code(0),
                    duration: Duration::ZERO,
                    core_dumped: false,
                },
                stdout: Bytes::new(),
                stderr: Bytes::new(),
                truncated: false,
                edit_cancelled: false,
            },
            write: self.repo.snapshot().writes,
        }
    }
}

async fn write_tree(
    lane: &CheckpointLane,
    index: &TempIndex,
    cancel: CancelToken,
) -> Result<Arc<str>, GitError> {
    let write = Invocation::new(Classes::INDEX, ["write-tree"]);
    let out = lane
        .run(write, index.path(), cancel)
        .await?
        .checked("write-tree")?;
    object_id(&out.stdout, "write-tree")
}

struct TreeDiff {
    args: Vec<OsString>,
    filters: Vec<OsString>,
    protected: HashSet<RepoPath>,
}

impl TreeDiff {
    fn into_query(mut self) -> DiffQuery {
        if !self.filters.is_empty() {
            // Unlike diff-tree, diff accepts pathspecs on stdin. Git filters the trees
            // before pairing renames, so the other endpoint stays untouched.
            if crate::ops::path_batches(&self.filters).nth(1).is_some() {
                self.args[0] = "diff".into();
            }
            self.args.push("--".into());
            self.args.extend(self.filters);
        }
        let mut query = DiffQuery::new(self.args);
        query.protected = self.protected;
        query
    }

    async fn read(mut self, repo: &RepoHandle, cancel: CancelToken) -> Result<DiffSet, GitError> {
        if self
            .filters
            .iter()
            .all(|p| !p.as_encoded_bytes().contains(&b'\n'))
            || crate::ops::path_batches(&self.filters).nth(1).is_none()
        {
            return repo.read(self.into_query(), cancel).await;
        }

        // A line feed cannot be quoted in the revision walk's stdin format. Keep
        // both sides independent across batches and deduplicate overlapping paths.
        let mut diff = DiffSet::default();
        let mut seen = std::collections::HashSet::new();
        self.args.extend(["--no-renames".into(), "--".into()]);
        for batch in crate::ops::path_batches(&self.filters) {
            let part = repo
                .read(DiffQuery::new(self.args.iter().chain(batch)), cancel.clone())
                .await?;
            diff.truncated |= part.truncated;
            diff.files.extend(
                part.files
                    .into_iter()
                    .filter(|file| seen.insert(file.path.clone())),
            );
        }
        diff.protect(&self.protected);
        Ok(diff)
    }
}

fn gone(at: &CheckpointRef) -> GitError {
    GitError::Io {
        kind: ned_base::ErrorKind::NotFound,
        message: format!("checkpoint {} is gone", at.refname()).into(),
    }
}

fn session_too_long() -> GitError {
    GitError::Io {
        kind: ned_base::ErrorKind::InvalidArgument,
        message: "the session id is too long to keep checkpoints under".into(),
    }
}

/// Placeholder for commands that never read the index.
fn lane_index(repo: &RepoHandle) -> PathBuf {
    repo.paths().git_dir.join("ned-ckpt-index.unused")
}

fn object_id(stdout: &[u8], command: &str) -> Result<Arc<str>, GitError> {
    let line = String::from_utf8_lossy(stdout);
    let id = line.lines().next().unwrap_or_default().trim();
    if id.len() < 40 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(GitError::parse(command, format!("no object id in {id:?}")));
    }
    Ok(Arc::from(id))
}

fn relative_pathspec(worktree: &Path, path: &Path) -> OsString {
    path.strip_prefix(worktree).unwrap_or(path).as_os_str().to_owned()
}

fn parse_listed(stdout: &[u8]) -> Vec<Listed> {
    let text = String::from_utf8_lossy(stdout);
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split('\0');
            let at = CheckpointRef::parse(fields.next()?)?;
            let commit = fields.next()?;
            let tree = fields.next()?;
            let date: u64 = fields.next()?.trim().parse().ok()?;
            let subject = fields.next().unwrap_or_default();
            let label = subject.strip_prefix(SUBJECT_PREFIX).unwrap_or(subject);
            let owner = fields.next().map(str::trim).filter(|s| !s.is_empty());
            let nanos = fields.next().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
            Some(Listed {
                checkpoint: Checkpoint {
                    owner: owner.map(Arc::from),
                    at,
                    commit: Arc::from(commit),
                    label: Arc::from(label),
                    created: UNIX_EPOCH + Duration::from_secs(date) + Duration::from_nanos(nanos),
                },
                tree: Arc::from(tree),
                ignored: fields
                    .next()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(Arc::from),
            })
        })
        .collect()
}

fn expired(all: &[Checkpoint], retention: Retention, now: SystemTime) -> Vec<Checkpoint> {
    let mut sorted: Vec<&Checkpoint> = all.iter().collect();
    sorted.sort_by(|a, b| a.at.session.cmp(&b.at.session).then(b.at.n.cmp(&a.at.n)));
    let mut dropped = Vec::new();
    let mut session: Option<&str> = None;
    let mut newer = 0;
    for c in sorted {
        if session != Some(&*c.at.session) {
            session = Some(&c.at.session);
            newer = 0;
        }
        let old = now
            .duration_since(c.created)
            .is_ok_and(|age| age > retention.max_age);
        // The newest ref also reserves the session's last issued number for future restores.
        if newer >= retention.keep.max(1) && old {
            dropped.push(c.clone());
        }
        newer += 1;
    }
    dropped
}

fn abbreviate(label: &str) -> String {
    let line = label
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("checkpoint");
    if line.chars().count() <= LABEL_MAX {
        return line.to_owned();
    }
    let mut cut: String = line.chars().take(LABEL_MAX - 1).collect();
    cut.push('…');
    cut
}

/// Escape bytes forbidden by `git check-ref-format` reversibly so session IDs cannot collide.
/// A lone `%` encodes the empty ID. Escaped bytes use `%HH`.
fn session_component(id: &str) -> String {
    if id.is_empty() {
        return "%".to_owned();
    }
    let last_dot = (id.ends_with('.') || id.ends_with(".lock"))
        .then(|| id.rfind('.'))
        .flatten();
    let mut out = String::with_capacity(id.len());
    for (at, byte) in id.bytes().enumerate() {
        let kept = match byte {
            b'.' => !out.is_empty() && !out.ends_with('.') && last_dot != Some(at),
            _ => byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'),
        };
        if kept {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn session_of_component(component: &str) -> Option<String> {
    let mut parts = component.split('%');
    let mut bytes = parts.next()?.as_bytes().to_vec();
    if component != "%" {
        for part in parts {
            bytes.push(u8::from_str_radix(part.get(..2)?, 16).ok()?);
            bytes.extend_from_slice(&part.as_bytes()[2..]);
        }
    }
    let id = String::from_utf8(bytes).ok()?;
    (session_component(&id) == component).then_some(id)
}

/// This readable ref component can collide, unlike `session_component`.
fn ref_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let c = if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
            c
        } else {
            '_'
        };
        if c == '.' && (out.is_empty() || out.ends_with('.')) {
            out.push('_');
        } else {
            out.push(c);
        }
    }
    if out.is_empty() || out.ends_with('.') || out.ends_with(".lock") {
        out.push('_');
    }
    out
}

/// Hash the full path with FNV-1a to distinguish checkouts with the same directory name.
fn worktree_name(path: &Path) -> Arc<str> {
    let name = path
        .file_name()
        .map_or_else(|| String::from("root"), |n| ref_component(&n.to_string_lossy()));
    let mut hash: u32 = 0x811c_9dc5;
    for byte in path.as_os_str().as_encoded_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    Arc::from(format!("{name}-{hash:08x}"))
}

pub(crate) const TEMP_INDEX_PREFIX: &str = "ned-ckpt-index.";

/// Another ned instance may still be using a recent index.
const STALE_INDEX: Duration = Duration::from_secs(24 * 60 * 60);

/// Use the directory's age for cleanup because a copied index can retain its original mtime.
struct TempIndex {
    path: PathBuf,
    rt: Handle,
    removed: bool,
}

static TEMP_INDEXES: AtomicU64 = AtomicU64::new(0);

impl TempIndex {
    async fn create(repo: &RepoHandle) -> Result<TempIndex, GitError> {
        let git_dir = repo.paths().git_dir.clone();
        let rt = repo.ctx().core.rt.clone();
        // The task owns cleanup until the copy finishes, even if its caller disappears.
        if crate::remote::is_remote(&git_dir) {
            let handle = rt.clone();
            return rt
                .spawn(async move {
                    let index = TempIndex {
                        path: crate::remote::reserve_index(&git_dir).await?,
                        rt: handle,
                        removed: false,
                    };
                    if let Err(err) = crate::remote::copy_index(index.path()).await {
                        index.remove().await;
                        return Err(err);
                    }
                    Ok(index)
                })
                .await
                .map_err(|_| GitError::Closed)?;
        }
        let handle = rt.clone();
        rt.spawn_blocking(move || {
            remove_stale_indexes(&git_dir);
            let index = TempIndex {
                path: reserve_index(&git_dir).map_err(|err| GitError::io(&git_dir, &err))?,
                rt: handle,
                removed: false,
            };
            match std::fs::copy(git_dir.join("index"), &index.path) {
                Ok(_) => Ok(index),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(index),
                Err(err) => Err(GitError::io(&index.path, &err)),
            }
        })
        .await
        .map_err(|_| GitError::Closed)?
    }

    fn path(&self) -> &Path {
        &self.path
    }

    async fn remove(mut self) {
        let _ = self.cleanup().await;
    }

    fn cleanup(&mut self) -> tokio::task::JoinHandle<()> {
        self.removed = true;
        let path = std::mem::take(&mut self.path);
        if crate::remote::is_remote(&path) {
            self.rt.spawn(async move {
                if let Err(err) = crate::remote::remove_index(&path).await {
                    tracing::warn!(target: "ned_git", %err, "cannot remove temporary checkpoint index");
                }
            })
        } else {
            self.rt.spawn_blocking(move || remove_index(&path))
        }
    }
}

impl Drop for TempIndex {
    fn drop(&mut self) {
        if !self.removed {
            drop(self.cleanup());
        }
    }
}

fn reserve_index(git_dir: &Path) -> std::io::Result<PathBuf> {
    loop {
        let n = TEMP_INDEXES.fetch_add(1, Ordering::Relaxed);
        let dir = git_dir.join(format!("{TEMP_INDEX_PREFIX}{}.{n}", std::process::id()));
        match std::fs::create_dir(&dir) {
            // A previous process with the same PID may have left this directory behind.
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            made => return made.map(|()| dir.join("index")),
        }
    }
}

/// A killed `git add` can leave the index lock behind.
fn remove_index(path: &Path) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(path.with_extension("lock"));
    // Avoid recursive removal in case the directory contains unrelated files.
    if let Some(dir) = path.parent() {
        let _ = std::fs::remove_dir(dir);
    }
}

fn remove_stale_indexes(git_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(git_dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_str().is_some_and(is_temp_index_dir) {
            continue;
        }
        let stale = entry.metadata().is_ok_and(|meta| {
            meta.is_dir()
                && meta
                    .modified()
                    .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > STALE_INDEX))
        });
        if stale {
            remove_index(&entry.path().join("index"));
        }
    }
}

/// Match both local and remote temporary index names.
fn is_temp_index_dir(name: &str) -> bool {
    let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    name.strip_prefix(TEMP_INDEX_PREFIX).is_some_and(|rest| {
        rest.split_once('.')
            .is_some_and(|(pid, n)| number(pid) && number(n))
            || (rest.len() == 8 && rest.bytes().all(|b| b.is_ascii_alphanumeric()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignored_paths_are_exact_and_directories_protect_descendants() {
        let path = b"src/personal\n\xff";
        let first = format!("v1 {}", digest(path).unwrap());
        let second = format!("v1 {}", digest(b"build/").unwrap());
        let ids = HashMap::from([
            (Arc::from(digest(first.as_bytes()).unwrap()), 1),
            (Arc::from(digest(second.as_bytes()).unwrap()), 2),
        ]);
        let present = HashMap::new();
        assert!(Ignored::read(&first, ids.clone(), &present).unwrap().is_none());
        let both = format!("{second}\n{first}\n");
        let names = Ignored::read(&both, ids, &present).unwrap().unwrap();
        assert_eq!(
            Ignored::first_seen(&names, &RepoPath::from_bytes(path)).unwrap(),
            Some(1)
        );
        assert_eq!(
            Ignored::first_seen(&names, &RepoPath::from("build/src/out")).unwrap(),
            Some(2)
        );
        assert_eq!(
            Ignored::first_seen(&names, &RepoPath::from("builder/src/out")).unwrap(),
            None
        );
        assert_eq!(
            Ignored::first_seen(&names, &RepoPath::from("src/new")).unwrap(),
            None
        );
    }

    fn checkpoint(session: &str, n: u32, age_days: u64, now: SystemTime) -> Checkpoint {
        Checkpoint {
            owner: None,
            at: CheckpointRef {
                worktree: Arc::from("w-1"),
                session: Arc::from(session),
                n,
            },
            commit: Arc::from("0".repeat(40).as_str()),
            label: Arc::from("l"),
            created: now - Duration::from_secs(age_days * 86_400),
        }
    }

    #[test]
    fn ref_names_round_trip() {
        let at = CheckpointRef {
            worktree: Arc::from("sample-app-0a1b2c3d"),
            session: Arc::from("f3e1-77"),
            n: 12,
        };
        assert_eq!(
            at.refname(),
            "refs/ned/checkpoints/sample-app-0a1b2c3d/f3e1-77/12"
        );
        assert_eq!(CheckpointRef::parse(&at.refname()), Some(at));
        assert_eq!(CheckpointRef::parse("refs/ned/checkpoints/w/s"), None);
        assert_eq!(CheckpointRef::parse("refs/ned/checkpoints/w/s/x"), None);
        assert_eq!(CheckpointRef::parse("refs/ned/checkpoints/w/s/1/2"), None);
        assert_eq!(CheckpointRef::parse("refs/heads/w/s/1"), None);
    }

    #[test]
    fn session_ids_and_ref_components_convert_both_ways() {
        for plain in ["user", "3f1c-9A", "a_b", "a._b", "x.lock_", "v1.2"] {
            assert_eq!(session_component(plain), plain);
        }
        for (id, component) in [
            ("a:b", "a%3Ab"),
            ("a%3Ab", "a%253Ab"),
            ("a/b c", "a%2Fb%20c"),
            (".hidden", "%2Ehidden"),
            ("a..b", "a.%2Eb"),
            ("x.lock", "x%2Elock"),
            ("end.", "end%2E"),
            (".", "%2E"),
            ("é\n", "%C3%A9%0A"),
            ("", "%"),
        ] {
            assert_eq!(session_component(id), component, "{id:?}");
            assert_eq!(session_of_component(component).as_deref(), Some(id));
        }
        for foreign in ["a%3ab", "a%41", "a%", "a%4", "a%zz", "a%+1", "%FF", "a:b", ""] {
            assert_eq!(session_of_component(foreign), None, "{foreign:?}");
        }
    }

    #[test]
    fn a_new_index_copy_with_an_old_date_is_kept() {
        let dir = std::env::temp_dir().join(format!("ned-git-stale-index-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        let index = reserve_index(&dir).expect("a directory for the index");
        std::fs::write(&index, "a copy").expect("the index");
        // Some systems give a copy the date of its original.
        let old = SystemTime::now() - 3 * STALE_INDEX;
        ned_platform::test_tools::set_modified(&index, old).expect("an old date");
        remove_stale_indexes(&dir);
        assert!(index.exists(), "the copy is new, whatever its file says");
        ned_platform::test_tools::set_modified(index.parent().expect("its directory"), old)
            .expect("an old date");
        remove_stale_indexes(&dir);
        assert_eq!(std::fs::read_dir(&dir).expect("the directory").count(), 0);
        std::fs::remove_dir(&dir).expect("removed");
    }

    #[test]
    fn only_the_names_ned_gives_are_temporary_indexes() {
        for name in ["12.0", "4194304.17", "aB3xY9qz", "12345678"] {
            assert!(is_temp_index_dir(&format!("{TEMP_INDEX_PREFIX}{name}")), "{name}");
        }
        for name in [
            "",
            ".",
            "12.",
            ".0",
            "2026.12.24",
            "12.0.lock",
            "1a.2",
            "backup",
            "unused",
            "old_copy",
            "aB3xY9qz1",
        ] {
            assert!(
                !is_temp_index_dir(&format!("{TEMP_INDEX_PREFIX}{name}")),
                "{name}"
            );
        }
        assert!(!is_temp_index_dir("index"));
    }

    #[test]
    fn worktree_names_tell_checkouts_apart() {
        let a = worktree_name(Path::new("/home/u/a/proj"));
        let b = worktree_name(Path::new("/home/u/b/proj"));
        assert!(a.starts_with("proj-"), "{a}");
        assert_ne!(a, b);
        assert_eq!(a, worktree_name(Path::new("/home/u/a/proj")));
    }

    #[test]
    fn retention_keeps_the_newest_per_session_and_the_young() {
        let now = SystemTime::now();
        let mut all: Vec<Checkpoint> = (1..=25).map(|n| checkpoint("a", n, 0, now)).collect();
        all.extend((1..=23).map(|n| checkpoint("c", n, 8, now)));
        all.push(checkpoint("b", 1, 8, now));
        all.push(checkpoint("b", 2, 30, now));
        let mut dropped: Vec<(String, u32)> = expired(&all, RETENTION, now)
            .iter()
            .map(|c| (c.at.session.to_string(), c.at.n))
            .collect();
        dropped.sort();
        let expected: Vec<(String, u32)> = (1..=3).map(|n| ("c".to_owned(), n)).collect();
        assert_eq!(dropped, expected);
        let strict = Retention {
            keep: 1,
            max_age: Duration::from_secs(86_400 * 7),
        };
        let mut gone: Vec<(String, u32)> = expired(&all, strict, now)
            .iter()
            .map(|c| (c.at.session.to_string(), c.at.n))
            .collect();
        gone.sort();
        let mut expected: Vec<(String, u32)> = vec![("b".to_owned(), 1)];
        expected.extend((1..=22).map(|n| ("c".to_owned(), n)));
        assert_eq!(gone, expected);
    }
}
