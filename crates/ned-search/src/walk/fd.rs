// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Every word must match the basename in [`search`] or the path in `dir.find_files`.
//! `--prune` has no effect under `-t file` because the type filter rejects a matching directory before
//! the prune check.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use ignore::{DirEntry, ParallelVisitor, ParallelVisitorBuilder, WalkState};
use ned_base::{CancelToken, CpuBudget};
use parking_lot::Mutex;

use super::{FD_IGNORE, IgnoreMode, WalkError, relative, threads, walker};
use crate::regex::{CaseMode, Context, Matcher, Pattern, RegexError, Syntax, syntax};

const BATCH: usize = 256;
const MAX_THREADS: usize = 8;

/// What an entry is (not following symbolic links).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
    Other,
}

impl EntryKind {
    fn of(entry: &DirEntry) -> EntryKind {
        match entry.file_type() {
            Some(t) if t.is_file() => EntryKind::File,
            Some(t) if t.is_dir() => EntryKind::Dir,
            Some(t) if t.is_symlink() => EntryKind::Symlink,
            _ => EntryKind::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KindFilter {
    pub files: bool,
    pub dirs: bool,
    pub symlinks: bool,
    pub others: bool,
}

impl KindFilter {
    /// `-t file`, the file finder's default unless the input names a type.
    pub const FILES: KindFilter = KindFilter {
        files: true,
        dirs: false,
        symlinks: false,
        others: false,
    };

    pub const ALL: KindFilter = KindFilter {
        files: true,
        dirs: true,
        symlinks: true,
        others: true,
    };

    pub fn accepts(self, kind: EntryKind) -> bool {
        match kind {
            EntryKind::File => self.files,
            EntryKind::Dir => self.dirs,
            EntryKind::Symlink => self.symlinks,
            EntryKind::Other => self.others,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Skipped {
    pub count: usize,
    pub first: Option<PathBuf>,
}

impl Skipped {
    fn note(&mut self, path: Option<&Path>) {
        if self.first.is_none() {
            self.first = path.map(Path::to_path_buf);
        }
        self.count += 1;
    }
}

#[derive(Clone, Debug)]
pub struct FdQuery {
    words: Vec<Matcher>,
    kinds: KindFilter,
    prune: bool,
}

impl FdQuery {
    /// One uppercase literal or class bound makes every word case-sensitive. For patterns Rust
    /// rejects, only unescaped uppercase letters count.
    pub fn new(words: &[&str], kinds: KindFilter, prune: bool) -> Result<FdQuery, RegexError> {
        let sensitive = words.iter().any(|w| syntax::hir_has_uppercase(w));
        let case = if sensitive {
            CaseMode::Exact
        } else {
            CaseMode::Fold
        };
        let words = words
            .iter()
            .map(|w| Pattern::compile(w, Syntax::Ned, case, Context::Names)?.matcher())
            .collect::<Result<_, _>>()?;
        Ok(FdQuery { words, kinds, prune })
    }

    pub fn matches(&self, name: &[u8], kind: EntryKind) -> Result<bool, RegexError> {
        if !self.kinds.accepts(kind) {
            return Ok(false);
        }
        for word in &self.words {
            if !word.is_match(name)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(crate) fn prunes(&self) -> bool {
        self.prune && self.kinds.dirs
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FdHit {
    /// Its path relative to the root, `/`-separated (lossy for names that are not UTF-8).
    pub path: String,
    /// Its depth: 1 for the root's entries.
    pub depth: usize,
    pub kind: EntryKind,
}

/// Within each depth, streamed hits retain arrival order.
#[derive(Clone, Debug, Default)]
pub struct DepthBuckets {
    buckets: Vec<Vec<FdHit>>,
    len: usize,
}

impl DepthBuckets {
    pub fn extend(&mut self, hits: impl IntoIterator<Item = FdHit>) {
        for hit in hits {
            let depth = hit.depth;
            if self.buckets.len() <= depth {
                self.buckets.resize_with(depth + 1, Vec::new);
            }
            self.buckets[depth].push(hit);
            self.len += 1;
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn iter(&self) -> impl Iterator<Item = &FdHit> {
        self.buckets.iter().flatten()
    }

    /// Finishes the listing in depth order, breaking ties by relative path once across all walk batches.
    pub fn into_vec(self) -> Vec<FdHit> {
        let mut hits = Vec::with_capacity(self.len);
        for mut bucket in self.buckets {
            bucket.sort_unstable_by(|a, b| a.path.cmp(&b.path));
            hits.extend(bucket);
        }
        hits
    }
}

/// Unreadable subdirectories count toward `Skipped` and leave readable siblings searchable.
/// Each batch is sorted by depth. A matching error is returned after the remaining entries
/// have been listed. An I/O error at the root stops the walk.
pub fn search(
    root: &Path,
    query: Option<&FdQuery>,
    mode: IgnoreMode,
    budget: Option<&CpuBudget>,
    cancel: &CancelToken,
    out: &(dyn Fn(Vec<FdHit>) + Sync),
) -> Result<Skipped, WalkError> {
    let threads = threads(budget, MAX_THREADS);
    search_with_threads(root, query, mode, threads.count, cancel, out)
}

/// Directory I/O for an interactive listing has its own bounded parallelism. The CPU pool's
/// interactive reservation stays available to filter the entries and paint the prompt.
pub(super) fn picker_threads() -> usize {
    std::thread::available_parallelism()
        .map_or(2, usize::from)
        .clamp(1, MAX_THREADS)
}

/// With `prune`, only directories accepted by the filter stop descent.
/// Each worker sends its first accepted entry immediately, even after many rejections.
pub fn search_by(
    root: &Path,
    mode: IgnoreMode,
    budget: Option<&CpuBudget>,
    cancel: &CancelToken,
    prune: bool,
    accept: &Accept<'_>,
    out: &(dyn Fn(Vec<FdHit>) + Sync),
) -> Result<Skipped, WalkError> {
    let threads = threads(budget, MAX_THREADS);
    walk(root, mode, threads.count, cancel, prune, accept, out)
}

pub type Accept<'a> = dyn Fn(&Path, EntryKind) -> Result<bool, RegexError> + Sync + 'a;

pub(super) fn search_with_threads(
    root: &Path,
    query: Option<&FdQuery>,
    mode: IgnoreMode,
    count: usize,
    cancel: &CancelToken,
    out: &(dyn Fn(Vec<FdHit>) + Sync),
) -> Result<Skipped, WalkError> {
    let prune = query.is_some_and(FdQuery::prunes);
    let accept = |path: &Path, kind| {
        query.map_or(Ok(true), |q| {
            q.matches(path.file_name().unwrap_or_default().as_encoded_bytes(), kind)
        })
    };
    walk(root, mode, count, cancel, prune, &accept, out)
}

fn walk(
    root: &Path,
    mode: IgnoreMode,
    count: usize,
    cancel: &CancelToken,
    prune: bool,
    accept: &Accept<'_>,
    out: &(dyn Fn(Vec<FdHit>) + Sync),
) -> Result<Skipped, WalkError> {
    let failed = OnceLock::new();
    let skipped = Mutex::new(Skipped::default());
    walker(root, mode, FD_IGNORE, &["!.git"])?
        .threads(count)
        .build_parallel()
        .visit(&mut Collectors {
            root,
            accept,
            prune,
            cancel,
            out,
            failed: &failed,
            skipped: &skipped,
        });
    cancel.check().map_err(|_| WalkError::Cancelled)?;
    failed.into_inner().map_or(Ok(skipped.into_inner()), Err)
}

fn error_path(err: &ignore::Error) -> Option<&Path> {
    match err {
        ignore::Error::WithPath { path, .. } => Some(path),
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => error_path(err),
        _ => None,
    }
}

/// Exclude directories that vanished after their parent was listed.
fn unreadable(err: &ignore::Error) -> bool {
    err.io_error()
        .is_some_and(|err| !matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory))
}

struct Collectors<'a> {
    root: &'a Path,
    accept: &'a Accept<'a>,
    prune: bool,
    cancel: &'a CancelToken,
    out: &'a (dyn Fn(Vec<FdHit>) + Sync),
    failed: &'a OnceLock<WalkError>,
    skipped: &'a Mutex<Skipped>,
}

impl<'a> ParallelVisitorBuilder<'a> for Collectors<'a> {
    fn build(&mut self) -> Box<dyn ParallelVisitor + 'a> {
        Box::new(Collector {
            root: self.root,
            accept: self.accept,
            prune: self.prune,
            cancel: self.cancel,
            out: self.out,
            failed: self.failed,
            skipped: self.skipped,
            hits: Vec::new(),
            last_flush: Instant::now(),
            sent: false,
        })
    }
}

struct Collector<'a> {
    root: &'a Path,
    accept: &'a Accept<'a>,
    prune: bool,
    cancel: &'a CancelToken,
    out: &'a (dyn Fn(Vec<FdHit>) + Sync),
    failed: &'a OnceLock<WalkError>,
    skipped: &'a Mutex<Skipped>,
    hits: Vec<FdHit>,
    last_flush: Instant,
    sent: bool,
}

impl Collector<'_> {
    fn flush(&mut self) {
        if !self.hits.is_empty() {
            let mut hits = std::mem::take(&mut self.hits);
            hits.sort_by_key(|h| h.depth);
            (self.out)(hits);
            self.sent = true;
            self.last_flush = Instant::now();
        }
    }
}

impl ParallelVisitor for Collector<'_> {
    fn visit(&mut self, entry: Result<DirEntry, ignore::Error>) -> WalkState {
        if self.cancel.is_cancelled() {
            return WalkState::Quit;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) if err.depth() == Some(0) && err.io_error().is_some() => {
                let _ = self.failed.set(WalkError::Root(err.to_string()));
                return WalkState::Quit;
            }
            Err(err) => {
                if unreadable(&err) {
                    self.skipped.lock().note(error_path(&err));
                }
                return WalkState::Continue;
            }
        };
        if entry.depth() == 0 {
            return WalkState::Continue;
        }
        let kind = EntryKind::of(&entry);
        let listed = match (self.accept)(entry.path(), kind) {
            Ok(listed) => listed,
            Err(e) => {
                let _ = self.failed.set(WalkError::Regex(e));
                false
            }
        };
        if listed {
            self.hits.push(FdHit {
                path: relative(self.root, entry.path()),
                depth: entry.depth(),
                kind,
            });
            // The next directory may block even when only directories are wanted.
            if !self.sent
                || self.hits.len() >= BATCH
                || self.last_flush.elapsed() >= Duration::from_millis(12)
            {
                self.flush();
            }
        }
        if listed && kind == EntryKind::Dir && self.prune {
            WalkState::Skip
        } else {
            WalkState::Continue
        }
    }
}

impl Drop for Collector<'_> {
    fn drop(&mut self) {
        self.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn depth_buckets_list_shallow_first_across_batches() {
        let hit = |path: &str, depth| FdHit {
            path: path.to_owned(),
            depth,
            kind: EntryKind::File,
        };
        let mut buckets = DepthBuckets::default();
        buckets.extend([hit("a/b/c", 3), hit("z", 1)]);
        buckets.extend([hit("a/y", 2), hit("x", 1)]);
        let order: Vec<&str> = buckets.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(order, ["z", "x", "a/y", "a/b/c"]);
        assert_eq!(buckets.len(), 4);
        let finished = buckets.into_vec();
        let paths: Vec<&str> = finished.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(paths, ["x", "z", "a/y", "a/b/c"]);
    }
}
