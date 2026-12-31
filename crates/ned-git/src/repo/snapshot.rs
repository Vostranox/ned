// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Immutable worktree snapshots track the last refresh generation per scope.
//! Cached Git output is reparsed on open and stays stale until refreshed.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use memchr::memchr_iter;
use ned_base::Generation;
use tokio_util::bytes::Bytes;

use crate::error::GitError;
use crate::parse::diff::{self, DiffSet, FileDiff, FileStatus};
use crate::parse::log::{self, LogEntry, StashEntry};
use crate::parse::quoted_path::RepoPath;
use crate::parse::refs::{self, Contained, Describe};
use crate::parse::sequencer::Sequence;
use crate::parse::status_v2::{self, Change, Code, Status, StatusEntry, SubmoduleState};
use crate::repo::refresh::Scopes;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Head {
    /// The branch's short name (`main`); `None` when `HEAD` is detached.
    pub branch: Option<String>,
    /// The commit (`None` before the first commit).
    pub oid: Option<String>,
    pub detached: bool,
    pub unborn: bool,
    /// The upstream's tracking ref (`refs/remotes/origin/main`), from `branch.<b>.remote` and `.merge`.
    pub upstream: Option<String>,
    /// The push target's tracking ref, when `branch.<b>.pushRemote` or `remote.pushDefault` is set.
    pub push: Option<String>,
    /// Pulls rebase (`branch.<b>.rebase`, else `pull.rebase`). The upstream header then says `Rebase:`.
    pub rebase: bool,
    /// Repository-wide availability, including tags off this history and remotes without tracking refs.
    pub has_tags: bool,
    pub has_remotes: bool,
}

impl Head {
    pub fn full_name(&self) -> Option<String> {
        self.branch.as_ref().map(|b| format!("refs/heads/{b}"))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeaderRef {
    /// Its short name, or the abbreviated commit of a detached `HEAD`.
    pub name: String,
    pub oid: String,
    pub short: String,
    pub subject: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Refs {
    pub head: Option<HeaderRef>,
    pub upstream: Option<HeaderRef>,
    pub push: Option<HeaderRef>,
    pub tag: Option<Describe>,
    pub next_tag: Option<Contained>,
}

/// The target is empty for recent commits.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatusLog {
    pub target: String,
    pub entries: Arc<Vec<LogEntry>>,
}

impl StatusLog {
    /// A full upstream or push range may have more commits than these rows.
    pub const LIMIT: usize = 256;
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModuleStatus {
    pub path: String,
    pub state: Option<SubmoduleState>,
    /// A clean checkout and an empty directory both have no porcelain record.
    pub populated: Option<bool>,
    pub registered: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Logs {
    /// `Unmerged into <upstream>`: `@{upstream}..`.
    pub unmerged: StatusLog,
    /// `Unpulled from <upstream>`: `..@{upstream}`.
    pub unpulled: StatusLog,
    pub recent: StatusLog,
    /// `Unpushed to <push>`, when the push target differs from the upstream.
    pub unpushed: StatusLog,
    pub unpulled_push: StatusLog,
}

/// Scope of each log in the cache. Recent commits replace an empty outgoing upstream range.
const LOG_SCOPES: [Scopes; 5] = [
    Scopes::LOCAL_COMMITS,
    Scopes::UPSTREAM_IN,
    Scopes::LOCAL_COMMITS,
    Scopes::PUSH_OUT,
    Scopes::PUSH_IN,
];

impl Logs {
    fn lists_mut(&mut self) -> [&mut StatusLog; 5] {
        [
            &mut self.unmerged,
            &mut self.unpulled,
            &mut self.recent,
            &mut self.unpushed,
            &mut self.unpulled_push,
        ]
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Raw {
    /// Parts supplied by Git. An absent part and an answered empty output differ on first open.
    scopes: Scopes,
    modules: Bytes,
    pub status: Bytes,
    pub unstaged: Bytes,
    pub staged: Bytes,
    /// `for-each-ref`, `log -1` of a detached `HEAD`, `describe --long --tags`, `describe --contains`,
    /// and `rev-list --count --left-right <next tag>...HEAD`.
    pub refs: [Bytes; 5],
    /// The five logs of [`Logs`], in its order.
    pub logs: [(Bytes, Bytes); 5],
    pub stashes: Bytes,
    /// Only remote snapshots cache the untracked files under collapsed directories.
    pub host_untracked: Option<Bytes>,
    pub host_index: Option<Bytes>,
}

#[derive(Debug, Default)]
pub(crate) struct Parts {
    pub head: Option<Head>,
    pub status: Option<(Arc<Status>, Bytes)>,
    pub host_untracked: Option<Bytes>,
    pub host_index: Option<Bytes>,
    pub unstaged: Option<(DiffSet, Bytes)>,
    pub staged: Option<(DiffSet, Bytes)>,
    pub refs: Option<(Refs, [Bytes; 2])>,
    pub logs: [Option<(StatusLog, Bytes)>; 5],
    pub tags: Option<([Bytes; 3], Option<Describe>, Option<Contained>)>,
    pub modules: Option<Arc<Vec<ModuleStatus>>>,
    pub stashes: Option<(Vec<StashEntry>, Bytes)>,
    pub sequence: Option<Option<Sequence>>,
}

impl Parts {
    pub fn scopes(&self) -> Scopes {
        let mut scopes = Scopes::empty();
        for (present, scope) in [
            (self.head.is_some(), Scopes::HEAD),
            (self.status.is_some(), Scopes::STATUS),
            (self.unstaged.is_some(), Scopes::UNSTAGED),
            (self.staged.is_some(), Scopes::STAGED),
            (self.refs.is_some(), Scopes::HEADER_REFS),
            (self.tags.is_some(), Scopes::TAGS),
            (self.stashes.is_some(), Scopes::STASHES),
            (self.sequence.is_some(), Scopes::SEQUENCE),
        ] {
            if present {
                scopes |= scope;
            }
        }
        for (read, scope) in self.logs.iter().zip(LOG_SCOPES) {
            if read.is_some() {
                scopes |= scope;
            }
        }
        scopes
    }
}

#[derive(Clone, Debug, Default)]
pub struct RepoSnapshot {
    pub generation: Generation,
    /// All writes through this number have been reconciled for visible scopes.
    /// Compare with [`WriteOutcome::write`](crate::ops::WriteOutcome::write).
    pub writes: u64,
    pub stale: Scopes,
    /// Reads appear here only after the progress delay.
    pub updating: Scopes,
    /// The most recent successful stash drop reflected in the list, including a provisional edit.
    pub stash_drop: u64,
    /// The last confirmed removal from the untracked list, before the next full status read.
    pub untracked_removal: Generation,
    /// Most recent stash drop whose read found a different list than the one shown.
    pub stash_correction: u64,
    /// Another git process holds `index.lock`.
    pub busy: bool,
    /// The latest refresh error, until its affected parts recover.
    pub error: Option<GitError>,
    /// Repository settings skipped because their programs are untrusted.
    pub left_out: Option<Arc<str>>,
    pub head: Arc<Head>,
    pub status: Arc<Status>,
    pub unstaged: Arc<DiffSet>,
    /// The generation of this diff, including provisional rows from a save or explicit revert.
    pub unstaged_generation: Generation,
    pub staged: Arc<DiffSet>,
    pub refs: Arc<Refs>,
    pub logs: Arc<Logs>,
    pub stashes: Arc<Vec<StashEntry>>,
    pub sequence: Arc<Option<Sequence>>,
    /// Parts for which a read has returned, including failures and cached results.
    pub answered: Scopes,
    /// Parts still backed only by a previous session's disk cache.
    cached: Scopes,
    /// Module paths in configuration order, once their states are known.
    pub modules: Option<Arc<Vec<ModuleStatus>>>,
    /// Live untracked paths have arrived, possibly ahead of the full porcelain status.
    pub untracked_ready: bool,
    /// Reads queued or running, including the interval before the updating indicator appears.
    pub pending: Scopes,
    pub failed: Scopes,
    pub(crate) failures: Vec<(Scopes, GitError)>,
    /// The running status read has delivered porcelain, with counts or directory contents still pending.
    pub(crate) porcelain: bool,
    refreshed: [Generation; Scopes::COUNT],
    raw: Arc<Raw>,
}

impl RepoSnapshot {
    pub(crate) fn initial(head: Head, cached: Option<Parts>) -> Self {
        let mut parts = cached.unwrap_or_default();
        let cached = parts.scopes();
        parts.head = Some(head);
        let mut first = Self::default().with_parts(parts, Generation(1)).with_state(
            Generation(1),
            Scopes::all() - Scopes::HEAD,
            false,
            None,
        );
        first.cached = cached;
        first.untracked_ready = false;
        // Module rows have their own preview, independent of the untracked list.
        first.modules = None;
        first
    }

    /// Parts that have returned in this session, including reads that failed.
    pub fn live_answers(&self) -> Scopes {
        (self.answered - self.cached) | self.failed_reads()
    }

    /// Keep confirmed rows across refreshes, but never install unverified disk data
    /// as a visible row or command operand. Each live part can arrive independently.
    pub fn for_display(self: &Arc<Self>) -> Arc<Self> {
        if self.cached.is_empty() {
            return Arc::clone(self);
        }
        let mut shown = (**self).clone();
        shown.answered = self.live_answers();
        if self.cached.contains(Scopes::STATUS) && !self.untracked_ready {
            shown.status = Arc::default();
        }
        if self.cached.contains(Scopes::UNSTAGED) {
            shown.unstaged = Arc::default();
        }
        if self.cached.contains(Scopes::STAGED) {
            shown.staged = Arc::default();
        }
        if self.cached.contains(Scopes::STASHES) {
            shown.stashes = Arc::default();
        }
        if self.cached.contains(Scopes::HEADER_REFS) {
            let refs = Arc::make_mut(&mut shown.refs);
            refs.head = None;
            refs.upstream = None;
            refs.push = None;
        }
        if self.cached.contains(Scopes::TAGS) {
            let refs = Arc::make_mut(&mut shown.refs);
            refs.tag = None;
            refs.next_tag = None;
        }
        if self.cached.intersects(Scopes::LOGS) {
            for (log, scope) in Arc::make_mut(&mut shown.logs)
                .lists_mut()
                .into_iter()
                .zip(LOG_SCOPES)
            {
                if self.cached.contains(scope) {
                    *log = StatusLog::default();
                }
            }
        }
        Arc::new(shown)
    }

    /// The latest generation that refreshed any requested part, even if its contents stayed the same.
    pub fn refreshed(&self, scopes: Scopes) -> Generation {
        scopes
            .iter()
            .map(|scope| self.refreshed[scope.slot()])
            .max()
            .unwrap_or_default()
    }

    pub fn rows_ready(&self, scopes: Scopes) -> bool {
        let needed = if self.porcelain {
            scopes - Scopes::STATUS
        } else {
            scopes
        };
        self.current(needed)
    }

    pub fn failed_reads(&self) -> Scopes {
        self.failed - self.pending
    }

    /// The latest failure affecting these parts. Prefer a diagnostic over a cancellation.
    pub fn error_for(&self, scopes: Scopes) -> Option<&GitError> {
        self.failures
            .iter()
            .rev()
            .filter_map(|(failed, error)| failed.intersects(scopes).then_some(error))
            .min_by_key(|error| matches!(error, GitError::Cancelled))
    }

    pub fn index_matches_head(&self, path: &RepoPath) -> bool {
        self.rows_ready(Scopes::STAGED | Scopes::HEAD)
            && self.head.oid.is_some()
            && !self.staged.truncated
            && !self
                .staged
                .files
                .iter()
                .any(|f| &f.path == path || f.orig.as_ref() == Some(path))
    }

    pub(crate) fn current(&self, scopes: Scopes) -> bool {
        (self.answered - self.stale - self.pending - self.failed).contains(scopes)
    }

    pub fn branch(&self) -> Option<&str> {
        self.head.branch.as_deref()
    }

    pub(crate) fn raw(&self) -> &Raw {
        &self.raw
    }

    /// A previous host listing cannot supply directory contents for this index.
    pub(crate) fn show_file_rows(&mut self, status: Arc<Status>, host_index: Option<Bytes>) {
        self.status = status;
        self.untracked_ready = true;
        let raw = Arc::make_mut(&mut self.raw);
        raw.host_index = host_index;
        raw.host_untracked = None;
    }

    pub(crate) fn show_host_leaves(&mut self, leaves: Bytes) {
        Arc::make_mut(&mut self.raw).host_untracked = Some(leaves);
    }

    pub(crate) fn host_leaves_ready(&self) -> bool {
        self.current(Scopes::STATUS) || (self.porcelain && self.raw.host_untracked.is_some())
    }

    /// The model numbers files in this diff's order, even before a full refresh is confirmed.
    pub(crate) fn set_unstaged(&mut self, diff: DiffSet, generation: Generation) {
        self.unstaged = Arc::new(diff);
        self.unstaged_generation = generation;
    }

    pub(crate) fn with_parts(&self, parts: Parts, generation: Generation) -> RepoSnapshot {
        let mut next = self.clone();
        let scopes = parts.scopes();
        let mut raw = Raw::clone(&self.raw);
        raw.scopes |= scopes - (Scopes::HEAD | Scopes::SEQUENCE);
        if let Some(head) = parts.head {
            next.head = Arc::new(head);
        }
        if let Some(paths) = parts.modules {
            raw.modules = Bytes::from(
                paths
                    .iter()
                    .map(|m| m.path.as_str())
                    .collect::<Vec<_>>()
                    .join("\0"),
            );
            next.modules = Some(paths);
        }
        if let Some((status, bytes)) = parts.status {
            next.untracked_ready = true;
            next.status = status;
            raw.status = bytes;
            raw.host_untracked = parts.host_untracked;
            raw.host_index = parts.host_index;
        }
        if let Some((unstaged, bytes)) = parts.unstaged {
            next.set_unstaged(unstaged, generation);
            raw.unstaged = if next.unstaged.truncated {
                raw.scopes.remove(Scopes::UNSTAGED);
                Bytes::new()
            } else {
                bytes
            };
        }
        if let Some((staged, bytes)) = parts.staged {
            next.staged = Arc::new(staged);
            raw.staged = if next.staged.truncated {
                raw.scopes.remove(Scopes::STAGED);
                Bytes::new()
            } else {
                bytes
            };
        }
        if let Some((mut refs, bytes)) = parts.refs {
            refs.tag.clone_from(&next.refs.tag);
            refs.next_tag.clone_from(&next.refs.next_tag);
            next.refs = Arc::new(refs);
            raw.refs[..2].clone_from_slice(&bytes);
        }
        if let Some((bytes, tag, next_tag)) = parts.tags {
            let refs = Arc::make_mut(&mut next.refs);
            refs.tag = tag;
            refs.next_tag = next_tag;
            raw.refs[2..].clone_from_slice(&bytes);
        }
        for (i, rows) in parts.logs.into_iter().enumerate() {
            if let Some((rows, bytes)) = rows {
                raw.logs[i] = (Bytes::copy_from_slice(rows.target.as_bytes()), bytes);
                *Arc::make_mut(&mut next.logs).lists_mut()[i] = rows;
            }
        }
        if let Some((stashes, bytes)) = parts.stashes {
            if stashes != *next.stashes {
                next.stashes = Arc::new(stashes);
            }
            raw.stashes = bytes;
        }
        // Opening a Git menu checks the sequence. Replacing an unchanged part would
        // redraw status and invalidate the section targeted by the menu's next key.
        if let Some(sequence) = parts.sequence
            && sequence != *next.sequence
        {
            next.sequence = Arc::new(sequence);
        }
        for scope in scopes.iter() {
            next.refreshed[scope.slot()] = generation;
        }
        next.raw = Arc::new(raw);
        next.generation = generation;
        next.answered |= scopes;
        next.cached -= scopes;
        next.stale -= scopes;
        next.error = None;
        next
    }

    /// Progress can arrive before a read finishes. Only `with_parts` clears stale flags on the snapshot.
    pub(crate) fn with_state(
        &self,
        generation: Generation,
        stale: Scopes,
        busy: bool,
        error: Option<GitError>,
    ) -> RepoSnapshot {
        RepoSnapshot {
            generation,
            stale: self.stale | stale,
            busy,
            error,
            ..self.clone()
        }
    }
}

pub(crate) fn refs_from(head: &Head, raw: &[Bytes; 2]) -> Result<Refs, GitError> {
    let listed = refs::parse(&raw[0])?;
    let find = |full: Option<String>| {
        let full = full?;
        listed.iter().find(|r| r.name == full).map(|r| HeaderRef {
            name: r.short_name().to_owned(),
            oid: r.oid.clone(),
            short: r.short.clone(),
            subject: r.subject.clone(),
        })
    };
    let head_ref = match find(head.full_name()) {
        Some(found) => Some(found),
        None => log::parse(&raw[1])?.into_iter().next().map(|commit| HeaderRef {
            name: commit.short.clone(),
            oid: commit.oid,
            short: commit.short,
            subject: commit.subject,
        }),
    };
    Ok(Refs {
        head: head_ref,
        upstream: find(head.upstream.clone()),
        push: find(head.push.clone()),
        ..Refs::default()
    })
}

/// Omit the next tag when it is also the closest tag.
pub(crate) fn tags_from(raw: [Bytes; 3]) -> ([Bytes; 3], Option<Describe>, Option<Contained>) {
    let tag = refs::parse_describe(&raw[0]);
    let next = refs::parse_contains(&raw[1], &raw[2])
        .filter(|next| tag.as_ref().is_none_or(|tag| tag.tag != next.tag));
    (raw, tag, next)
}

pub(crate) fn module_rows(paths: &[ModuleStatus], status: &Status) -> Vec<ModuleStatus> {
    if paths.is_empty() {
        return Vec::new();
    }
    let states: HashMap<_, _> = status
        .entries
        .iter()
        .filter_map(|entry| match entry.change {
            Change::Tracked {
                submodule: Some(state),
                ..
            }
            | Change::Unmerged {
                submodule: Some(state),
                ..
            } => Some((entry.path.as_bytes(), state)),
            _ => None,
        })
        .collect();
    paths
        .iter()
        .map(|row| ModuleStatus {
            state: states.get(row.path.as_bytes()).copied(),
            ..row.clone()
        })
        .collect()
}

/// Reparse cached output with a freshly read `HEAD`.
pub(crate) fn parse_raw(raw: Raw, head: &Head) -> Result<Parts, GitError> {
    let mut parts = Parts::default();
    if raw.scopes.contains(Scopes::STATUS) {
        let paths: Vec<_> = raw
            .modules
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| ModuleStatus {
                path: String::from_utf8_lossy(p).into_owned(),
                ..ModuleStatus::default()
            })
            .collect();
        let status = status_v2::parse(&raw.status)?;
        parts.modules = Some(Arc::new(module_rows(&paths, &status)));
        parts.status = Some((Arc::new(status), raw.status));
        parts.host_index = raw.host_index;
        parts.host_untracked = raw.host_untracked;
    }
    if raw.scopes.contains(Scopes::UNSTAGED) {
        parts.unstaged = Some((diff::index_diff(&raw.unstaged, false, false), raw.unstaged));
    }
    if raw.scopes.contains(Scopes::STAGED) {
        parts.staged = Some((diff::parse(&raw.staged), raw.staged));
    }
    if raw.scopes.contains(Scopes::STASHES) {
        parts.stashes = Some((log::parse_stashes(&raw.stashes)?, raw.stashes));
    }
    if raw.scopes.contains(Scopes::TAGS) {
        parts.tags = Some(tags_from([
            raw.refs[2].clone(),
            raw.refs[3].clone(),
            raw.refs[4].clone(),
        ]));
    }
    if raw.scopes.contains(Scopes::HEADER_REFS) {
        let listed = [raw.refs[0].clone(), raw.refs[1].clone()];
        parts.refs = Some((refs_from(head, &listed)?, listed));
    }
    for (i, (target, bytes)) in raw.logs.into_iter().enumerate() {
        if raw.scopes.contains(LOG_SCOPES[i]) {
            let target =
                std::str::from_utf8(&target).map_err(|_| GitError::parse("log", "invalid range label"))?;
            parts.logs[i] = Some((
                StatusLog {
                    target: target.to_owned(),
                    entries: Arc::new(log::parse(&bytes)?),
                },
                bytes,
            ));
        }
    }
    Ok(parts)
}

/// Git still prints complete branch headers and stash counts for a restricted pathspec.
/// Merge the two sorted runs in Git's order, with untracked and ignored paths last.
pub(crate) fn merge_status(prev: &Status, partial: Status, specs: &Pathspecs<'_>) -> Status {
    let rank = |entry: &StatusEntry| match entry.change {
        Change::Tracked { .. } | Change::Unmerged { .. } => 0,
        Change::Untracked => 1,
        Change::Ignored => 2,
    };
    let mut entries: Vec<StatusEntry> = prev
        .entries
        .iter()
        .filter(|entry| !specs.covers(entry.path.as_bytes()))
        .cloned()
        .chain(partial.entries)
        .collect();
    entries.sort_by(|a, b| {
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a.path.as_bytes().cmp(b.path.as_bytes()))
    });
    Status {
        branch: partial.branch,
        stashes: partial.stashes,
        entries,
    }
}

pub(crate) fn merge_diff(prev: &DiffSet, read: DiffSet, specs: &Pathspecs<'_>) -> DiffSet {
    let mut merged: Vec<FileDiff> = prev
        .files
        .iter()
        .filter(|file| !specs.covers(file.path.as_bytes()))
        .cloned()
        .chain(read.files)
        .collect();
    merged.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
    DiffSet {
        files: merged,
        truncated: prev.truncated || read.truncated,
    }
}

/// For rename detection, a copy, rename or conflict can supply either side of a pair.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Sides {
    added: bool,
    deleted: bool,
}

impl Sides {
    fn of_change(change: &Change) -> Self {
        match change {
            Change::Tracked {
                index,
                worktree,
                rename,
                ..
            } => {
                let is = |code: Code| *index == code || *worktree == code;
                Self {
                    added: rename.is_some() || is(Code::Added),
                    deleted: rename.is_some() || is(Code::Deleted),
                }
            }
            Change::Unmerged { .. } => Self::both(),
            Change::Untracked | Change::Ignored => Self::default(),
        }
    }

    fn of_file(file: &FileDiff) -> Self {
        match file.status {
            FileStatus::Modified => Self::default(),
            FileStatus::New => Self {
                added: true,
                deleted: false,
            },
            FileStatus::Deleted => Self {
                added: false,
                deleted: true,
            },
            FileStatus::Renamed | FileStatus::Copied | FileStatus::Unmerged => Self::both(),
        }
    }

    fn both() -> Self {
        Self {
            added: true,
            deleted: true,
        }
    }

    fn union(self, other: Self) -> Self {
        Self {
            added: self.added || other.added,
            deleted: self.deleted || other.deleted,
        }
    }

    fn pairs_with(self, other: Self) -> bool {
        (self.added && other.deleted) || (self.deleted && other.added)
    }
}

/// A targeted read can miss a rename if the other path falls outside `specs`.
pub(crate) fn status_may_pair(prev: &Status, partial: &Status, specs: &Pathspecs<'_>) -> bool {
    let read = partial.entries.iter().fold(Sides::default(), |sides, entry| {
        sides.union(Sides::of_change(&entry.change))
    });
    let others = prev
        .entries
        .iter()
        .filter(|entry| {
            let from = match &entry.change {
                Change::Tracked {
                    rename: Some(rename), ..
                } => Some(rename.from.as_bytes()),
                _ => None,
            };
            !specs.covers(entry.path.as_bytes()) && !from.is_some_and(|from| specs.covers(from))
        })
        .fold(Sides::default(), |sides, entry| {
            sides.union(Sides::of_change(&entry.change))
        });
    read.pairs_with(others)
}

/// A cut file is only safe at the end of its original diff. A merge sorts files
/// and cannot establish which paths a truncated read omitted.
pub(crate) fn diff_needs_full_read(prev: &DiffSet, read: &DiffSet, specs: &Pathspecs<'_>) -> bool {
    if prev.truncated || read.truncated {
        return true;
    }
    let read = read
        .files
        .iter()
        .fold(Sides::default(), |sides, file| sides.union(Sides::of_file(file)));
    let others = prev
        .files
        .iter()
        .filter(|file| {
            !specs.covers(file.path.as_bytes())
                && !file
                    .orig
                    .as_ref()
                    .is_some_and(|orig| specs.covers(orig.as_bytes()))
        })
        .fold(Sides::default(), |sides, file| sides.union(Sides::of_file(file)));
    read.pairs_with(others)
}

pub(crate) struct Pathspecs<'a> {
    specs: HashSet<&'a [u8]>,
}

impl<'a> Pathspecs<'a> {
    pub fn new(specs: &'a [RepoPath]) -> Self {
        let specs = specs
            .iter()
            .map(|spec| {
                let spec = spec.as_bytes();
                spec.strip_suffix(b"/").unwrap_or(spec)
            })
            .collect();
        Self { specs }
    }

    /// Whether a pathspec names `path` or a directory above it.
    pub fn covers(&self, path: &[u8]) -> bool {
        self.specs.contains(path) || memchr_iter(b'/', path).any(|at| self.specs.contains(&path[..at]))
    }
}

const MAGIC: &[u8] = b"ned git snapshot 6\n";

fn fields(raw: &Raw) -> Vec<&Bytes> {
    let mut fields = vec![&raw.modules, &raw.status, &raw.unstaged, &raw.staged];
    fields.extend(raw.refs.iter());
    for (target, output) in &raw.logs {
        fields.extend([target, output]);
    }
    fields.push(&raw.stashes);
    fields.extend(raw.host_index.as_ref());
    fields.extend(raw.host_untracked.as_ref());
    fields
}

/// After the magic and mask, each field starts with a little-endian `u64` byte count.
/// The mask distinguishes absent outputs from zero-length answers.
pub(crate) fn encode(worktree: &Path, raw: &Raw) -> Vec<u8> {
    let path = worktree.as_os_str().as_encoded_bytes();
    let fields = fields(raw);
    let size = MAGIC.len() + 2 + 8 + path.len() + fields.iter().map(|f| 8 + f.len()).sum::<usize>();
    let mut out = Vec::with_capacity(size);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&raw.scopes.bits().to_le_bytes());
    for field in std::iter::once(path).chain(fields.iter().map(|f| f.as_ref())) {
        out.extend_from_slice(&(field.len() as u64).to_le_bytes());
        out.extend_from_slice(field);
    }
    out
}

pub(crate) fn decode(bytes: &Bytes, worktree: &Path) -> Option<Raw> {
    let mut rest = bytes.slice(bytes.get(..MAGIC.len()).filter(|m| *m == MAGIC)?.len()..);
    let scopes = Scopes::from_bits(u16::from_le_bytes(rest.get(..2)?.try_into().ok()?))?;
    rest = rest.slice(2..);
    let mut next = || -> Option<Bytes> {
        let len = usize::try_from(u64::from_le_bytes(rest.get(..8)?.try_into().ok()?)).ok()?;
        // The length comes from a file anyone could have written: it must not overflow.
        let end = len.checked_add(8).filter(|&end| end <= rest.len())?;
        let field = rest.slice(8..end);
        rest = rest.slice(end..);
        Some(field)
    };
    if next()?.as_ref() != worktree.as_os_str().as_encoded_bytes() {
        return None;
    }
    let mut raw = Raw {
        scopes,
        modules: next()?,
        status: next()?,
        unstaged: next()?,
        staged: next()?,
        ..Raw::default()
    };
    for field in &mut raw.refs {
        *field = next()?;
    }
    for field in &mut raw.logs {
        *field = (next()?, next()?);
    }
    raw.stashes = next()?;
    if crate::remote::is_remote(worktree) {
        raw.host_index = Some(next()?);
        raw.host_untracked = next();
    }
    Some(raw)
}

/// The cache file name of a worktree: FNV-1a of its path, so names stay short and stable.
pub(crate) fn cache_name(worktree: &Path) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in worktree.as_os_str().as_encoded_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}.snapshot")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw() -> Raw {
        Raw {
            scopes: Scopes::all() - Scopes::HEAD - Scopes::SEQUENCE,
            status: Bytes::from_static(b"# branch.oid abc\0# branch.head main\0? new.txt\0"),
            unstaged: Bytes::from_static(
                b"diff --git a a\nindex 1..2 100644\n--- a\n+++ a\n@@ -1 +1 @@\n-x\n+y\n",
            ),
            refs: [
                Bytes::from_static(b"refs/heads/main\0abc\0ab\0\0\0Add helper\n"),
                Bytes::new(),
                Bytes::from_static(b"v1.0-2-gab\n"),
                Bytes::from_static(b"v1.1~1\n"),
                Bytes::from_static(b"3\t0\n"),
            ],
            ..Raw::default()
        }
    }

    #[test]
    fn disk_rows_wait_for_live_reads_but_confirmed_rows_survive_refresh() {
        let head = Head {
            branch: Some("main".into()),
            ..Head::default()
        };
        let cached = parse_raw(raw(), &head).unwrap();
        let mut first = Arc::new(RepoSnapshot::initial(head, Some(cached)));
        assert!(!first.unstaged.is_empty());
        assert!(first.status.untracked().next().is_some());
        let shown = first.for_display();
        assert_eq!(shown.answered, Scopes::HEAD);
        assert!(shown.unstaged.is_empty());
        assert!(shown.status.entries.is_empty());
        assert!(shown.refs.tag.is_none());
        assert!(shown.modules.is_none());

        let mut failed = (*first).clone();
        failed.failed = Scopes::UNSTAGED;
        let failed = Arc::new(failed).for_display();
        assert!(failed.answered.contains(Scopes::UNSTAGED));
        assert!(failed.unstaged.is_empty());

        let preview = Arc::new(status_v2::parse(b"? live.txt\0").unwrap());
        Arc::make_mut(&mut first).show_file_rows(Arc::clone(&preview), None);
        let shown = first.for_display();
        assert!(Arc::ptr_eq(&shown.status, &preview));
        assert!(shown.unstaged.is_empty());
        let parts = Parts {
            unstaged: Some(((*first.unstaged).clone(), raw().unstaged)),
            status: Some((Arc::default(), Bytes::new())),
            ..Parts::default()
        };
        let live = first.with_parts(parts, Generation(2));
        let refreshing = Arc::new(live.with_state(Generation(3), Scopes::UNSTAGED, false, None));
        let shown = refreshing.for_display();
        assert!(shown.status.entries.is_empty());
        assert!(Arc::ptr_eq(&shown.unstaged, &live.unstaged));
        assert!(shown.refs.tag.is_none());
    }

    #[test]
    fn incomplete_diffs_are_neither_merged_nor_reopened_as_complete() {
        let cut = DiffSet {
            truncated: true,
            ..Default::default()
        };
        let specs = Pathspecs::new(&[]);
        assert!(diff_needs_full_read(&cut, &DiffSet::default(), &specs));
        assert!(diff_needs_full_read(&DiffSet::default(), &cut, &specs));
        let parts = Parts {
            staged: Some((cut.clone(), Bytes::from_static(b"cut"))),
            unstaged: Some((cut, Bytes::from_static(b"cut"))),
            ..Default::default()
        };
        let snapshot = RepoSnapshot::default().with_parts(parts, Generation::default());
        assert!(snapshot.staged.truncated && snapshot.unstaged.truncated);
        let cached = parse_raw(snapshot.raw().clone(), &Head::default()).unwrap();
        assert!(cached.staged.is_none() && cached.unstaged.is_none());
    }

    #[test]
    fn a_targeted_read_that_could_miss_a_rename_is_refused() {
        let oid = "1111111111111111111111111111111111111111";
        let status = |records: &str| {
            status_v2::parse(format!("# branch.oid {oid}\0# branch.head main\0{records}").as_bytes()).unwrap()
        };
        let entry = |xy: &str, path: &str| format!("1 {xy} N... 100644 100644 100644 {oid} {oid} {path}\0");
        let prev = status(&format!("{}{}", entry("A.", "new.txt"), entry(".D", "old.txt")));
        let old = [RepoPath::from("old.txt")];
        let deletion_staged = status(&entry("D.", "old.txt"));
        assert!(
            status_may_pair(&prev, &deletion_staged, &Pathspecs::new(&old)),
            "old.txt's deletion can pair with new.txt"
        );
        let modified = status(&entry("M.", "b.txt"));
        let b = [RepoPath::from("b.txt")];
        assert!(!status_may_pair(&prev, &modified, &Pathspecs::new(&b)));
        let alone = status(&entry(".M", "c.txt"));
        let added = status(&entry("A.", "d.txt"));
        let d = [RepoPath::from("d.txt")];
        assert!(
            !status_may_pair(&alone, &added, &Pathspecs::new(&d)),
            "nothing outside can be its old name"
        );

        let diff = |text: &'static str| diff::parse(&Bytes::from_static(text.as_bytes()));
        let staged = diff("diff --git n n\nnew file mode 100644\n--- /dev/null\n+++ n\n@@ -0,0 +1 @@\n+x\n");
        let read =
            diff("diff --git o o\ndeleted file mode 100644\n--- o\n+++ /dev/null\n@@ -1 +0,0 @@\n-x\n");
        let o = [RepoPath::from("o")];
        assert!(diff_needs_full_read(&staged, &read, &Pathspecs::new(&o)));
        let n = [RepoPath::from("n")];
        assert!(!diff_needs_full_read(&staged, &staged, &Pathspecs::new(&n)));
    }

    #[test]
    fn cache_files_round_trip_and_belong_to_their_worktree() {
        let raw = raw();
        let file = Bytes::from(encode(Path::new("/w"), &raw));
        assert_eq!(decode(&file, Path::new("/w")), Some(raw));
        assert_eq!(decode(&file, Path::new("/other")), None);
        assert_eq!(
            decode(&file.slice(..file.len() - 1), Path::new("/w")),
            None,
            "cut short"
        );
        assert_eq!(decode(&Bytes::from_static(b"nonsense"), Path::new("/w")), None);
        let mut huge = MAGIC.to_vec();
        huge.extend_from_slice(&u64::MAX.to_le_bytes());
        assert_eq!(
            decode(&Bytes::from(huge), Path::new("/w")),
            None,
            "a corrupt length is refused, not added up"
        );
        assert_eq!(cache_name(Path::new("/w")), cache_name(Path::new("/w")));
        assert_ne!(cache_name(Path::new("/w")), cache_name(Path::new("/x")));
    }

    #[test]
    fn a_host_cache_keeps_the_untracked_leaves_needed_to_delete_a_directory() {
        let host = Path::new("/ssh:test:/worktree");
        let mut raw = raw();
        assert!(decode(&Bytes::from(encode(host, &raw)), host).is_none());
        raw.host_index = Some(Bytes::from_static(b"missing"));
        raw.host_untracked = Some(Bytes::from_static(b"dir/file\0dir/repo/\0"));
        assert_eq!(decode(&Bytes::from(encode(host, &raw)), host), Some(raw));
    }

    #[test]
    fn only_a_current_complete_diff_can_prove_the_index_matches_head() {
        let path = RepoPath::from("a");
        let mut snapshot = RepoSnapshot {
            answered: Scopes::HEAD | Scopes::STAGED,
            ..RepoSnapshot::default()
        };
        Arc::make_mut(&mut snapshot.head).oid = Some("abc".into());
        assert!(snapshot.index_matches_head(&path));
        snapshot.pending = Scopes::STAGED;
        assert!(!snapshot.index_matches_head(&path));
        snapshot.pending = Scopes::empty();
        snapshot.failed = Scopes::STAGED;
        assert!(!snapshot.index_matches_head(&path));
        snapshot.failed = Scopes::empty();
        Arc::make_mut(&mut snapshot.staged).truncated = true;
        assert!(!snapshot.index_matches_head(&path));
    }
}
